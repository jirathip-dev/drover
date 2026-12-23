use super::{configure, nonce, Command, Config, Entry, Pool, Queue, WAIT};
use crate::config::RepoConfig;
use anyhow::{Context, Result};
use std::{fs, path::PathBuf, time::Duration};

struct Fixture(PathBuf);

impl Fixture {
    fn make() -> Result<Self> {
        let root = std::env::temp_dir()
            .canonicalize()?
            .join(format!("drover-heavy-{}", nonce()?));
        fs::create_dir(&root)?;
        Ok(Self(root))
    }

    fn config(&self, cap: Option<usize>) -> Result<Config> {
        let mut cfg = Config {
            state_db: self.0.join("state.db"),
            heavy_commands: true,
            max_heavy_in_flight: cap,
            ..Config::default()
        };
        for name in ["app", "lib", "light"] {
            cfg.repo.insert(
                name.to_owned(),
                RepoConfig {
                    heavy: name != "light",
                    slug: name.to_owned(),
                    ..RepoConfig::default()
                },
            );
        }
        let path = self.0.join("config.toml");
        cfg.save(&path)?;
        Config::load(&path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn pool<'a>(cfg: &'a Config, name: &str) -> Result<&'a Pool> {
    cfg.repo(name)?.command_pool.as_ref().context("pool expected")
}

fn settle(pool: &Pool, count: usize) -> Result<Vec<Command>> {
    let settled = crate::lockfile::wait_within(Duration::from_secs(5), || -> Result<Option<Vec<Command>>> {
        let now = pool.snapshot()?;
        Ok((now.len() == count).then_some(now))
    })?;
    settled.map_or_else(|| pool.snapshot(), Ok)
}

fn queued(slot: usize, role: &str) -> Entry {
    let command = Command {
        repo: "demo".into(),
        role: role.into(),
        issue: None,
        tool: "cargo".into(),
        pid: 1,
        queued_at: 10,
        started_at: None,
        wait_secs: 0,
    };
    Entry {
        slot,
        command,
        nonce: slot.to_string(),
    }
}

#[test]
fn two_priority_starts_then_the_oldest_ordinary_build() {
    let mut q = Queue {
        entries: ["impl", "impl", "fix", "check", "fix", "fix", "check"]
            .iter()
            .enumerate()
            .map(|(i, role)| queued(i, role))
            .collect(),
        ..Queue::default()
    };
    assert_eq!(q.next(0), None);
    assert!(!q.admit(0, 1, 11));
    for (step, slot) in [2, 3, 0, 4, 5, 1, 6].into_iter().enumerate() {
        assert_eq!(q.next(10), Some(slot));
        assert!(q.admit(slot, 10, 16));
        assert_eq!(q.next(step + 1), None);
    }
    assert!(q.snapshot(27).iter().all(|e| e.wait_secs == 6));
    assert_eq!(q.next(10), None);
}

#[test]
fn capacity_is_shared_reloaded_and_released_without_overflow() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(Some(1))?;
    let app = pool(&cfg, "app")?;
    let lib = pool(&cfg, "lib")?;
    let permit = app.check(1, Duration::ZERO)?.context(WAIT)?;
    assert!(lib.check(2, Duration::ZERO)?.is_none());
    let snapshot = crate::heavy::HeavySlots::snapshot(&cfg)?;
    assert!(snapshot.command_mode);
    assert_eq!(snapshot.active, 1);
    let settled = settle(app, 1)?;
    assert_eq!(settled.len(), 1);
    assert_eq!(settled.first().and_then(|c| c.issue), Some(1));
    let waiting = lib.register(lib.command("impl", Some(4), "cargo"))?;
    assert!(app
        .snapshot()?
        .iter()
        .any(|e| e.issue == Some(4) && e.started_at.is_none()));
    drop(waiting);
    drop(permit);
    assert_eq!(settle(app, 0)?, Vec::<Command>::new());
    dir.config(Some(0))?;
    assert!(lib.check(3, Duration::ZERO)?.is_none());
    assert!(app.job("test").is_err());
    dir.config(Some(2))?;
    assert_eq!(settle(app, 0)?, Vec::<Command>::new());
    assert!(lib.check(3, Duration::ZERO)?.is_some());
    Ok(())
}

