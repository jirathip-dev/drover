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
fn refused_merge_waits_for_refresh_without_spending_a_fix_round() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Parse rows", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let pr = host.create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
    host.with_state(|s| s.defer_merge = Some("refresh the reviewed head".into()))?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    assert!(acted(
        &svc.drive_now(Some("demo"), "test")?,
        "refresh the reviewed head"
    ));
    svc.drive_now(Some("demo"), "test")?;
    let queue = svc.queue_list(Some("demo"), false)?;
    assert_eq!(queue.first().map(|e| e.round), Some(0));
    assert_eq!(
        queue.first().and_then(|e| e.waiting.as_deref()),
        Some("refresh the reviewed head")
    );
    assert!(host.with_state(|s| s.merged_prs.is_empty())?);
    assert!(lanes.with_state(|s| s.spawned.iter().all(|l| l.role != "fix"))?);
    let events = svc.recent_events(Some("demo"), 50)?;
    assert_eq!(events.iter().filter(|e| e.kind == "merge-refused").count(), 1);

    host.with_state(|s| {
        s.defer_merge = None;
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.head_sha = "ab".repeat(20);
        }
    })?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    assert!(host.with_state(|s| s.merged_prs.is_empty())?);
    Ok(())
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
    let updated = svc.queue_list(Some("demo"), false)?;
    assert_eq!(updated.first().map(|e| e.round), Some(1));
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

struct FlakyWt {
    fail_first: usize,
    calls: std::sync::atomic::AtomicUsize,
}

impl crate::drive::WorktreeManager for FlakyWt {
    fn prepare(&self, _: &str, _: &RepoConfig, issue: u64, _: &str) -> Result<std::path::PathBuf> {
        Ok(std::path::PathBuf::from(format!("/tmp/flaky-{issue}")))
    }
    fn run_checks(
        &self,
        _: &std::path::Path,
        _: &str,
        _: &std::collections::BTreeMap<String, String>,
    ) -> Result<(bool, String)> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < self.fail_first {
            Ok((false, format!("flaky fail #{n}")))
        } else {
            Ok((true, "green on retry".into()))
        }
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<std::path::PathBuf> {
        Ok(std::path::PathBuf::from("/tmp/flaky-job"))
    }
}

#[test]
fn flaky_checks_retry_succeeds_on_retry_and_stops_when_budget_exhausted() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let wt_pass = Arc::new(FlakyWt {
        fail_first: 1,
        calls: AtomicUsize::new(0),
    });
    let cfg_retry = RepoConfig {
        ci_flaky_retries: 1,
        ..RepoConfig::default()
    };
    let (svc, host, _) = demo_service_with(cfg_retry, wt_pass.clone())?;
    let issue = host.create_issue("Flaky pass", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    host.create_pr("Flaky pass", "Fixes #1", "drover/issue-1", "staging")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(reports.first().map(|r| r.repo.as_str()), Some("demo"));
    assert!(acted(&reports, "checks passed"), "{reports:?}");
    assert_eq!(wt_pass.calls.load(Ordering::SeqCst), 2);
    let e_pass = svc
        .with_store(|s| s.queue_get("demo", issue.number))?
        .ok_or_else(|| anyhow!("missing"))?;
    assert!(e_pass.waiting.is_none(), "waiting={:?}", e_pass.waiting);

    let wt_fail = Arc::new(FlakyWt {
        fail_first: 5,
        calls: AtomicUsize::new(0),
    });
    let cfg_no_retry = RepoConfig {
        ci_flaky_retries: 0,
        ..RepoConfig::default()
    };
    let (svc2, host2, _) = demo_service_with(cfg_no_retry, wt_fail.clone())?;
    let issue2 = host2.create_issue("No retry", "AC", &[])?;
    svc2.queue_add("demo", issue2.number, "test")?;
    host2.create_pr("No retry", "Fixes #1", "drover/issue-1", "staging")?;
    assert!(acted(&svc2.drive_now(Some("demo"), "test")?, "checks failed"));
    assert_eq!(wt_fail.calls.load(Ordering::SeqCst), 1);
    let e_fail = svc2
        .with_store(|s| s.queue_get("demo", issue2.number))?
        .ok_or_else(|| anyhow!("missing"))?;
    assert_eq!(e_fail.waiting.as_deref(), Some("checks failed"));
    Ok(())
}

