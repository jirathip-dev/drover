use super::Slot;
use crate::config::{Config, RepoConfig};
use crate::heavy::commands::{Permit, Pool, WAIT};
use crate::heavy::HeavySlots;
use crate::lockfile::wait_within;
use crate::process::running::Unsettled;
use crate::ratchet::lab::ShellRunner;
use crate::ratchet::measure::Runner;
use crate::scratch::ScratchDir;
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use crate::worktree::{Bounds, Keep};
use anyhow::{anyhow, Context, Result};
use std::cell::RefCell;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

const DOOMED: &str = "DROVER_TEST_DOOMED_CHECK";
const NAME: &str = "drive::slot::tests::restart::a_restart_ends_what_a_killed_drover_left_running_and_frees_its_lease";

const KEPT: &str = "issue-7-kept";

const UNENDED: &str = "perl -e 'if (!fork) { sleep 60; exit } setpgrp; open(F, \">away\"); close(F); \
                       for (1..1200) { last if -e \"go\"; select(undef, undef, undef, 0.05) }' >/dev/null 2>&1 & \
                       while ! [ -e away ]; do sleep 0.05; done";

fn config(dir: &Path) -> Result<Config> {
    let demo = RepoConfig {
        heavy: true,
        env: [("TMPDIR".to_string(), dir.display().to_string())].into(),
        ..RepoConfig::default()
    };
    let cfg = Config {
        state_db: dir.join("state.db"),
        work_dir: dir.join("work"),
        heavy_commands: true,
        max_heavy_in_flight: Some(1),
        repo: [("demo".to_string(), demo)].into(),
        ..Config::default()
    };
    let path = dir.join("config.toml");
    cfg.save(&path)?;
    Config::load(&path)
}

fn pool(cfg: &Config) -> Result<&Pool> {
    cfg.repo("demo")?.command_pool.as_ref().context("no command pool")
}

fn checkout(work: &Path, name: &str) -> Result<()> {
    let git = work.join("demo/repo.git/worktrees").join(name);
    std::fs::create_dir_all(&git)?;
    let cwd = work.join("demo").join(name);
    std::fs::create_dir_all(&cwd)?;
    std::fs::write(cwd.join(".git"), format!("gitdir: {}\n", git.display()))?;
    Ok(())
}

fn run_until_killed(dir: &Path, name: &str) -> Result<()> {
    let cfg = config(dir)?;
    let batch = name == "batch";
    let claim = serde_json::from_value(serde_json::json!({
        "repo": "demo", "issue": 7, "pr": 70, "branch": "b", "head": "h", "heavy": false, "overflow": false, "batch": batch,
    }))?;
    let _claimed = Arc::new(Slot::new(Some(&cfg.state_db))).claim(claim, 1)?;
    let permit = pool(&cfg)?.check(7, Duration::ZERO)?.context(WAIT)?;
    let (lease, cwd) = (permit.lease(), cfg.work_dir.join("demo").join(name));
    let work = format!(
        "exec 2>/dev/null; trap 'touch cleaned; exit 143' TERM; touch ready; i=0; \
         while [ -d '{}' ] && [ $i -lt 600 ]; do i=$((i+1)); sleep 0.1; done",
        dir.display()
    );
    let (trees, env) = (
        GitWorktreeManager {
            work_dir: cfg.work_dir.clone(),
        },
        cfg.repo("demo")?.lane_env()?,
    );
    if name == KEPT {
        let work =
            "echo before; touch ready; i=0; while ! [ -e go ] && [ $i -lt 600 ]; do i=$((i+1)); sleep 0.05; done; \
                    echo after; exit 3";
        let held = RefCell::default();
        let keep = Keep {
            note: KEPT,
            leave: &|| false,
            held: &held,
        };
        let bounds = Bounds {
            keep: Some(&keep),
            ..Bounds::default()
        };
        trees.run_checks_limited(&cwd, work, &env, Some(lease), &bounds)?;
    } else if batch {
        let tree = trees.batch_tree().context("no batch tree")?;
        tree.check(&cwd, &work, &env, Some(lease), &Bounds::default())?;
    } else if name == "issue-7" {
        trees.run_checks_limited(&cwd, &work, &env, Some(lease), &Bounds::default())?;
    } else {
        let measure = ShellRunner::default().leased(Some(lease.try_clone()?));
        measure.run(&cwd, &work, 600)?;
    }
    Ok(())
}