#[test]
fn invalid_configuration_or_unreadable_admission_data_cannot_start_a_build() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(None)?;
    let app = pool(&cfg, "app")?;
    assert_eq!(cfg.heavy_cap(), 4);
    assert_eq!(cfg.heavy_check_cap(), 0);
    assert!(!Config::default().heavy_commands);
    assert_eq!(Config::default().heavy_cap(), 2);
    assert!(cfg.repo("light")?.command_pool.is_none());
    let mut disabled = cfg.clone();
    disabled.heavy_commands = false;
    configure(&mut disabled, None);
    assert!(disabled.repo("app")?.command_pool.is_none());
    disabled.save(&dir.0.join("config.toml"))?;
    assert!(app.check(1, Duration::ZERO).is_err());
    dir.config(Some(4))?;
    fs::write(app.root.join("queue.json"), "{")?;
    assert!(app.check(1, Duration::ZERO).is_err());
    Ok(())
}

#[test]
fn all_lanes_receive_guarded_paths_and_preserve_existing_environment() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(Some(0))?;
    let mut app = cfg.repo("app")?.clone();
    app.env.insert("BASH_ENV".into(), "/example/config.bash".into());
    app.env.insert("CARGO_INCREMENTAL".into(), "0".into());
    for role in ["impl", "fix", "review", "verify", "job"] {
        let env = app.agent_env(role, Some(42))?;
        let bin = pool(&cfg, "app")?.root.join("bin");
        for tool in [
            "cargo",
            "cargo-nextest",
            "rustc",
            "xcodebuild",
            "swift",
            "gatekeeper",
            "pnpm",
        ] {
            assert_eq!(fs::read_link(bin.join(tool))?, std::env::current_exe()?.canonicalize()?);
        }
        assert_eq!(std::env::split_paths(&env["PATH"]).next(), Some(bin));
        assert_eq!(env["DROVER_HEAVY_ROLE"], role);
        assert_eq!(env["DROVER_HEAVY_ISSUE"], "42");
        assert_eq!(env["CARGO_INCREMENTAL"], "0");
        assert_eq!(env["DROVER_PREVIOUS_BASH_ENV"], "/example/config.bash");
    }
    let light = cfg.repo("light")?;
    assert_eq!(light.lane_env(), light.agent_env("fix", Some(42))?);
    Ok(())
}

#[test]
fn checks_jobs_and_measures_keep_the_lease_after_resetting_stdin() -> Result<()> {
    use crate::ratchet::measure::Runner;
    let dir = Fixture::make()?;
    let cfg = dir.config(Some(1))?;
    let app = pool(&cfg, "app")?;
    let cmd = format!("exec 0</dev/null; cat; printf held >&{}", super::LEASE_FD);
    let lease_text = |permit: &super::Permit| -> Result<String> {
        Ok(fs::read_to_string(app.slot(permit.slot))?
            .trim_start_matches(char::from(0))
            .to_owned())
    };

    let permit = app.check(1, Duration::ZERO)?.context(WAIT)?;
    let env = std::collections::BTreeMap::from([("HOME".into(), dir.0.display().to_string())]);
    let (ok, tail) = crate::worktree::run_check_command_leased(&dir.0, &cmd, &env, Some(permit.lease()), None)?;
    assert!(ok, "{tail}");
    assert_eq!(tail.trim(), "", "stdin must be empty");
    assert_eq!(lease_text(&permit)?, "held");

    fs::write(app.slot(permit.slot), "")?;
    let runner = crate::ratchet::lab::ShellRunner::default().leased(Some(permit.lease().try_clone()?));
    assert_eq!(runner.run(&dir.0, &cmd, 30)?, "");
    assert_eq!(lease_text(&permit)?, "held");
    fs::write(app.slot(permit.slot), "")?;
    drop((runner, permit));

    let unleased = format!("[ ! -e /dev/fd/{} ] && cat", super::LEASE_FD);
    let (ok, tail) = crate::worktree::run_check_command(&dir.0, &unleased, &env)?;
    assert!(ok && tail.trim().is_empty(), "{tail}");

    let repo = cfg.repo("app")?;
    let (ok, tail) = crate::worktree::run_repo_check(repo, &dir.0, &cmd)?;
    assert!(ok, "{tail}");
    let held = fs::read_dir(&app.root)?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("lease-"))
        .filter(|e| fs::read_to_string(e.path()).is_ok_and(|s| s == "held"))
        .count();
    assert_eq!(held, 1);
    assert_eq!(settle(app, 0)?, Vec::<Command>::new());
    Ok(())
}

