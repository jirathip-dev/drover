use super::chained::{chained, runs};
use super::Rig;
use crate::config::runners::RunnerName;
use crate::drive::checks::repeat::Rounds;
use crate::model::CheckState;
use crate::process::Clock;
use crate::worktree::manager::WorktreeManager;
use anyhow::{bail, ensure, Context, Result};
use drover_checks::test_support::git;
use serde_json::json;
use std::cell::Cell;
use std::time::Duration;

const BASE: &str = "refs/remotes/origin/staging";

#[test]
fn issue_440_the_gates_left_by_a_remote_run_never_grow_into_a_whole_local_check() -> Result<()> {
    for says in ["after", "liar", "cut", "both"] {
        let left = format!("mac {says} pass");
        let mut rig = Rig::new(&[("rust/test", "mac pass pass"), ("swift/test", &left)])?;
        rig.cfg.check_runners = vec![RunnerName::Runners];
        let held = rig.verdict(RunnerName::Runners, rig.command())?;
        assert!(held.is_err() && rig.remote_pass.borrow().is_some(), "{held:?}");
        assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Pass, "{says}");
        let log = rig.log()?;
        let two = ["here rust/test", "here swift/test"];
        assert_eq!(log[..2], ["here core/hygiene", "boat all"]);
        assert_eq!(log[2..], [two, two].concat(), "{says}");
        let repeat = &rig.events("checks-repeat")?[0];
        assert_eq!(
            (&repeat["failed_gates"], &repeat["whole"]),
            (&json!(["swift/test"]), &json!(false))
        );
    }
    Ok(())
}

#[test]
fn issue_440_a_check_with_only_the_measurement_left_never_calls_gatekeeper() -> Result<()> {
    let rig = Rig::new(&[("rust/test", "mac")])?;
    assert!(rig.verdict(RunnerName::Runners, rig.command())?.is_err());
    rig.remote_pass.borrow_mut().as_mut().context("a pass")?.left.clear();
    let (log, lists) = (rig.log()?, rig.lists()?);
    rig.break_the_plan("exit 2")?;
    assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Pass);
    assert_eq!((rig.log()?, rig.lists()?), (log, lists));

    let rounds = Rounds {
        cfg: &rig.cfg,
        cwd: &rig.cwd,
        command: &rig.command(),
        limit: Some(Duration::from_secs(600)),
        ready: &|_| Ok(()),
        run: &|command, _| bail!("ran {command}"),
        note: &|_| bail!("a repeat"),
    };
    let clock = Clock::start(Duration::from_secs(60));
    let end = clock.end();
    let ended = rounds.go(Some(&[]), Some(clock), 1)?;
    assert!(ended.ok && end.is_some());
    assert_eq!(ended.clock.context("a clock")?.end(), end);
    Ok(())
}

#[test]
fn issue_440_gates_left_for_this_host_do_not_run_without_a_plan() -> Result<()> {
    let left = [("rust/test", "mac red"), ("swift/test", "after pass")];
    for (retries, how, broken) in [(0, "exit 2", 1), (1, "exit 2", 2), (1, "echo '{'; exit 0", 2)] {
        let rig = chained(&left, retries)?;
        assert!(rig.verdict(RunnerName::Runners, rig.command())?.is_err());
        let (before, lists) = (rig.log()?, rig.lists()?);
        rig.break_the_plan(how)?;
        assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Fail);
        assert_eq!(rig.log()?, before, "{how}");
        assert_eq!(rig.lists()?, lists + broken, "{how}");
        let fail = &rig.events("checks-fail")?[0];
        let tail = fail["tail"].as_str().context("a tail")?;
        assert!(tail.contains("rust/test, swift/test did not run: no plan"), "{tail}");
    }
    Ok(())
}

