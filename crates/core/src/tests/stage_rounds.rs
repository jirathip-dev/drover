//! Stage lanes that end without their result count as failed rounds and escalate at `max_rounds` (#20).

use super::{acted, answer_stage, demo_service, finish};
use crate::config::RepoConfig;
use crate::host::RepoHost;
use crate::model::{IssueStage, QueueEntry};
use crate::service::DroverService;
use crate::shed::LaneRunner;
use anyhow::{anyhow, Result};

fn entry(svc: &DroverService, issue: u64) -> Result<QueueEntry> {
    svc.queue_list(Some("demo"), true)?
        .into_iter()
        .find(|e| e.issue == issue)
        .ok_or_else(|| anyhow!("#{issue} not queued"))
}

fn spawned(lanes: &crate::shed::FakeLaneRunner, role: &str) -> Result<usize> {
    lanes.with_state(|s| s.spawned.iter().filter(|l| l.role == role).count())
}

#[test]
fn empty_design_lanes_count_rounds_and_escalate_at_max_rounds() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        roles: vec!["impl".into(), "rev".into(), "design".into()],
        max_rounds: 2,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Add gadget", "AC: gadget works", &["design".into()])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));

    // First empty lane: round 1 of 2, the stage stays undone and respawns.
    finish(&lanes, "drv-demo-1-design", "")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&reports, "design stage left undone (no notes emitted); round 1/2"),
        "{reports:?}"
    );
    assert!(acted(&reports, "spawned design lane"), "{reports:?}");
    let e = entry(&svc, issue.number)?;
    assert!(e.workflow.done.is_empty(), "{:?}", e.workflow.done);
    assert_eq!(e.round, 1);

    // Second empty lane: rounds spent, an owner ask instead of another lane, and never impl.
    finish(&lanes, "drv-demo-1-design", "  \n")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "escalated ask"), "{reports:?}");
    assert!(!acted(&reports, "spawned"), "{reports:?}");
    let e = entry(&svc, issue.number)?;
    assert_eq!(e.stage, IssueStage::WaitingAsk);
    assert!(e.workflow.done.is_empty(), "{:?}", e.workflow.done);
    assert_eq!(spawned(&lanes, "design")?, 2);
    assert_eq!(spawned(&lanes, "impl")?, 0);

    // Later ticks keep waiting on the ask.
    assert!(!acted(&svc.drive_now(Some("demo"), "test")?, "spawned"));
    assert_eq!(spawned(&lanes, "design")?, 2);

    // Retrying from the ask runs the stage once more; notes then complete it.
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .find(|a| a.issue == Some(issue.number))
        .ok_or_else(|| anyhow!("no ask"))?;
    assert!(
        ask.options.iter().any(|o| o == "Retry design lane"),
        "{:?}",
        ask.options
    );
    svc.answer_ask(&ask.id, "Retry design lane", "owner")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));
    finish(&lanes, "drv-demo-1-design", "Plan: add gadget module.")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "harvested design stage"), "{reports:?}");
    let reports = answer_stage(&svc, issue.number, "design", "Approve and continue")?;
    assert!(acted(&reports, "spawned impl lane"), "{reports:?}");
    Ok(())
}

#[test]
fn verdictless_review_lanes_count_rounds_and_escalate_at_max_rounds() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 2,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Parse rows", "AC: rows parse", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    host.create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));

    // A review lane with no `VERDICT:` line: round 1 of 2, respawned.
    finish(&lanes, "drv-demo-1-review", "Looked at it, ran out of time.")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&reports, "review stage left undone (no verdict emitted); round 1/2"),
        "{reports:?}"
    );
    assert!(acted(&reports, "spawned review"), "{reports:?}");
    assert_eq!(entry(&svc, issue.number)?.round, 1);

    // Unreadable output is verdict-less too: rounds spent, escalated, not respawned.
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    lanes.with_state(|s| s.fail_read = true)?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    lanes.with_state(|s| s.fail_read = false)?;
    assert!(acted(&reports, "escalated ask"), "{reports:?}");
    assert!(!acted(&reports, "spawned"), "{reports:?}");
    let e = entry(&svc, issue.number)?;
    assert_eq!(e.stage, IssueStage::WaitingAsk);
    assert_eq!(e.round, 2);
    assert!(host.with_state(|s| s.merged_prs.is_empty())?);

    // Not respawned on later ticks.
    let before = spawned(&lanes, "review")?;
    assert!(!acted(&svc.drive_now(Some("demo"), "test")?, "spawned"));
    assert_eq!(spawned(&lanes, "review")?, before);
    assert!(lanes.list_lanes(Some("demo"))?.is_empty(), "no lane left running");
    Ok(())
}