fn ready_for_merge(
    svc: &crate::service::DroverService,
    host: &crate::host::fake::FakeHost,
    title: &str,
) -> Result<(u64, crate::model::HostPr)> {
    let issue = host.create_issue(title, "AC", &[])?;
    let pr = host.create_pr(
        title,
        &format!("Fixes #{}", issue.number),
        &format!("drover/issue-{}", issue.number),
        "staging",
    )?;
    let mut e = svc.queue_add("demo", issue.number, "test")?;
    e.stage = IssueStage::Checking;
    e.pr_number = Some(pr.number);
    e.head_sha = Some(pr.head_sha.clone());
    e.last_verdict = Some("PASS".into());
    svc.with_store(|s| s.queue_upsert(&e))?;
    host.post_commit_status(&pr.head_sha, "success", "drover/checks", "ok")?;
    Ok((issue.number, pr))
}

#[test]
fn committed_merge_with_lost_response_reconciles_exactly_once() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let (n, pr) = ready_for_merge(&svc, &host, "Lost response")?;
    add_better_row(&svc, n, &pr.head_sha)?;
    host.with_state(|s| s.lose_merge_response = true)?;
    let first = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&first, "lost merge response"));
    assert_eq!(host.with_state(|s| s.merged_prs.len())?, 1);
    assert!(!svc.recent_events(Some("demo"), 40)?.iter().any(|e| e.kind == "merged"));
    let second = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&second, "ratchet moved idle-pass-mem"));
    svc.drive_now(Some("demo"), "test")?;
    let events = svc.recent_events(Some("demo"), 40)?;
    assert_eq!(events.iter().filter(|e| e.kind == "ratchet-seeded").count(), 1);
    let merged = events.iter().filter(|e| e.kind == "merged").collect::<Vec<_>>();
    assert_eq!(merged.len(), 1);
    assert!(merged
        .first()
        .is_some_and(|e| e.data["reconciled"] == true && e.data["head_sha"] == pr.head_sha));
    assert_eq!(host.with_state(|s| s.merged_prs.len())?, 1);
    assert!(lanes.with_state(|s| s.spawned.is_empty())?);
    Ok(())
}

#[test]
fn unrelated_merged_pr_never_inherits_pending_merge_evidence() -> Result<()> {
    for mismatch in ["head", "branch", "base", "repo", "number"] {
        let (svc, host, _) = demo_service(RepoConfig::default())?;
        let (n, pr) = ready_for_merge(&svc, &host, "Changed head")?;
        add_better_row(&svc, n, &pr.head_sha)?;
        host.with_state(|s| s.lose_merge_response = true)?;
        svc.drive_now(Some("demo"), "test")?;
        host.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr.number) {
                match mismatch {
                    "head" => p.head_sha = "ab".repeat(20),
                    "branch" => p.head_branch = "other".to_owned(),
                    "base" => p.base_branch = "elsewhere".to_owned(),
                    // The host answers the tracked lookup with a different PR number.
                    "number" => p.number += 100,
                    _ => p.same_repo = false,
                }
            }
        })?;
        svc.drive_now(Some("demo"), "test")?;
        svc.drive_now(Some("demo"), "test")?;
        let events = svc.recent_events(Some("demo"), 40)?;
        assert!(
            !events
                .iter()
                .any(|e| e.kind == "ratchet-seeded" || e.data["reconciled"] == true),
            "{mismatch}"
        );
        assert_eq!(host.with_state(|s| s.merged_prs.len())?, 1);
        if matches!(mismatch, "repo" | "number") {
            // A foreign PR never finalizes the issue: no merged event, the issue and queue entry stay open.
            assert!(!events.iter().any(|e| e.kind == "merged"));
            let open = host.with_state(|s| s.issues.get(&n).is_some_and(|i| i.state == "open"))?;
            assert!(open, "foreign merge closed the issue");
            let entry = svc
                .with_store(|s| s.queue_get("demo", n))?
                .ok_or_else(|| anyhow!("missing entry"))?;
            assert_ne!(entry.stage, IssueStage::Merged);
            assert_eq!(entry.pr_number, Some(pr.number), "{mismatch}");
            let wait = if mismatch == "repo" {
                "not this repo's tracked PR"
            } else {
                "lookup failed"
            };
            assert!(entry.waiting.is_some_and(|w| w.contains(wait)), "{mismatch}");
        }
    }
    Ok(())
}

