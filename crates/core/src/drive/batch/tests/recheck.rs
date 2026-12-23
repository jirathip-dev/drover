use super::rig::{Rig, GATE};
use crate::config::ProviderKind;
use crate::model::IssueStage;
use anyhow::Result;

const FLAKE: &str = "test -e ../flaked || { touch ../flaked; echo flake; exit 1; }";

fn anvil(batch_max: Option<usize>, gate: &str) -> Result<Rig> {
    let mut rig = Rig::new(batch_max, gate)?;
    let repo = rig.repo_mut()?;
    repo.provider = ProviderKind::Anvil;
    repo.ci_flaky_retries = 0;
    rig.restart()?;
    Ok(rig)
}

fn end_lanes(rig: &Rig) -> Result<()> {
    let live = rig.lanes.with_state(|s| {
        let running = s.lanes.values().filter(|l| l.state == "running");
        running.map(|l| (l.name.clone(), l.role.clone())).collect::<Vec<_>>()
    })?;
    for (name, role) in live {
        let said = match role.as_deref() {
            Some("review") => "fine\nVERDICT: PASS",
            _ => "nothing to change",
        };
        rig.lanes.finish_lane(&name, 0, said)?;
    }
    Ok(())
}

fn story(rig: &Rig, issue: u64) -> Result<Vec<String>> {
    for _ in 0..10 {
        rig.drive()?;
        end_lanes(rig)?;
    }
    let mut own = rig.events()?;
    own.retain(|e| e.issue == Some(issue));
    let mut kinds: Vec<String> = own.into_iter().map(|e| e.kind).collect();
    kinds.retain(|k| k.starts_with("checks-") || k.starts_with("spawn-") || k == "merged");
    Ok(kinds)
}

#[test]
fn a_flaky_check_is_run_again_after_a_fix_that_changed_nothing() -> Result<()> {
    for batch_max in [None, Some(4)] {
        let rig = anvil(batch_max, FLAKE)?;
        let issue = rig.reviewed("a.txt", "a")?;
        assert_eq!(
            story(&rig, issue)?,
            ["checks-fail", "spawn-fix", "checks-pass", "spawn-review", "merged"],
            "{batch_max:?}"
        );
        let entry = rig.entry(issue)?;
        assert_eq!((entry.stage, entry.round, rig.runs()), (IssueStage::Merged, 1, 2));
    }
    Ok(())
}

#[test]
fn a_second_failure_with_nothing_changed_asks_the_owner() -> Result<()> {
    for batch_max in [None, Some(4)] {
        let rig = anvil(batch_max, "false")?;
        let issue = rig.reviewed("a.txt", "a")?;
        assert_eq!(
            story(&rig, issue)?,
            ["checks-fail", "spawn-fix", "checks-fail"],
            "{batch_max:?}"
        );
        assert_eq!(rig.runs(), 2);
        let asks = rig.svc()?.list_asks(Some("demo"), true)?;
        let questions: Vec<&str> = asks.iter().map(|a| a.question.as_str()).collect();
        assert!(
            matches!(questions[..], [q] if q.contains("failed again with unchanged code and PR description")),
            "{questions:?}"
        );
    }
    Ok(())
}

#[test]
fn a_pr_that_owes_a_recheck_joins_no_batch() -> Result<()> {
    let rig = anvil(Some(4), &format!("{FLAKE}; {GATE}"))?;
    let failed = rig.reviewed("a.txt", "a")?;
    rig.drive_times(2)?;
    assert_eq!(rig.entry(failed)?.stage, IssueStage::Fix);
    let ready = [rig.reviewed("b.txt", "b")?, rig.reviewed("c.txt", "c")?];
    end_lanes(&rig)?;
    rig.drive()?;
    let batches = rig.svc()?.with_store(|s| s.batches("demo"))?;
    let members: Vec<u64> = batches.iter().flat_map(|b| b.members.iter().map(|m| m.issue)).collect();
    assert_eq!(members, ready);
    story(&rig, failed)?;
    rig.assert_landed(&ready)?;
    assert_eq!(rig.entry(failed)?.stage, IssueStage::Merged);
    rig.assert_only_checked_heads_pass()
}

#[test]
fn a_body_left_after_the_recheck_passed_is_not_published_unchecked() -> Result<()> {
    let rig = anvil(Some(4), FLAKE)?;
    let issue = rig.reviewed("a.txt", "a")?;
    rig.drive_times(2)?;
    end_lanes(&rig)?;
    rig.drive()?;
    assert_eq!((rig.runs(), rig.count("checks-pass")?), (2, 1));
    let checked = rig.member_pr(issue)?.body;
    rig.leave_body(issue, "later words")?;
    rig.drive()?;
    assert_eq!(rig.count("spawn-review")?, 1);
    assert_eq!(rig.member_pr(issue)?.body, checked);
    Ok(())
}
