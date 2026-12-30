use super::super::super::{set_pr_head, sh_git};
use super::super::Rig;
use crate::lockfile::wait_within;
use crate::model::CheckState;
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::time::Duration;

const SLOW: &str = r#"#!/bin/sh
trap 'echo cleaned >>CTL/log; exit 143' TERM
echo run >>CTL/log
i=0
while [ ! -e CTL/go ] && [ -d CTL ] && [ $i -lt 1200 ]; do i=$((i+1)); sleep 0.05; done
echo "the check says $(cat CTL/exit)"
[ ! -e CTL/says ] || cat CTL/says >&2
mkdir -p target/gatekeeper
echo '{"jobs":[{"gates":[{"id":"core/pin","outcome":{"failed":{"exit":1}}}]}]}' >target/gatekeeper/report.json
echo done >>CTL/log
exit "$(cat CTL/exit)"
"#;

fn rig(tag: &str, exit: u8) -> Result<Rig> {
    let r = Rig::new(tag, "pass", |cfg| {
        let ctl = cfg.work_dir.with_file_name("ctl");
        cfg.state_db = cfg.work_dir.with_file_name("state.db");
        crate::heavy::commands::share_turns(cfg, &ctl);
        if let Some(demo) = cfg.repo.get_mut("demo") {
            demo.check_cmd = Some(ctl.join("slow").display().to_string());
            demo.check_runners = Vec::new();
        }
    })?;
    super::super::script(&r.ctl.join("slow"), &SLOW.replace("CTL", &r.ctl.display().to_string()))?;
    std::fs::write(r.ctl.join("exit"), exit.to_string())?;
    std::fs::create_dir_all(r.dir.join("work/demo"))?;
    std::os::unix::fs::symlink(r.dir.join("repo/.git"), r.dir.join("work/demo/repo.git"))?;
    Ok(r)
}

fn place(r: &Rig, issue: u64) -> PathBuf {
    r.dir.join(format!("repo/.git/worktrees/wt-{issue}/drover-checks"))
}

fn logged(r: &Rig, lines: &[&str]) -> Result<()> {
    let seen = wait_within(Duration::from_secs(20), || {
        r.log().map(|log| (log == lines).then_some(()))
    })?;
    seen.with_context(|| format!("{:?} is not {lines:?}", r.log()))
}

fn drover_ends_during_the_check(r: &Rig, issue: u64) -> Result<()> {
    r.start()?;
    logged(r, &["run"])?;
    r.svc.drain_check_worker();
    assert_eq!(r.waiting(issue)?, "checks running");
    let run = std::fs::read_dir(place(r, issue))?.next().context("no record")??.path();
    let lost = format!("{}-0-Thu-Jan-1-00.00.00-1970", std::process::id());
    std::fs::rename(&run, run.with_file_name(lost))?;
    Ok(())
}

fn lane_gets_a_turn(r: &Rig) -> Result<bool> {
    let cfg = r.svc.read_cfg()?;
    let turns = cfg.repo("demo")?.rounds.turns.as_ref().context("no turns")?;
    Ok(turns.wait("fix", Some(99), Duration::ZERO, &|| Ok(()))?.is_some())
}

fn started(r: &Rig) -> Result<usize> {
    let all = r.svc.recent_events(Some("demo"), 200)?;
    Ok(all.iter().filter(|e| e.kind == "checks-started").count())
}

#[test]
fn issue_430_a_restart_takes_back_the_running_check_of_the_same_head() -> Result<()> {
    for (exit, state) in [(0, CheckState::Pass), (1, CheckState::Fail)] {
        let r = rig("restart-same", exit)?;
        let (issue, head) = r.pr("evidence")?;
        drover_ends_during_the_check(&r, issue)?;
        assert!(!lane_gets_a_turn(&r)?, "a lane got the turn during the restart");
        let next = r.restarted()?;
        next.drive_daemon(None, "tick")?;
        next.drive_daemon(None, "tick")?;
        assert_eq!((r.log()?, r.state(&head)?), (vec!["run".to_string()], None));
        assert!(!lane_gets_a_turn(&r)?, "a lane got the turn after the restart");
        r.let_go("go")?;
        next.wait_check_worker();
        assert!(lane_gets_a_turn(&r)?, "its turn ended with it");
        assert_eq!(r.log()?, ["run", "done"]);
        assert_eq!(r.state(&head)?, Some(state));
        assert_eq!((started(&r)?, std::fs::read_dir(place(&r, issue))?.count()), (1, 0));
        assert_eq!(r.event("checks-taken-back")?.data["head_sha"], head);
    }
    Ok(())
}