#[test]
fn a_manual_merge_after_a_definite_refusal_gets_no_drover_credit() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let (n, pr) = ready_for_merge(&svc, &host, "Refused merge")?;
    add_better_row(&svc, n, &pr.head_sha)?;
    host.with_state(|s| s.refuse_merge = Some("Anvil merge refused (HTTP 405)".into()))?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "HTTP 405"));
    let entry = svc
        .with_store(|s| s.queue_get("demo", n))?
        .ok_or_else(|| anyhow!("missing entry"))?;
    assert_eq!(entry.workflow.pending_merge, None);
    svc.drive_now(Some("demo"), "test")?;
    let refused = svc.recent_events(Some("demo"), 40)?;
    assert_eq!(refused.iter().filter(|e| e.kind == "merge-refused").count(), 1);

    // The owner merges the same commit by hand: Drover records it as an external merge only.
    host.with_state(|s| {
        s.refuse_merge = None;
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.state = "merged".into();
        }
    })?;
    let report = svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&report, "marked merged") && !acted(&report, "merged PR #"),
        "{report:?}"
    );
    let events = svc.recent_events(Some("demo"), 40)?;
    assert!(!events.iter().any(|e| e.kind == "ratchet-seeded"));
    let merged = events.iter().filter(|e| e.kind == "merged").collect::<Vec<_>>();
    assert_eq!(merged.len(), 1);
    assert!(merged.first().is_some_and(|e| e.data.get("integration").is_none()));
    assert!(host.with_state(|s| s.merged_prs.is_empty())?);
    assert!(lanes.with_state(|s| s.spawned.is_empty())?);
    Ok(())
}

fn add_better_row(svc: &crate::service::DroverService, issue: u64, sha: &str) -> Result<()> {
    use crate::ratchet::recipe::Better;
    use crate::ratchet::store::{record_row, RowAt};
    use crate::ratchet::verdict::Row;
    let row = RowAt {
        row: Row {
            job: "perf".into(),
            metric: "idle-pass-mem".into(),
            unit: "MB".into(),
            better: Better::Lower,
            base: 100.0,
            head: 80.0,
            band_pct: 3.0,
            runs: 3,
        },
        head_sha: sha.to_string(),
        base_sha: "0".repeat(40),
        host: "mac".into(),
    };
    svc.with_store(|s| record_row(s, "demo", issue, &row, "test"))?;
    Ok(())
}

#[test]
fn merge_reports_ratchet_moved_and_law_refusal_dedup() -> Result<()> {
    use crate::ratchet::store::record_law_change;
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let _ = ready_for_merge(&svc, &host, "Plain merge")?;
    let r1 = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&r1, "merged PR #") && !acted(&r1, "ratchet moved"), "{r1:?}");

    let (n2, pr2) = ready_for_merge(&svc, &host, "Ratchet merge")?;
    add_better_row(&svc, n2, &pr2.head_sha)?;
    let r2 = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&r2, "ratchet moved idle-pass-mem"), "{r2:?}");

    let (n3, pr3) = ready_for_merge(&svc, &host, "Law refused")?;
    svc.with_store(|s| record_law_change(s, "demo", n3, &pr3.head_sha, "abcdef123456", None, "test"))?;
    let r3 = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&r3, "REFUSED OWNER_APPROVE"), "{r3:?}");
    let r4 = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&r4, "REFUSED OWNER_APPROVE"), "{r4:?}");
    Ok(())
}

#[test]
fn spawn_impl_prompt_adapts_to_provider_kind() -> Result<()> {
    use crate::config::{Config, ProviderKind};
    use crate::db::Store;
    use crate::host::fake::FakeHost;
    use crate::service::DroverService;
    use std::collections::BTreeMap;

    for (provider, expected, forbidden) in [
        (ProviderKind::Anvil, "anvil prs create", "open a pull request targeting"),
        (
            ProviderKind::Github,
            "open a pull request targeting",
            "anvil prs create",
        ),
    ] {
        let host = FakeHost::new();
        let lanes = Arc::new(FakeLaneRunner::new());
        let mut repos = BTreeMap::new();
        repos.insert(
            "demo".into(),
            RepoConfig {
                provider,
                slug: "example/demo".into(),
                ..RepoConfig::default()
            },
        );
        let h = host.clone();
        let svc = DroverService::with_components(
            Config {
                repo: repos,
                ..Config::default()
            },
            Store::open_memory()?,
            lanes.clone(),
            Arc::new(DummyWorktree { checks_ok: true }),
            Arc::new(move |_| Ok(Box::new(h.clone()))),
        );
        let issue = host.create_issue("Provider prompt", "AC", &[])?;
        svc.queue_add("demo", issue.number, "test")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
        let prompt = lanes.with_state(|s| s.spawned.last().map_or_default(|l| l.prompt.clone()))?;
        assert!(prompt.contains(expected) && !prompt.contains(forbidden), "{prompt}");
    }
    Ok(())
}