#[test]
fn a_normal_exit_keeps_the_slot_while_a_detached_child_holds_the_lease() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(Some(1))?;
    let app = pool(&cfg, "app")?;
    let lib = pool(&cfg, "lib")?;
    let env = std::collections::BTreeMap::from([("HOME".into(), dir.0.display().to_string())]);
    for (n, (redirect, job)) in [("", true), ("</dev/null", true), ("", false), ("</dev/null", false)]
        .into_iter()
        .enumerate()
    {
        let go = dir.0.join(format!("go-{n}"));
        let cmd = format!(
            "(while [ ! -e '{}' ]; do sleep 0.05; done) {redirect} >/dev/null 2>&1 &",
            go.display()
        );
        let (ok, tail) = if job {
            crate::worktree::run_repo_check(cfg.repo("app")?, &dir.0, &cmd)?
        } else {
            let permit = app.check(1, Duration::ZERO)?.context(WAIT)?;
            crate::worktree::run_check_command_leased(&dir.0, &cmd, &env, Some(permit.lease()), None)?
        };
        assert!(ok, "{tail}");
        let active = app.snapshot()?.iter().filter(|c| c.started_at.is_some()).count();
        assert_eq!(active, 1, "case {n}: the finished command's slot must stay active");
        assert!(
            lib.check(2, Duration::ZERO)?.is_none(),
            "case {n}: another repo started"
        );
        fs::write(&go, "")?;
        let next = lib.check(3, Duration::from_secs(10))?;
        assert!(next.is_some(), "case {n}: slot not released after the child exited");
        drop(next);
        assert_eq!(
            settle(app, 0)?,
            Vec::<Command>::new(),
            "case {n}: released entries remain"
        );
    }
    Ok(())
}

fn script(path: &std::path::Path, body: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn hostile_home(dir: &Fixture) -> Result<PathBuf> {
    let real = dir.0.join("real");
    let zsh = dir.0.join("zsh-user");
    fs::create_dir(&real)?;
    fs::create_dir(&zsh)?;
    for tool in super::launch::TOOLS {
        script(&real.join(tool), "#!/bin/sh\necho real\n")?;
    }
    let line = |name: &str| format!("export PATH=\"{}:$PATH\" SEEN=\"${{SEEN-}}{name},\"\n", real.display());
    for name in [".profile", ".bash_profile"] {
        fs::write(dir.0.join(name), line(name))?;
    }
    fs::write(
        dir.0.join(".zshenv"),
        format!("{}ZDOTDIR=\"$HOME/zsh-user\"\n", line(".zshenv")),
    )?;
    for name in [".zprofile", ".zlogin"] {
        fs::write(zsh.join(name), line(&format!("$ZDOTDIR/{name}")))?;
    }
    Ok(real)
}

fn bash_like(shell: &str) -> bool {
    fs::canonicalize("/bin/sh").is_ok_and(|p| p.ends_with("bash") || cfg!(target_os = "macos"))
        || !shell.ends_with("/sh")
}

fn host_shells() -> Vec<&'static str> {
    ["/bin/zsh", "/bin/bash", "/bin/sh"]
        .into_iter()
        .filter(|s| std::path::Path::new(s).exists())
        .collect()
}

