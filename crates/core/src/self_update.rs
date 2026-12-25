use crate::config::{Config, ReleaseSource};
use crate::db::Store;
use crate::release::{self, NotPublished, Origin, SUMS, UI_ASSET};
use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

mod attempt;
mod handover;
mod serve_job;
pub(crate) use attempt::{Build, RolledBack, Tried, FAILED, KINDS, STARTED};
pub use handover::finish;
pub(crate) use handover::{alone, stage_beside, staged_path};
use serve_job::ServeJob;

/// What `drover self-update` was asked to do.
#[derive(Debug, Clone)]
pub struct UpdateOpts {
    /// The binary to replace (the running one, canonicalized, unless `--exe`).
    pub exe: PathBuf,
    /// Report what would install; download and change nothing.
    pub dry_run: bool,
    /// Branch to follow instead of `[self_update] channel`.
    pub channel: Option<String>,
    /// Restart `dev.drover.serve` after a swap (off: `--no-restart`).
    pub restart: bool,
}

/// What `drover self-update` did, line by line; `ok` is false when anything failed or was rolled back.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UpdateReport {
    pub lines: Vec<String>,
    pub ok: bool,
    #[serde(skip)]
    pub(crate) tried: Option<Tried>,
}

impl UpdateReport {
    fn started() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }
}

pub(crate) trait World {
    fn head(&self, repo: &str, branch: &str) -> Result<String>;
    fn fetch(&self, src: &ReleaseSource, tag: &str, name: &str, dest: &Path) -> Result<()>;
    fn version_of(&self, exe: &Path) -> Result<String>;
    fn untar(&self, tarball: &Path, into: &Path) -> Result<()>;
    fn in_git(&self, dir: &Path) -> bool;
    fn serve_loaded(&self) -> Result<bool>;
    fn restart_serve(&self) -> Result<()>;
    fn signature_refused(&self) -> Result<bool>;
    fn reregister_serve(&self) -> Result<()>;
    fn restore_serve(&self) -> Result<()>;
    fn wait_healthy(&self, sha: &str) -> Result<()>;
    fn is_newer(&self, live: &str, head: &str) -> Result<bool>;
    fn serves_here(&self) -> Result<bool>;
    fn hand_over(&self, sha: &str, stop: &dyn Fn() -> bool) -> Result<()>;
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Run `drover self-update` on this host.
pub fn run(cfg: &Config, cfg_path: &Path, opts: &UpdateOpts) -> UpdateReport {
    let world = Host { cfg, cfg_path, opts };
    if !cfg.self_update.auto || opts.dry_run {
        return update(&world, cfg, opts);
    }
    let _alone = match alone(cfg) {
        Ok(lock) => lock,
        Err(e) => {
            let mut rep = UpdateReport::default();
            fail(&mut rep, "drover", &e);
            return rep;
        }
    };
    let mut rep = update(&world, cfg, opts);
    if let Some(tried) = rep.tried.take().filter(|_| opts.restart) {
        let recorded = Store::open(&cfg.state_db).and_then(|s| tried.record(&s, cfg, "cli"));
        if let Err(e) = recorded {
            rep.lines.push(format!("= the update's event was not recorded: {e:#}"));
        }
    }
    rep
}

pub(crate) fn update(world: &dyn World, cfg: &Config, opts: &UpdateOpts) -> UpdateReport {
    let mut rep = UpdateReport::started();
    let channel = opts.channel.as_deref().unwrap_or(&cfg.self_update.channel);
    if let Some(src) = &cfg.self_update.ui {
        if let Err(e) = update_ui(world, cfg, src, channel, opts.dry_run, &mut rep) {
            fail(&mut rep, "drover-ui", &e);
        }
    }
    if let Err(e) = update_binary(world, cfg, channel, opts, &mut rep) {
        fail(&mut rep, "drover", &e);
    }
    rep
}

fn fail(rep: &mut UpdateReport, what: &str, e: &anyhow::Error) {
    if let Some(np) = e.downcast_ref::<NotPublished>() {
        rep.lines.push(format!("= {what}: waiting for the build: {np}"));
    } else {
        rep.ok = false;
        rep.lines.push(format!("✗ {what}: {e:#}"));
    }
}

fn fetch_verified(world: &dyn World, src: &ReleaseSource, tag: &str, name: &str, work: &Path) -> Result<PathBuf> {
    if work.exists() {
        std::fs::remove_dir_all(work).with_context(|| format!("clearing {}", work.display()))?;
    }
    std::fs::create_dir_all(work).with_context(|| format!("creating {}", work.display()))?;
    let sums_path = work.join(SUMS);
    world.fetch(src, tag, SUMS, &sums_path)?;
    let sums = release::parse_sums(&std::fs::read_to_string(&sums_path)?);
    if !sums.contains_key(name) {
        return Err(NotPublished(format!("{tag}'s {SUMS} lists no `{name}` (its build may have failed)")).into());
    }
    let asset = work.join(name);
    world.fetch(src, tag, name, &asset)?;
    release::verify(&sums, name, &asset)?;
    Ok(asset)
}

fn update_binary(
    world: &dyn World,
    cfg: &Config,
    channel: &str,
    opts: &UpdateOpts,
    rep: &mut UpdateReport,
) -> Result<()> {
    let src = &cfg.self_update.drover;
    let exe = &opts.exe;
    let head = world.head(&src.repo, channel)?;
    let live = world.version_of(exe).ok().and_then(|v| release::sha_of(&v));
    let build = Build::new(channel, &head, live.as_deref());
    let tag = &build.tag;
    if live.as_deref() == Some(head.as_str()) {
        rep.lines.push(format!("= drover is at {tag}"));
        return Ok(());
    }
    let name = asset_name()?;
    if opts.dry_run {
        let from = build.from.as_deref().unwrap_or("an unknown build");
        rep.lines.push(format!(
            "would install drover {tag} ({name}) over {from} at {}",
            exe.display()
        ));
        return Ok(());
    }
    let new = sibling(exe, ".new");
    stage(world, src, &build, &sibling(exe, ".update"), &new)?;
    let done = swap(world, &build, exe, &new, opts.restart, rep);
    rep.tried = Some(Tried::new(build, &done));
    done
}

fn asset_name() -> Result<&'static str> {
    release::asset_name().ok_or_else(|| anyhow!("no release asset for this platform"))
}