#[test]
fn rethink_pending_follow_through_blocks_child_and_merged_pr_frees_in_flight_slot() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig {
        max_in_flight: 1,
        ..RepoConfig::default()
    })?;
    let parent = host.create_issue("Parent rethink", "AC", &[])?;
    let child = host.create_issue("Child task", "AC", &[])?;
    let mut e1 = svc.queue_add("demo", parent.number, "test")?;
    e1.stage = IssueStage::Merged;
    e1.waiting = Some(crate::rethink::FOLLOW_THROUGH_PENDING.into());
    svc.with_store(|s| s.queue_upsert(&e1))?;
    let mut e2 = svc.queue_add("demo", child.number, "test")?;
    e2.blocked_by = vec![parent.number];
    svc.with_store(|s| s.queue_upsert(&e2))?;

    let r1 = svc.drive_now(Some("demo"), "test")?;
    assert!(
        !acted(&r1, "spawned impl lane"),
        "pending follow-through must block child: {r1:?}"
    );

    e1.waiting = None;
    e1.pr_number = Some(10);
    svc.with_store(|s| s.queue_upsert(&e1))?;
    let r2 = svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&r2, "spawned impl lane"),
        "merged parent with PR must free slot and unblock child: {r2:?}"
    );
    Ok(())
}

#[test]
fn closed_pr_clears_link_and_shed_outage_preserves_live_lane() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_in_flight: 4,
        ..RepoConfig::default()
    })?;
    let i1 = host.create_issue("Closed PR", "AC", &[])?;
    let pr = host.create_pr("Closed PR", "Fixes #1", "drover/issue-1", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.state = "closed".into();
            p.issue = Some(i1.number);
        }
    })?;
    let mut e1 = svc.queue_add("demo", i1.number, "test")?;
    e1.pr_number = Some(pr.number);
    svc.with_store(|s| s.queue_upsert(&e1))?;
    let r1 = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&r1, "spawned impl lane"), "{r1:?}");
    let reloaded = svc
        .with_store(|s| s.queue_get("demo", i1.number))?
        .ok_or_else(|| anyhow!("missing"))?;
    assert!(reloaded.pr_number.is_none());

    let i2 = host.create_issue("Shed down", "AC", &[])?;
    let mut e2 = svc.queue_add("demo", i2.number, "test")?;
    e2.stage = IssueStage::Impl;
    e2.lane = Some("drv-demo-2-impl".into());
    svc.with_store(|s| s.queue_upsert(&e2))?;
    lanes.with_state(|s| s.fail_list = true)?;
    let before = lanes.with_state(|s| s.spawned.len())?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, before);
    let reloaded2 = svc
        .with_store(|s| s.queue_get("demo", i2.number))?
        .ok_or_else(|| anyhow!("missing"))?;
    assert_eq!(reloaded2.waiting.as_deref(), Some("lane working (impl)"));
    Ok(())
}

