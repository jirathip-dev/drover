use super::{fail, says, sibling, stage, swap, Build, Host, Tried, UpdateOpts, UpdateReport, World};
use crate::config::Config;
use crate::db::Store;
use crate::lockfile::{self, LockGuard};
use crate::release;
use crate::serving::{self, Found};
use anyhow::{anyhow, ensure, Result};
use farrier_service::{Env, Platform};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const LIMIT: Duration = Duration::from_mins(10);

pub(crate) fn staged_path(exe: &Path) -> PathBuf {
    sibling(exe, ".next")
}

pub(crate) fn stage_beside(world: &dyn World, cfg: &Config, build: &Build, exe: &Path) -> Result<()> {
    let new = staged_path(exe);
    if new.is_file() && says(world, &new, &build.sha).is_ok() {
        return Ok(());
    }
    stage(
        world,
        &cfg.self_update.drover,
        build,
        &sibling(exe, ".next.update"),
        &new,
    )
}

pub(crate) fn alone(cfg: &Config) -> Result<LockGuard> {
    let path = cfg.state_db.with_extension("self-update.lock");
    lockfile::try_acquire(&path)?.ok_or_else(|| anyhow!("another self-update is running"))
}

pub(super) fn command(env: &Env, exe: &Path, cfg_path: &Path, sha: &str) -> Command {
    let mut args: Vec<OsString> = vec!["--config".into(), cfg_path.into(), "self-update".into()];
    args.extend(["--exe".into(), exe.into(), "--finish".into(), sha.into()]);
    if env.platform == Platform::Launchd {
        let mut cmd = Command::new(exe);
        cmd.args(args);
        return cmd;
    }
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--collect", "--wait", "--quiet"]);
    for (key, value) in [
        ("PATH", env.tools.as_os_str()),
        ("XDG_CONFIG_HOME", env.config_home.as_os_str()),
    ] {
        let mut set = OsString::from(format!("--setenv={key}="));
        set.push(value);
        cmd.arg(set);
    }
    cmd.arg("--").arg(exe).args(args);
    cmd
}

pub(super) fn start(env: &Env, exe: &Path, cfg_path: &Path, sha: &str, stop: &dyn Fn() -> bool) -> Result<()> {
    let mut child = command(env, exe, &cfg_path.canonicalize()?, sha)
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()?;
    let ended = lockfile::wait_within(LIMIT, || {
        if stop() {
            return Ok::<_, std::io::Error>(Some(None));
        }
        Ok(child.try_wait()?.map(Some))
    })?;
    match ended {
        Some(None) => Ok(()),
        Some(Some(status)) => {
            ensure!(
                status.success(),
                "the update did not succeed ({status}), see the serve log"
            );
            Ok(())
        }
        None => Err(anyhow!("the update still runs after {}s", LIMIT.as_secs())),
    }
}

/// Swap in the build `drover serve` staged, restart the service and record what came of it. `drover serve` runs this in a process that outlives the restart.
pub fn finish(cfg: &Config, cfg_path: &Path, exe: &Path, sha: &str) -> UpdateReport {
    let mut cfg = cfg.clone();
    if let Ok(Found::Server(addr)) = serving::find(cfg_path, Duration::ZERO) {
        cfg.bind = addr.to_string();
    }
    let opts = UpdateOpts {
        exe: exe.to_path_buf(),
        dry_run: false,
        channel: None,
        restart: true,
    };
    let world = Host {
        cfg: &cfg,
        cfg_path,
        opts: &opts,
    };
    let done = alone(&cfg).and_then(|_alone| Ok(finish_in(&world, &cfg, exe, sha, &Store::open(&cfg.state_db)?)));
    done.unwrap_or_else(|e| {
        let mut rep = UpdateReport::default();
        fail(&mut rep, "drover", &e);
        rep
    })
}

pub(crate) fn finish_in(world: &dyn World, cfg: &Config, exe: &Path, sha: &str, store: &Store) -> UpdateReport {
    let mut rep = UpdateReport::started();
    let live = world.version_of(exe).ok().and_then(|v| release::sha_of(&v));
    let build = Build::new(&cfg.self_update.channel, sha, live.as_deref());
    let new = staged_path(exe);
    let done = (|| {
        says(world, &new, sha)?;
        ensure!(world.serve_loaded()?, "{} is not loaded", crate::timer::SERVE);
        swap(world, &build, exe, &new, true, &mut rep)
    })();
    if let Err(e) = &done {
        fail(&mut rep, "drover", e);
    }
    if let Err(e) = Tried::new(build, &done).record(store, cfg, "daemon") {
        rep.lines.push(format!("= the update's event was not recorded: {e:#}"));
    }
    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(platform: Platform) -> Vec<String> {
        let env = Env {
            platform,
            home: "/home/user".into(),
            config_home: "/home/user/.config".into(),
            uid: 501,
            tools: "/usr/bin:/bin".into(),
            backoff: Duration::ZERO,
            runner: None,
            limit: Duration::ZERO,
        };
        let cmd = command(&env, Path::new("/bin/drover"), Path::new("/etc/drover.toml"), "abc");
        std::iter::once(cmd.get_program())
            .chain(cmd.get_args())
            .map(|w| w.to_string_lossy().into_owned())
            .collect()
    }

    const FINISH: [&str; 7] = [
        "--config",
        "/etc/drover.toml",
        "self-update",
        "--exe",
        "/bin/drover",
        "--finish",
        "abc",
    ];

    #[test]
    fn the_helper_leaves_the_service_on_both_platforms() {
        assert_eq!(words(Platform::Launchd), [&["/bin/drover"][..], &FINISH].concat());
        let systemd = [
            "systemd-run",
            "--user",
            "--collect",
            "--wait",
            "--quiet",
            "--setenv=PATH=/usr/bin:/bin",
            "--setenv=XDG_CONFIG_HOME=/home/user/.config",
            "--",
            "/bin/drover",
        ];
        assert_eq!(words(Platform::Systemd), [&systemd[..], &FINISH].concat());
    }
}
