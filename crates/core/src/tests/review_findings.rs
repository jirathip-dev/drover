//! A failed review's or check's findings reach the issue, the verdict event and the next fix prompt (#27).

use super::{acted, demo_service, demo_service_with, finish, sample_entry, DummyWorktree};
use crate::config::RepoConfig;
use crate::drive::{findings_section, record_findings};
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::sync::Arc;

const FINDINGS: &str = "1. `parse_row` drops the last column.\n2. No test covers an empty input.";

fn last_fix_prompt(lanes: &FakeLaneRunner) -> Result<String> {
    lanes
        .with_state(|s| {
            s.spawned
                .iter()
                .rev()
                .find(|sp| sp.role == "fix")
                .map(|sp| sp.prompt.clone())
        })?
        .ok_or_else(|| anyhow!("no fix lane spawned"))
}

#[test]
fn review_converges_only_from_round_five() -> Result<()> {
    for round in [0, 4, 5, 12] {
        let (svc, host, lanes) = demo_service(RepoConfig {
            max_rounds: 12,
            ..RepoConfig::default()
        })?;
        let issue = host.create_issue("Parse rows", "AC", &[])?;
        let pr = host.create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
        let mut entry = svc.queue_add("demo", issue.number, "test")?;
        entry.pr_number = Some(pr.number);
        entry.round = round;
        svc.with_store(|s| s.queue_upsert(&entry))?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
        let prompt = lanes.with_state(|s| s.spawned.last().map_or_default(|l| l.prompt.clone()))?;
        assert!(prompt.contains(&format!("round {round}/12")), "{prompt}");
        assert!(prompt.contains(&pr.head_sha));
        assert!(prompt.contains("correctness, invariants, security, tests, and edge cases"));
        assert_eq!(prompt.contains("P0/P1"), round >= 5);
        assert_eq!(prompt.contains("follow-up recommendations"), round >= 5);
    }
    Ok(())
}

fn assert_fix_checks(prompt: &str) {
    for required in [
        "exact pushed HEAD",
        "./.gatekeeper/run check",
        "--pr-body .drover/pr-body.md",
        "git rev-parse HEAD",
        "core/pr-body",
        "core/duplication",
        "rust/complexity",
        "core/test-health",
    ] {
        assert!(prompt.contains(required), "missing {required} in {prompt}");
    }
}

#[test]
fn a_rebase_after_merge_failure_also_requires_fresh_evidence() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Parse rows", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    host.create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
    host.with_state(|s| s.fail_merge = Some("merge conflict".into()))?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned rebase fix lane"));
    assert_fix_checks(&last_fix_prompt(&lanes)?);
    Ok(())
}

#[test]
fn review_fail_findings_go_to_the_issue_the_event_and_the_fix_prompt() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Parse rows", "AC: rows parse", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    let pr = host.create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));

    finish(
        &lanes,
        "drv-demo-1-review",
        &format!("Reviewed the diff.\n\n{FINDINGS}\n\nVERDICT: FAIL"),
    )?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "harvested review verdict FAIL"), "{reports:?}");
    assert!(acted(&reports, "spawned fix round 1"), "{reports:?}");

    // The issue gets the findings, naming the PR and head they were found at.
    let comments = host.with_state(|s| s.comments.clone())?;
    let comment = comments
        .iter()
        .find(|(n, c)| *n == issue.number && c.contains("review verdict: FAIL"))
        .map(|(_, c)| c.clone())
        .ok_or_else(|| anyhow!("no FAIL comment: {comments:?}"))?;
    assert!(
        comment.contains(&format!("on PR #{} at `{}`", pr.number, pr.head_sha)),
        "{comment}"
    );
    assert!(comment.contains(FINDINGS), "{comment}");

    // The verdict event keeps a summary of them.
    let event = svc
        .recent_events(Some("demo"), 50)?
        .into_iter()
        .find(|e| e.kind == "review-verdict")
        .ok_or_else(|| anyhow!("no review-verdict event"))?;
    assert_eq!(event.data.get("verdict").and_then(|v| v.as_str()), Some("FAIL"));
    assert!(event
        .data
        .get("tail")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.contains("parse_row")));

    // The fix lane is told the exact points to fix.
    let prompt = last_fix_prompt(&lanes)?;
    assert!(prompt.contains("## Findings to fix"), "{prompt}");
    assert!(prompt.contains(FINDINGS), "{prompt}");
    assert_fix_checks(&prompt);
    Ok(())
}

#[test]
fn a_failed_check_hands_its_output_to_the_fix_round() -> Result<()> {
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), Arc::new(DummyWorktree { checks_ok: false }))?;
    let issue = host.create_issue("Parse rows", "AC: rows parse", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    let _ = host.create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks failed"));
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned fix round 1"));

    let prompt = last_fix_prompt(&lanes)?;
    assert!(prompt.contains("## Findings to fix"), "{prompt}");
    assert!(prompt.contains("Check command `cargo test` failed"), "{prompt}");
    Ok(())
}

#[test]
fn findings_from_an_older_head_are_left_out() {
    let mut entry = sample_entry(4, IssueStage::Fix);
    record_findings(&mut entry, Some("aaa"), FINDINGS);
    assert!(
        findings_section(&entry, "AAA").contains(FINDINGS),
        "same head, any case"
    );
    assert_eq!(
        findings_section(&entry, "bbb"),
        "",
        "a later head was already re-checked"
    );

    // Empty output never wipes earlier findings.
    record_findings(&mut entry, Some("bbb"), "  \n");
    assert!(findings_section(&entry, "aaa").contains(FINDINGS));

    // Findings recorded before heads were tracked are still passed on.
    let mut legacy = sample_entry(5, IssueStage::Fix);
    let _ = legacy.workflow.notes.insert("last_failure".into(), FINDINGS.into());
    assert!(findings_section(&legacy, "ccc").contains(FINDINGS));
}