#[test]
fn drive_skips_pr_checks_on_hold_wait_or_closed_pr_and_invalidates_verdict_on_head_move() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let i1 = host.create_issue("Parked", "AC", &[])?;
    let pr1 = host.create_pr("Parked", "Fixes #1", "drover/issue-1", "staging")?;
    let mut e1 = svc.queue_add("demo", i1.number, "test")?;
    e1.stage = IssueStage::Parked;
    e1.pr_number = Some(pr1.number);
    svc.with_store(|s| s.queue_upsert(&e1))?;

    let i2 = host.create_issue("Asked", "AC", &[])?;
    let pr2 = host.create_pr("Asked", "Fixes #2", "drover/issue-2", "staging")?;
    let mut e2 = svc.queue_add("demo", i2.number, "test")?;
    e2.pr_number = Some(pr2.number);
    svc.with_store(|s| {
        s.queue_upsert(&e2)?;
        s.create_ask("demo", Some(i2.number), "confirm", "confirm?", &["yes".into()], "test")
    })?;

    let i3 = host.create_issue("MergedPR", "AC", &[])?;
    let pr3 = host.create_pr("MergedPR", "Fixes #3", "drover/issue-3", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr3.number) {
            p.state = "merged".into();
        }
    })?;
    let mut e3 = svc.queue_add("demo", i3.number, "test")?;
    e3.pr_number = Some(pr3.number);
    svc.with_store(|s| s.queue_upsert(&e3))?;

    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(host.with_state(|s| s.pr_checks_calls)?, 0);

    let i4 = host.create_issue("HeadMoved", "AC", &[])?;
    let pr4 = host.create_pr("HeadMoved", "Fixes #4", "drover/issue-4", "staging")?;
    let mut e4 = svc.queue_add("demo", i4.number, "test")?;
    e4.stage = IssueStage::Checking;
    e4.pr_number = Some(pr4.number);
    e4.head_sha = Some("oldsha".into());
    e4.last_verdict = Some("PASS".into());
    svc.with_store(|s| s.queue_upsert(&e4))?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(host.with_state(|s| s.pr_checks_calls)?, 1);
    let after = svc
        .with_store(|s| s.queue_get("demo", i4.number))?
        .ok_or_else(|| anyhow!("missing"))?;
    assert!(after.last_verdict.is_none());
    Ok(())
}

#[test]
fn pre_impl_lookup_skips_parked_disabled_spike_pr_and_live_lane() -> Result<()> {
    use crate::model::{LaneInfo, SpikeState};

    let design_cfg = RepoConfig {
        roles: vec!["design".into(), "impl".into(), "review".into()],
        max_in_flight: 0,
        ..RepoConfig::default()
    };
    let (svc, host, lanes) = demo_service(design_cfg)?;
    let (i_park, i_spike, i_pr, i_live) = (
        host.create_issue("P", "", &[])?.number,
        host.create_issue("S", "", &[])?.number,
        host.create_issue("R", "", &[])?.number,
        host.create_issue("L", "", &[])?.number,
    );
    let pr = host.create_pr(
        "R",
        &format!("Fixes #{i_pr}"),
        &format!("drover/issue-{i_pr}"),
        "staging",
    )?;
    host.post_commit_status(&pr.head_sha, "pending", "drover/checks", "running")?;
    lanes.with_state(|s| {
        s.lanes.insert(
            "drv-demo-live".into(),
            LaneInfo {
                name: "drv-demo-live".into(),
                repo: Some("demo".into()),
                role: Some("impl".into()),
                state: "running".into(),
                cwd: "/tmp/demo".into(),
                ..LaneInfo::default()
            },
        );
    })?;
    let add_case = |n: u64, f: &dyn Fn(&mut crate::model::QueueEntry)| -> Result<()> {
        let mut e = svc.queue_add("demo", n, "test")?;
        f(&mut e);
        svc.with_store(|s| s.queue_upsert(&e))?;
        host.with_state(|s| s.fail_get_issue.insert(n))?;
        Ok(())
    };
    add_case(i_park, &|e| e.stage = IssueStage::Parked)?;
    add_case(i_spike, &|e| e.workflow.spike = Some(SpikeState::default()))?;
    add_case(i_pr, &|e| e.pr_number = Some(pr.number))?;
    add_case(i_live, &|e| {
        e.stage = IssueStage::Impl;
        e.lane = Some("drv-demo-live".into());
    })?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&reports, "issue lookup failed"), "{reports:?}");

    let i_active = host.create_issue("Active", "", &[])?.number;
    svc.queue_add("demo", i_active, "test")?;
    host.with_state(|s| s.fail_get_issue.insert(i_active))?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "issue lookup failed"));
    Ok(())
}

#[test]
fn pre_impl_lookup_skips_when_disabled() -> Result<()> {
    let (svc_off, host_off, _) = demo_service(RepoConfig {
        max_in_flight: 0,
        ..RepoConfig::default()
    })?;
    let i_off = host_off.create_issue("Off", "", &[])?.number;
    svc_off.queue_add("demo", i_off, "test")?;
    host_off.with_state(|s| s.fail_get_issue.insert(i_off))?;
    assert!(!acted(&svc_off.drive_now(Some("demo"), "test")?, "issue lookup failed"));
    Ok(())
}