fn killed_drover_leaves_a_check(dir: &Path, name: &str, sign: &str) -> Result<()> {
    let mut drover = Command::new(std::env::current_exe()?)
        .args(["--exact", NAME])
        .env(DOOMED, serde_json::to_string(&(dir, name))?)
        .env("HOME", dir)
        .stdout(Stdio::null())
        .spawn()?;
    let ready = dir.join("work/demo").join(name).join(sign);
    let seen = wait_within(Duration::from_secs(20), || ready.try_exists().map(|r| r.then_some(())));
    drover.kill()?;
    drover.wait()?;
    seen?.with_context(|| format!("no check in {name}"))
}

#[test]
fn a_restart_ends_what_a_killed_drover_left_running_and_frees_its_lease() -> Result<()> {
    if let Ok(doomed) = std::env::var(DOOMED) {
        let (dir, name): (std::path::PathBuf, String) = serde_json::from_str(&doomed)?;
        return run_until_killed(&dir, &name);
    }
    for name in ["issue-7", "batch", "issue-7-ratchet-base"] {
        let dir = ScratchDir::new("restart")?;
        let cfg = config(&dir)?;
        checkout(&cfg.work_dir, name)?;
        killed_drover_leaves_a_check(&dir, name, "ready")?;

        let slots = Slot::new(Some(&cfg.state_db));
        let mut heavy = HeavySlots::from_lanes(&cfg, &[]);
        let next = |wait: u64| -> Result<Option<Permit>> { pool(&cfg)?.check(8, Duration::from_secs(wait)) };
        assert_eq!(slots.accounted(&mut heavy)?.len(), 0, "{name}: its slot is free");
        assert!(next(0)?.is_none(), "{name}: the check that is left holds the lease");
        let cleaned = cfg.work_dir.join("demo").join(name).join("cleaned");
        assert!(!cleaned.exists(), "{name}: a manual drive ends nothing");

        slots.look_back(&cfg.work_dir, &|_| false);
        assert!(cleaned.exists(), "{name}");
        assert!(next(5)?.is_some(), "{name}: the next check gets the lease");
    }
    Ok(())
}