#[test]
fn issue_440_gates_left_for_this_host_run_once_a_repeat_can_plan_them() -> Result<()> {
    let rig = chained(&[("rust/test", "mac pass"), ("swift/test", "after pass")], 1)?;
    assert!(rig.verdict(RunnerName::Runners, rig.command())?.is_err());
    rig.break_the_plan("rm \"$ctl/broken\"; exit 2")?;
    assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Pass);
    assert_eq!(runs(&rig)?, ["boat all", "here rust/test", "here swift/test"]);
    let repeat = &rig.events("checks-repeat")?[0];
    assert_eq!((&repeat["failed_gates"], &repeat["whole"]), (&json!([]), &json!(false)));
    Ok(())
}

fn left_by_a_remote_run() -> Result<Rig> {
    let mut rig = Rig::new(&[("rust/test", "mac pass")])?;
    rig.cfg.ci_flaky_retries = 0;
    assert!(rig.verdict(RunnerName::Runners, rig.command())?.is_err());
    Ok(rig)
}

#[test]
fn issue_439_a_slow_recovery_of_the_base_is_no_failed_plan_for_the_gates_left_here() -> Result<()> {
    let limit = Duration::from_secs(600);
    for (fetch, back) in [(Duration::from_secs(65), true), (limit, false)] {
        let rig = left_by_a_remote_run()?;
        let left = rig.remote_pass.borrow().as_ref().context("a pass")?.left.clone();
        assert_eq!(left, ["rust/test"]);
        let (runs, env) = (Cell::new(0), rig.cfg.lane_env()?);
        let rounds = Rounds {
            cfg: &rig.cfg,
            cwd: &rig.cwd,
            command: &rig.command(),
            limit: Some(limit),
            ready: &|left| {
                let left = left.context("no limit")?;
                ensure!(left.run > fetch, "no base");
                Ok(())
            },
            run: &|command, _| {
                runs.set(runs.get() + 1);
                rig.trees.run_checks(&rig.cwd, command, &env)
            },
            note: &|_| bail!("a repeat"),
        };
        let ended = rounds.go(Some(&left), Some(Clock::start(limit)), 0);
        if back {
            assert!(ended?.ok);
            assert_eq!(runs.get(), 2, "the plan and the gate");
        } else {
            assert!(ended.is_err_and(|err| err.to_string() == "no base"), "a verdict");
            assert_eq!(runs.get(), 0, "a command ran without a base");
        }
    }
    Ok(())
}

#[test]
fn issue_439_the_gates_left_here_get_a_missing_base_back_or_no_verdict() -> Result<()> {
    let rig = left_by_a_remote_run()?;
    let origin = rig.cwd.with_file_name("origin.git");
    let at = origin.display().to_string();
    git(&rig.cwd, &["clone", "-q", "--bare", ".", &at])?;
    git(&rig.cwd, &["remote", "add", "origin", &at])?;
    let away = origin.with_file_name("away");
    std::fs::rename(&origin, &away)?;
    git(&rig.cwd, &["update-ref", "-d", BASE])?;
    let (log, lists) = (rig.log()?, rig.lists()?);
    let err = rig.check(RunnerName::Local, rig.command()).err().context("a verdict")?;
    assert!(format!("{err:#}").contains("`origin/staging` is missing"), "{err:#}");
    assert_eq!((rig.log()?, rig.lists()?), (log, lists));
    assert_eq!(rig.events("checks-fail")?.len(), 0);
    std::fs::rename(&away, &origin)?;
    assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Pass);
    git(&rig.cwd, &["rev-parse", "--verify", BASE])?;
    Ok(())
}

#[test]
fn issue_439_a_base_lost_while_a_remote_check_is_planned_is_back_for_hygiene() -> Result<()> {
    let rig = Rig::new(&[("rust/test", "mac")])?;
    git(&rig.cwd, &["remote", "add", "origin", "."])?;
    rig.break_the_plan(&format!("git update-ref -d {BASE}"))?;
    assert!(rig.verdict(RunnerName::Runners, rig.command())?.is_err());
    assert_eq!(rig.log()?, ["here core/hygiene", "boat all"]);
    git(&rig.cwd, &["rev-parse", "--verify", BASE])?;
    Ok(())
}