fn holders(r: &Rig) -> Result<Vec<PathBuf>> {
    let turns = std::fs::read_dir(r.dir.join("state.full-checks"))?;
    let all: std::io::Result<Vec<_>> = turns.map(|file| Ok(file?.path())).collect();
    let is_holder = |path: &PathBuf| path.to_string_lossy().contains("/holder-");
    Ok(all?.into_iter().filter(is_holder).collect())
}

#[test]
fn issue_527_a_check_taken_back_beside_the_check_of_a_lane_counts_at_once() -> Result<()> {
    let r = rig("restart-beside", 0)?;
    let (issue, head) = r.pr("evidence")?;
    drover_ends_during_the_check(&r, issue)?;
    for holder in holders(&r)? {
        std::fs::remove_file(holder)?;
    }
    let cfg = r.svc.read_cfg()?;
    let turns = cfg.repo("demo")?.rounds.turns.as_ref().context("no turns")?;
    let look = || Ok(());
    let turn = |lane| turns.wait("fix", Some(lane), Duration::ZERO, &look);
    let first = turn(98)?.context("no turn for the lane")?;
    let next = r.restarted()?;
    next.drive_daemon(None, "tick")?;
    let long = Duration::from_secs(20);
    wait_within(long, || holders(&r).map(|all| (!all.is_empty()).then_some(())))?.context("no turn")?;
    drop(first);
    assert!(turn(99)?.is_none(), "a lane started beside the check");
    r.let_go("go")?;
    next.wait_check_worker();
    assert_eq!(
        (r.log()?, r.state(&head)?),
        (vec!["run".into(), "done".into()], Some(CheckState::Pass))
    );
    assert!(turn(99)?.is_some(), "its turn ended with it");
    Ok(())
}

#[test]
fn issue_430_a_restart_uses_the_result_of_a_check_that_ended_meanwhile() -> Result<()> {
    let r = rig("restart-ended", 1)?;
    let (issue, head) = r.pr("evidence")?;
    drover_ends_during_the_check(&r, issue)?;
    r.let_go("go")?;
    logged(&r, &["run", "done"])?;
    let next = r.restarted()?;
    next.drive_daemon(None, "tick")?;
    next.wait_check_worker();
    assert_eq!(r.log()?, ["run", "done"]);
    assert_eq!(r.state(&head)?, Some(CheckState::Fail));
    let told = r.event("checks-fail")?.data;
    assert_eq!(told["failed_gates"], serde_json::json!(["core/pin"]));
    assert!(told["tail"]
        .as_str()
        .is_some_and(|tail| tail.contains("the check says 1")));
    assert_eq!(std::fs::read_dir(place(&r, issue))?.count(), 0);
    Ok(())
}

#[test]
fn issue_430_a_restart_ends_the_check_of_an_old_head_before_it_checks_the_new_one() -> Result<()> {
    let r = rig("restart-moved", 0)?;
    let (issue, head) = r.pr("evidence")?;
    drover_ends_during_the_check(&r, issue)?;
    let wt = r.dir.join(format!("wt-{issue}"));
    sh_git(&wt, &["commit", "-q", "--allow-empty", "-m", "more"])?;
    let new = sh_git(&wt, &["rev-parse", "HEAD"])?;
    let pr = r.entry(issue)?.pr_number.context("no PR")?;
    set_pr_head(&r.host, pr, &new)?;
    let next = r.restarted()?;
    next.drive_daemon(None, "tick")?;
    logged(&r, &["run", "cleaned", "run"])?;
    r.let_go("go")?;
    next.wait_check_worker();
    assert_eq!(r.log()?, ["run", "cleaned", "run", "done"]);
    assert_eq!((r.state(&head)?, r.state(&new)?), (None, Some(CheckState::Pass)));
    Ok(())
}

#[test]
fn issue_288_a_kept_check_that_the_host_stopped_is_no_verdict_also_after_a_restart() -> Result<()> {
    for restart in [false, true] {
        let r = rig("restart-full", 2)?;
        std::fs::write(
            r.ctl.join("says"),
            "gatekeeper: target: No space left on device (os error 28)",
        )?;
        let (issue, head) = r.pr("evidence")?;
        let next = if restart {
            drover_ends_during_the_check(&r, issue)?;
            let next = r.restarted()?;
            next.drive_daemon(None, "tick")?;
            next
        } else {
            r.start()?;
            r.svc.clone()
        };
        r.let_go("go")?;
        next.wait_check_worker();
        assert_eq!((r.log()?, r.state(&head)?), (vec!["run".into(), "done".into()], None));
        assert!(r.waiting(issue)?.contains("the host broke (try 1 of 5)"), "{restart}");
        assert_eq!(std::fs::read_dir(place(&r, issue))?.count(), 0);
    }
    Ok(())
}
