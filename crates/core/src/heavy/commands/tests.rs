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

/// Waits up to five seconds for `pool` to list exactly `count` entries, then returns its last snapshot. A dropped
/// permit only closes its lease, and a child another thread is forking inherits even close-on-exec descriptors
/// until it execs, so cleanup of a released entry is eventual. Capacity and admission assertions stay immediate.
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

/// Every drover-run heavy command (check and its retries, scheduled job, ratchet measure) keeps its own duplicate
/// of the locked lease on a fixed descriptor, even after resetting stdin, with `/dev/null` as its normal stdin.
/// Writing through that descriptor lands in the lease file, which proves it is the locked open file itself.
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
    let (ok, tail) = crate::worktree::run_check_command_leased(&dir.0, &cmd, &env, Some(permit.lease()))?;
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

/// A scheduled job or check that exits normally while a detached child still holds the lease (with or without
/// resetting that child's stdin) keeps its slot busy until the child exits; only then can another repo start.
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
            crate::worktree::run_check_command_leased(&dir.0, &cmd, &env, Some(permit.lease()))?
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