pub(crate) fn stage(world: &dyn World, src: &ReleaseSource, build: &Build, work: &Path, new: &Path) -> Result<()> {
    let staged = (|| {
        let asset = fetch_verified(world, src, &build.tag, asset_name()?, work)?;
        set_executable(&asset)?;
        std::fs::rename(&asset, new).with_context(|| format!("moving the download to {}", new.display()))?;
        says(world, new, &build.sha)
    })();
    drop(std::fs::remove_dir_all(work));
    if staged.is_err() {
        drop(std::fs::remove_file(new));
    }
    staged
}

pub(crate) fn says(world: &dyn World, exe: &Path, sha: &str) -> Result<()> {
    let said = world.version_of(exe).context("the download does not run")?;
    if release::sha_of(&said).as_deref() != Some(sha) {
        return Err(anyhow!("the download says {:?}, not {sha}", said.trim()));
    }
    Ok(())
}

fn swap(world: &dyn World, build: &Build, exe: &Path, new: &Path, restart: bool, rep: &mut UpdateReport) -> Result<()> {
    let old = sibling(exe, ".old");
    if exe.exists() {
        std::fs::copy(exe, &old).with_context(|| format!("keeping the old binary at {}", old.display()))?;
    }
    std::fs::rename(new, exe).with_context(|| format!("swapping {} in", exe.display()))?;
    rep.lines
        .push(format!("✓ installed drover {} at {}", build.tag, exe.display()));
    if restart {
        restart_checked(world, &build.sha, exe, &old, rep)?;
    }
    Ok(())
}