fn lane(cfg: &Config, dir: &Fixture) -> Result<std::collections::BTreeMap<String, String>> {
    let mut app = cfg.repo("app")?.clone();
    app.env.insert("HOME".into(), dir.0.display().to_string());
    app.env.insert("PATH".into(), "/usr/bin:/bin".into());
    app.env.insert("ZDOTDIR".into(), dir.0.display().to_string());
    app.agent_env("impl", Some(7))
}

fn say(shell: &str, flag: &str, script: &str, env: &std::collections::BTreeMap<String, String>) -> Result<String> {
    let (stdin, peer) = std::os::unix::net::UnixStream::pair()?;
    drop(peer);
    let out = std::process::Command::new(shell)
        .args([flag, script])
        .env_clear()
        .envs(env)
        .stdin(std::os::fd::OwnedFd::from(stdin))
        .output()?;
    anyhow::ensure!(
        out.stderr.is_empty(),
        "{shell} {flag}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    anyhow::ensure!(out.status.success(), "{shell} {flag}: {script}: {}", out.status);
    Ok(String::from_utf8(out.stdout)?)
}

#[test]
fn every_tool_resolves_to_its_wrapper_after_a_profile_that_prepends_to_path() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(Some(1))?;
    hostile_home(&dir)?;
    let env = lane(&cfg, &dir)?;
    let bin = pool(&cfg, "app")?.root.join("bin");
    let home = dir.0.display();
    for shell in host_shells() {
        for flag in ["-c", "-lc"] {
            if flag == "-lc" && !bash_like(shell) {
                continue;
            }
            for tool in super::launch::TOOLS {
                let want = format!("{}\n", bin.join(tool).display());
                assert_eq!(
                    say(shell, flag, &format!("command -v {tool}"), &env)?,
                    want,
                    "{shell} {flag}"
                );
            }
            let seen = match (shell, flag) {
                ("/bin/zsh", "-c") => ".zshenv,".to_owned(),
                ("/bin/zsh", _) => format!(".zshenv,{home}/zsh-user/.zprofile,{home}/zsh-user/.zlogin,"),
                (_, "-c") => String::new(),
                ("/bin/bash", _) => ".bash_profile,".to_owned(),
                _ => ".profile,".to_owned(),
            };
            assert_eq!(
                say(shell, flag, "echo \"${SEEN-}\"", &env)?,
                format!("{seen}\n"),
                "{shell} {flag}"
            );
        }
    }
    Ok(())
}

#[test]
fn nested_shells_and_a_path_reset_after_startup_still_find_the_wrappers() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(Some(1))?;
    let real = hostile_home(&dir)?;
    let env = lane(&cfg, &dir)?;
    let want = format!("{}\n", pool(&cfg, "app")?.root.join("bin/cargo").display());
    let snapshot = dir.0.join("snapshot");
    fs::write(&snapshot, format!("export PATH={}:/usr/bin:/bin\n", real.display()))?;
    let reset = format!(". {} && eval 'command -v cargo'", snapshot.display());
    for shell in host_shells() {
        for flag in ["-c", "-lc"] {
            if !bash_like(shell) {
                continue;
            }
            for inner in host_shells().into_iter().filter(|s| bash_like(s)) {
                let nested = format!("{inner} -lc 'command -v cargo'");
                assert_eq!(say(shell, flag, &nested, &env)?, want, "{shell} {flag}: {nested}");
            }
            assert_eq!(
                say(shell, flag, "(command -v cargo) | cat", &env)?,
                want,
                "{shell} {flag}"
            );
            assert_eq!(
                say(shell, flag, "exec env sh -c 'command -v cargo'", &env)?,
                want,
                "{shell} {flag}"
            );
            assert_eq!(
                say(shell, flag, "false; echo $?; [ a = b ] || echo no", &env)?,
                "1\nno\n"
            );
            if shell != "/bin/sh" {
                assert_eq!(say(shell, flag, &reset, &env)?, want, "{shell} {flag}: {reset}");
            }
        }
    }
    Ok(())
}