#[test]
fn issue_430_a_check_writes_its_result_after_its_drover_was_killed() -> Result<()> {
    for ends_first in [true, false] {
        let dir = ScratchDir::new("restart-kept")?;
        let cfg = config(&dir)?;
        checkout(&cfg.work_dir, KEPT)?;
        killed_drover_leaves_a_check(&dir, KEPT, "ready")?;
        let cwd = cfg.work_dir.join("demo").join(KEPT);
        let slots = Slot::new(Some(&cfg.state_db));
        if ends_first {
            std::fs::write(cwd.join("go"), "")?;
            soon("the check never ended", || {
                Ok(pool(&cfg)?.check(8, Duration::ZERO)?.is_some())
            })?;
        }
        let mut taken = slots.look_back(&cfg.work_dir, &|note| note == KEPT);
        let run = taken.pop().context("the check was not taken back")?.running;
        assert!(slots.look_back(&cfg.work_dir, &|_| true).is_empty(), "it has an owner");
        std::fs::write(cwd.join("go"), "")?;
        let out = run.finish(Duration::from_secs(20).into(), &|| false, &|| false)?;
        assert_eq!(out.status.code(), Some(3), "ends first {ends_first}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "before\nafter\n");
    }
    Ok(())
}

fn slow_shell_start(dir: &Path) -> Result<()> {
    let wait = "touch starting; i=0; while [ -d \"$HOME\" ] && ! [ -e go ] && [ $i -lt 1200 ]; do \
                i=$((i+1)); sleep 0.05; done; touch gone_on\n";
    std::fs::write(dir.join(".profile"), wait)?;
    Ok(())
}

fn soon(what: &str, seen: impl Fn() -> Result<bool>) -> Result<()> {
    wait_within(Duration::from_secs(20), || seen().map(|seen| seen.then_some(())))?.with_context(|| what.to_string())
}

#[test]
fn a_drover_killed_while_the_shell_of_a_check_starts_leaves_nothing_that_can_not_be_ended() -> Result<()> {
    for restarts_first in [true, false] {
        let dir = ScratchDir::new("restart-early")?;
        let cfg = config(&dir)?;
        checkout(&cfg.work_dir, "issue-7")?;
        slow_shell_start(&dir)?;
        killed_drover_leaves_a_check(&dir, "issue-7", "starting")?;
        let cwd = cfg.work_dir.join("demo/issue-7");
        let slots = Slot::new(Some(&cfg.state_db));
        if restarts_first {
            assert!(
                pool(&cfg)?.check(8, Duration::ZERO)?.is_none(),
                "the shell holds the lease"
            );
            slots.look_back(&cfg.work_dir, &|_| false);
        } else {
            std::fs::write(cwd.join("go"), "")?;
            soon("the check never ran", || Ok(cwd.join("ready").exists()))?;
            slots.look_back(&cfg.work_dir, &|_| false);
        }
        assert_eq!(slots.unsettled("demo"), None);
        let next = pool(&cfg)?.check(8, Duration::from_secs(5))?;
        assert!(next.is_some(), "restarts first {restarts_first}: the lease is free");
        assert_eq!(cwd.join("gone_on").exists(), !restarts_first);
        assert_eq!(cwd.join("ready").exists(), !restarts_first);
        assert_eq!(cwd.join("cleaned").exists(), !restarts_first);
    }
    Ok(())
}

#[test]
fn a_check_whose_worker_can_not_be_ended_is_no_pass_and_the_next_drive_looks_for_it() -> Result<()> {
    let dir = ScratchDir::new("restart-unended")?;
    let cfg = config(&dir)?;
    checkout(&cfg.work_dir, "issue-7")?;
    let slots = Slot::new(Some(&cfg.state_db));
    slots.look_back(&cfg.work_dir, &|_| false);
    assert_eq!(slots.unsettled("demo"), None);

    let cwd = cfg.work_dir.join("demo/issue-7");
    let trees = GitWorktreeManager {
        work_dir: cfg.work_dir.clone(),
    };
    let permit = pool(&cfg)?.check(7, Duration::ZERO)?.context(WAIT)?;
    let (env, bounds) = (cfg.repo("demo")?.lane_env()?, Bounds::default());
    let ran = trees.run_checks_limited(&cwd, UNENDED, &env, Some(permit.lease()), &bounds);
    drop(permit);
    let err = ran.err().context("a check with a worker left counted")?;
    assert!(err.is::<Unsettled>(), "{err:#}");
    assert!(
        pool(&cfg)?.check(8, Duration::ZERO)?.is_none(),
        "the worker holds the only lease"
    );
    let place = cfg.work_dir.join("demo/repo.git/worktrees/issue-7/drover-checks");
    assert_eq!(std::fs::read_dir(&place)?.count(), 1, "the record stays");

    let looking = place.with_extension("lock");
    std::thread::scope(|scope| {
        let looked = scope.spawn(|| {
            let seen = soon("no look", || Ok(crate::lockfile::try_acquire(&looking)?.is_none()));
            std::fs::write(cwd.join("go"), "")?;
            seen
        });
        slots.look_back(&cfg.work_dir, &|_| false);
        looked.join().map_err(|_| anyhow!("the look was not watched"))?
    })?;
    assert_eq!(slots.unsettled("demo"), None);
    assert_eq!(std::fs::read_dir(&place)?.count(), 0);
    assert!(pool(&cfg)?.check(8, Duration::from_secs(5))?.is_some());
    Ok(())
}

#[test]
fn a_look_back_that_fails_holds_the_checks_of_that_repo_until_it_works() -> Result<()> {
    let dir = ScratchDir::new("restart-unread")?;
    let cfg = config(&dir)?;
    checkout(&cfg.work_dir, "issue-7")?;
    killed_drover_leaves_a_check(&dir, "issue-7", "ready")?;
    let place = cfg.work_dir.join("demo/repo.git/worktrees/issue-7/drover-checks");
    let run = std::fs::read_dir(place)?.next().context("no record")??.path();
    let (record, kept) = (run.join("record"), run.join("kept"));
    std::fs::rename(&record, &kept)?;
    std::fs::create_dir(&record)?;

    let slots = Slot::new(Some(&cfg.state_db));
    let cwd = cfg.work_dir.join("demo/issue-7");
    let trees = GitWorktreeManager {
        work_dir: cfg.work_dir.clone(),
    };
    let check = || trees.run_checks(&cwd, "touch second", &cfg.repo("demo")?.lane_env()?);
    for _ in 0..2 {
        slots.look_back(&cfg.work_dir, &|_| false);
        let why = slots.unsettled("demo").context("its checks may start")?;
        assert!(why.starts_with(super::super::LEFTOVER_WAIT), "{why}");
        assert_eq!(slots.unsettled("other"), None);
        assert!(check().is_err_and(|err| err.is::<Unsettled>()));
    }
    assert!(!cwd.join("cleaned").exists() && !cwd.join("second").exists());

    std::fs::remove_dir(&record)?;
    std::fs::rename(&kept, &record)?;
    slots.look_back(&cfg.work_dir, &|_| false);
    assert_eq!(slots.unsettled("demo"), None);
    assert!(cwd.join("cleaned").exists());
    assert!(check()?.0 && cwd.join("second").exists());
    Ok(())
}