fn restart_checked(world: &dyn World, head: &str, exe: &Path, old: &Path, rep: &mut UpdateReport) -> Result<()> {
    if !world.serve_loaded()? {
        rep.lines.push(format!(
            "= {} is not loaded: nothing restarted (`drover timer install` loads it)",
            crate::timer::SERVE
        ));
        return Ok(());
    }
    let short = head.get(..7).unwrap_or(head);
    let mut checked = world.restart_serve().and_then(|()| world.wait_healthy(head));
    let refused = checked.is_err() && world.signature_refused().unwrap_or(false);
    if refused {
        rep.lines.push(format!(
            "= launchd refused {} for its new signature (OS_REASON_CODESIGNING): registering the job again",
            crate::timer::SERVE
        ));
        checked = world
            .reregister_serve()
            .context("registering the job again failed")
            .and_then(|()| world.wait_healthy(head));
    }
    let Err(e) = checked else {
        rep.lines
            .push(format!("✓ restarted {}: healthy on {short}", crate::timer::SERVE));
        return Ok(());
    };
    if !old.exists() {
        return Err(e.context("the new serve is not healthy and there is no old binary to roll back to"));
    }
    std::fs::rename(old, exe).with_context(|| format!("rolling {} back", exe.display()))?;
    let restarted = if refused {
        world.restore_serve()
    } else {
        world.restart_serve()
    };
    let back = restarted.map_or_else(|r| format!("; its restart failed too: {r:#}"), |()| String::new());
    Err(e.context(RolledBack(back)))
}

const UI_MARK: &str = ".drover-ui-build";

fn update_ui(
    world: &dyn World,
    cfg: &Config,
    src: &ReleaseSource,
    channel: &str,
    dry_run: bool,
    rep: &mut UpdateReport,
) -> Result<()> {
    let ui_dir = cfg
        .ui_dir
        .as_deref()
        .ok_or_else(|| anyhow!("[self_update.ui] is set but ui_dir is not"))?;
    if world.in_git(ui_dir) {
        rep.lines.push(format!(
            "= drover-ui: {} is a git checkout; ui_sync_repo keeps it current, no tarball installed",
            ui_dir.display()
        ));
        return Ok(());
    }
    let head = world.head(&src.repo, channel)?;
    let tag = release::tag(channel, &head);
    let live = std::fs::read_to_string(ui_dir.join(UI_MARK)).unwrap_or_default();
    if live.trim() == head {
        rep.lines.push(format!("= drover-ui is at {tag}"));
        return Ok(());
    }
    if dry_run {
        rep.lines
            .push(format!("would install drover-ui {tag} at {}", ui_dir.display()));
        return Ok(());
    }
    let work = sibling(ui_dir, ".update");
    let installed = (|| {
        let tarball = fetch_verified(world, src, &tag, UI_ASSET, &work)?;
        let unpacked = work.join("unpacked");
        std::fs::create_dir_all(&unpacked)?;
        world.untar(&tarball, &unpacked)?;
        let dist = unpacked.join("dist");
        if !dist.join("index.html").is_file() {
            return Err(anyhow!("{UI_ASSET} of {tag} has no dist/index.html"));
        }
        std::fs::write(dist.join(UI_MARK), format!("{head}\n"))?;
        let old = sibling(ui_dir, ".old");
        if old.exists() {
            std::fs::remove_dir_all(&old)?;
        }
        if ui_dir.exists() {
            std::fs::rename(ui_dir, &old).with_context(|| format!("moving {} aside", ui_dir.display()))?;
        }
        std::fs::rename(&dist, ui_dir).with_context(|| format!("swapping {} in", ui_dir.display()))?;
        drop(std::fs::remove_dir_all(&old));
        Ok(())
    })();
    drop(std::fs::remove_dir_all(&work));
    installed?;
    rep.lines
        .push(format!("✓ installed drover-ui {tag} at {}", ui_dir.display()));
    Ok(())
}

fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod 755 {}", path.display()))
}

pub(crate) struct Host<'a> {
    pub(crate) cfg: &'a Config,
    pub(crate) cfg_path: &'a Path,
    pub(crate) opts: &'a UpdateOpts,
}

impl Host<'_> {
    fn timeout(&self) -> Duration {
        Duration::from_secs(self.cfg.self_update.fetch_timeout_secs.max(1))
    }

    fn run(&self, cmd: &mut Command, what: &str) -> Result<String> {
        crate::process::run_ok(cmd, self.timeout(), what)
    }

    fn serve(&self) -> Result<ServeJob> {
        let env = farrier_service::Env::host()?;
        ServeJob::new(env, self.cfg, self.cfg_path, &self.opts.exe)
    }
}