#[test]
fn script_files_run_as_they_do_without_the_hooks() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(Some(1))?;
    hostile_home(&dir)?;
    let env = lane(&cfg, &dir)?;
    let plain = "set -e\necho start\n[ a = a ]\necho finished\n";
    let lists = "set -eu\n[ a = b ] || echo no\nif [ a = b ]; then echo yes; fi\n! [ a = b ]\n\
                 echo \"$(exec 2>&1; [ a = a ] && echo clean)\"\ntrue && [ -d / ]\n";
    let file = dir.0.join("script");
    for (head, body, want) in [
        ("#!/bin/sh", plain, "start\nfinished\n"),
        ("#!/bin/sh", lists, "no\nclean\n"),
    ] {
        script(&file, &format!("{head}\n{body}"))?;
        for shell in host_shells() {
            for flag in ["-c", "-lc"] {
                for start in ["", "sh ", "/bin/sh "] {
                    let run = format!("{start}{}", file.display());
                    assert_eq!(say(shell, flag, &run, &env)?, want, "{shell} {flag}: {run}: {body}");
                }
            }
        }
    }
    if bash_like("/bin/sh") {
        script(&file, "#!/bin/sh\n[ a = a ]\nsh -lc 'command -v cargo'\n")?;
        let want = format!("{}\n", pool(&cfg, "app")?.root.join("bin/cargo").display());
        for shell in host_shells() {
            assert_eq!(
                say(shell, "-c", &format!("sh {}", file.display()), &env)?,
                want,
                "{shell}"
            );
        }
    }
    Ok(())
}

#[test]
fn the_shell_check_names_each_bypass_and_rechecks_an_edited_shell() -> Result<()> {
    let dir = Fixture::make()?;
    let mut cfg = dir.config(Some(3))?;
    let real = hostile_home(&dir)?;
    let shell = dir.0.join("shell");
    let honest = "#!/bin/sh\nexec /bin/sh -c \"$2\"\n";
    script(&shell, honest)?;
    cfg.heavy_shells = vec![shell.clone()];
    assert_eq!(super::bypasses(&cfg), Vec::<String>::new());
    super::enforce(&mut cfg);
    assert!(cfg.command_mode() && cfg.repo("app")?.command_pool.is_some());

    script(
        &shell,
        &format!("#!/bin/sh\nPATH=\"{}:$PATH\"\nexec /bin/sh -c \"$2\"\n", real.display()),
    )?;
    let found = super::bypasses(&cfg);
    assert_eq!(found.len(), 2, "{found:?}");
    for (line, flag) in found.iter().zip(["-c", "-lc"]) {
        assert!(
            line.starts_with(&format!("`{} {flag}` bypasses", shell.display())),
            "{line}"
        );
        assert!(line.contains("cargo, cargo-nextest") && line.contains(&*real.join("cargo").to_string_lossy()));
    }
    super::enforce(&mut cfg);
    assert!(cfg.heavy_commands && !cfg.command_mode());
    assert!(cfg.repo("app")?.command_pool.is_none());
    let slots = crate::heavy::HeavySlots::snapshot(&cfg)?;
    assert_eq!((slots.command_mode, slots.max, slots.bypass), (false, 3, found));
    let saved = dir.0.join("saved.toml");
    cfg.save(&saved)?;
    assert!(
        Config::load(&saved)?.command_mode(),
        "a fallback is never written to the config"
    );

    for (body, said) in [
        ("#!/bin/sh\nexit 0\n", "answered for 0 of"),
        ("#!/nonexistent\n", "could not be checked"),
    ] {
        script(&shell, body)?;
        let mut cfg = cfg.clone();
        cfg.heavy_bypass.clear();
        configure(&mut cfg, Some(&dir.0.join("config.toml")));
        assert!(super::bypasses(&cfg).iter().all(|l| l.contains(said)));
        assert_eq!(super::bypasses(&cfg).len(), 2);
    }
    Ok(())
}

