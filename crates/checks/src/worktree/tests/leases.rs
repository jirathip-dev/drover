use crate::config::{Config, RepoConfig};
use crate::heavy::commands::{status, Command, Pool, LEASE_FD, WAIT};
use crate::scratch::ScratchDir;
use crate::worktree::{run_check_command_leased, Bounds};
use anyhow::{Context, Result};
use std::fs;
use std::path::Path;
use std::time::Duration;

fn one_slot(dir: &Path) -> Result<Config> {
    let heavy = RepoConfig {
        heavy: true,
        ..RepoConfig::default()
    };
    let cfg = Config {
        state_db: dir.join("state.db"),
        heavy_commands: true,
        max_heavy_in_flight: Some(1),
        repo: ["app", "lib"].map(|name| (name.to_owned(), heavy.clone())).into(),
        ..Config::default()
    };
    let path = dir.join("config.toml");
    cfg.save(&path)?;
    Config::load(&path)
}

fn pool<'a>(cfg: &'a Config, name: &str) -> Result<&'a Pool> {
    cfg.repo(name)?.command_pool.as_ref().context("pool expected")
}

fn released(cfg: &Config) -> Result<Vec<Command>> {
    let none = crate::lockfile::wait_within(Duration::from_secs(5), || -> Result<Option<Vec<Command>>> {
        let now = status(cfg)?;
        Ok(now.is_empty().then_some(now))
    })?;
    none.map_or_else(|| status(cfg), Ok)
}

#[test]
fn checks_jobs_and_measures_keep_the_lease_after_resetting_stdin() -> Result<()> {
    use crate::ratchet::measure::Runner;
    let dir = ScratchDir::new("heavy-leases")?;
    let cfg = one_slot(&dir)?;
    let app = pool(&cfg, "app")?;
    let cmd = format!("exec 0</dev/null; cat; printf held >&{LEASE_FD}");
    let queue = cfg.state_db.with_extension("heavy");
    let lease = queue.join("lease-0.lock");
    let lease_text =
        || -> Result<String> { Ok(fs::read_to_string(&lease)?.trim_start_matches(char::from(0)).to_owned()) };

    let permit = app.check(1, Duration::ZERO)?.context(WAIT)?;
    let env = std::collections::BTreeMap::from([("HOME".into(), dir.display().to_string())]);
    let (ok, tail) = run_check_command_leased(&dir, &cmd, &env, Some(permit.lease()), &Bounds::default())?;
    assert!(ok, "{tail}");
    assert_eq!(tail.trim(), "", "stdin must be empty");
    assert_eq!(lease_text()?, "held");

    fs::write(&lease, "")?;
    let runner = crate::ratchet::lab::ShellRunner::default().leased(Some(permit.lease().try_clone()?));
    assert_eq!(runner.run(&dir, &cmd, 30)?, "");
    assert_eq!(lease_text()?, "held");
    fs::write(&lease, "")?;
    drop((runner, permit));

    let unleased = format!("[ ! -e /dev/fd/{LEASE_FD} ] && cat");
    let (ok, tail) = crate::worktree::run_check_command(&dir, &unleased, &env)?;
    assert!(ok && tail.trim().is_empty(), "{tail}");

    let repo = cfg.repo("app")?;
    let (ok, tail) = crate::worktree::run_repo_check(repo, &dir, &cmd)?;
    assert!(ok, "{tail}");
    let held = fs::read_dir(&queue)?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("lease-"))
        .filter(|e| fs::read_to_string(e.path()).is_ok_and(|s| s == "held"))
        .count();
    assert_eq!(held, 1);
    assert_eq!(released(&cfg)?, Vec::<Command>::new());
    Ok(())
}

#[test]
fn a_normal_exit_keeps_the_slot_while_a_detached_child_holds_the_lease() -> Result<()> {
    let dir = ScratchDir::new("heavy-leases")?;
    let cfg = one_slot(&dir)?;
    let app = pool(&cfg, "app")?;
    let lib = pool(&cfg, "lib")?;
    let env = std::collections::BTreeMap::from([("HOME".into(), dir.display().to_string())]);
    for (n, (redirect, job)) in [("", true), ("</dev/null", true), ("", false), ("</dev/null", false)]
        .into_iter()
        .enumerate()
    {
        let (go, away) = (dir.join(format!("go-{n}")), dir.join(format!("away-{n}")));
        let child = "setpgrp; open(F, \">\", shift); close(F); select(undef, undef, undef, 0.05) until -e $ARGV[0]";
        let cmd = format!(
            "perl -e '{child}' '{away}' '{go}' {redirect} >/dev/null 2>&1 & while [ ! -e '{away}' ]; do sleep 0.05; done",
            away = away.display(),
            go = go.display()
        );
        let (ok, tail) = if job {
            crate::worktree::run_repo_check(cfg.repo("app")?, &dir, &cmd)?
        } else {
            let permit = app.check(1, Duration::ZERO)?.context(WAIT)?;
            run_check_command_leased(&dir, &cmd, &env, Some(permit.lease()), &Bounds::default())?
        };
        assert!(ok, "{tail}");
        let active = status(&cfg)?.iter().filter(|c| c.started_at.is_some()).count();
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
            released(&cfg)?,
            Vec::<Command>::new(),
            "case {n}: released entries remain"
        );
    }
    Ok(())
}