impl World for Host<'_> {
    fn head(&self, repo: &str, branch: &str) -> Result<String> {
        release::head(self.cfg, repo, branch)
    }

    fn fetch(&self, src: &ReleaseSource, tag: &str, name: &str, dest: &Path) -> Result<()> {
        Origin::of(self.cfg, src).fetch(tag, name, dest)
    }

    fn version_of(&self, exe: &Path) -> Result<String> {
        self.run(
            Command::new(exe).arg("--version"),
            &format!("{} --version", exe.display()),
        )
    }

    fn untar(&self, tarball: &Path, into: &Path) -> Result<()> {
        let mut cmd = Command::new("tar");
        cmd.arg("-xzf").arg(tarball).arg("-C").arg(into);
        self.run(&mut cmd, "tar -xzf").map(drop)
    }

    fn in_git(&self, dir: &Path) -> bool {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dir).args(["rev-parse", "--is-inside-work-tree"]);
        self.run(&mut cmd, "git rev-parse").is_ok_and(|o| o.trim() == "true")
    }

    fn serve_loaded(&self) -> Result<bool> {
        self.serve()?.loaded()
    }

    fn restart_serve(&self) -> Result<()> {
        self.serve()?.restart()
    }

    fn signature_refused(&self) -> Result<bool> {
        self.serve()?.signature_refused()
    }

    fn reregister_serve(&self) -> Result<()> {
        self.serve()?.reregister()
    }

    fn restore_serve(&self) -> Result<()> {
        self.serve()?.restore()
    }

    fn wait_healthy(&self, sha: &str) -> Result<()> {
        let limit = Duration::from_secs(self.cfg.self_update.health_timeout_secs.max(1));
        let start = Instant::now();
        let mut last = String::from("no answer");
        while start.elapsed() < limit {
            match health_sha(&self.cfg.bind) {
                Ok(got) if got == sha => return Ok(()),
                Ok(got) => last = format!("it serves {got}"),
                Err(e) => last = format!("{e:#}"),
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Err(anyhow!("no healthy serve on {sha} within {}s: {last}", limit.as_secs()))
    }

    fn is_newer(&self, live: &str, head: &str) -> Result<bool> {
        release::is_newer(self.cfg, &self.cfg.self_update.drover, live, head)
    }

    fn serves_here(&self) -> Result<bool> {
        Ok(self.serve()?.pid()? == Some(std::process::id()))
    }

    fn hand_over(&self, sha: &str, stop: &dyn Fn() -> bool) -> Result<()> {
        handover::start(&farrier_service::Env::host()?, &self.opts.exe, self.cfg_path, sha, stop)
    }
}

pub(crate) fn local_get(bind: &str, path: &str) -> Result<serde_json::Value> {
    json_body(&local_call(
        bind,
        &format!("GET {path} HTTP/1.0"),
        "",
        Duration::from_secs(5),
    )?)
}

pub(crate) fn local_call(bind: &str, head: &str, body: &str, wait: Duration) -> Result<String> {
    let addr = bind
        .replacen("0.0.0.0:", "127.0.0.1:", 1)
        .replacen("[::]:", "[::1]:", 1);
    let sock = addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow!("{addr} resolves to nothing"))?;
    let mut s = TcpStream::connect_timeout(&sock, Duration::from_secs(2))?;
    s.set_read_timeout(Some(wait))?;
    s.set_write_timeout(Some(wait))?;
    s.write_all(format!("{head}\r\nHost: {addr}\r\nConnection: close\r\n\r\n{body}").as_bytes())?;
    let mut raw = String::new();
    s.read_to_string(&mut raw)?;
    Ok(raw)
}

pub(crate) fn json_body(raw: &str) -> Result<serde_json::Value> {
    let body = raw.split_once("\r\n\r\n").map_or(raw, |(_, b)| b);
    serde_json::from_str(body.trim()).context("the answer is not JSON")
}

fn health_sha(bind: &str) -> Result<String> {
    named_sha(&local_get(bind, "/api/v1/health")?)
}

fn named_sha(v: &serde_json::Value) -> Result<String> {
    v.get("sha")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("health names no sha (an older build)"))
}

#[cfg(test)]
pub(crate) mod tests;