#[test]
fn outdated_shell_hooks_are_rewritten_and_links_refused() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(None)?;
    let app = cfg.repo("app")?;
    let hook = pool(&cfg, "app")?.root.join("path.bash");
    app.agent_env("impl", None)?;
    let current = fs::read_to_string(&hook)?;
    fs::write(&hook, "export PATH=/old\n")?;
    app.agent_env("impl", None)?;
    assert_eq!(fs::read_to_string(&hook)?, current);
    fs::remove_file(&hook)?;
    std::os::unix::fs::symlink(dir.0.join("config.toml"), &hook)?;
    assert!(app.agent_env("impl", None).is_err());
    Ok(())
}

#[test]
fn a_failed_check_is_reused_briefly_but_never_by_a_lasting_decision() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(Some(1))?;
    let (shell, log) = (dir.0.join("shell"), dir.0.join("starts"));
    let body = |end: &str| format!("#!/bin/sh\necho start >>'{}'\n{end}\n", log.display());
    let mut cfg = Config {
        heavy_shells: vec![shell.clone()],
        ..cfg
    };
    let starts = || fs::read_to_string(&log).map_or(0, |s| s.lines().count());
    script(&shell, &body("exit 0"))?;
    for _ in 0..3 {
        let mut opened = cfg.clone();
        super::enforce_recent(&mut opened);
        assert_eq!(opened.heavy_bypass.len(), 2);
    }
    assert_eq!(starts(), 2, "one login and one plain start serve every open");
    assert_eq!(super::bypasses(&cfg).len(), 2);
    assert_eq!(starts(), 4, "a running service asks again");

    let record = cfg.state_db.with_extension("heavy").join("shells.json");
    let mut stored: serde_json::Value = serde_json::from_str(&fs::read_to_string(&record)?)?;
    stored["at"] = (crate::db::Store::now_ts() - 61).into();
    fs::write(&record, stored.to_string())?;
    super::enforce_recent(&mut cfg.clone());
    assert_eq!(starts(), 6, "a stored failure expires");

    script(&shell, &body("exec /bin/sh -c \"$2\""))?;
    super::enforce_recent(&mut cfg);
    assert!(cfg.command_mode(), "a repaired shell is asked at once");
    super::enforce(&mut cfg);
    assert_eq!(starts(), 8, "a pass is still reused");
    Ok(())
}

#[test]
fn a_shell_that_is_slow_once_is_asked_again() -> Result<()> {
    let dir = Fixture::make()?;
    let cfg = dir.config(Some(1))?;
    let env = lane(&cfg, &dir)?;
    let (shell, seen) = (dir.0.join("shell"), dir.0.join("seen"));
    let slow = format!("[ -e '{0}' ] || {{ : >'{0}'; exec sleep 60; }}", seen.display());
    script(&shell, &format!("#!/bin/sh\n{slow}\nexec /bin/sh -c \"$2\"\n"))?;
    let limit = Duration::from_secs(4);
    assert_eq!(super::shells::bypass(&shell, "-c", &env, &dir.0, limit), None);
    assert!(seen.exists());

    script(&shell, "#!/bin/sh\nexec sleep 60\n")?;
    let said = super::shells::bypass(&shell, "-c", &env, &dir.0, Duration::from_millis(200));
    assert!(said.is_some_and(|s| s.contains("could not be checked")));
    Ok(())
}
