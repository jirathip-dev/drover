use super::{green_pr, sample_entry};
use crate::flow::FlowAction;
use crate::flow::{
    batch_grant, decide, effective_in_flight_cap, is_repeated_failure, stage_feedback_key, IssueFacts, PreImplStage,
};
use crate::model::{BatchMark, CheckState, FailedInput, HostPr, IssueStage, QueueEntry};
use drover_laws::merge::Refused;
use std::collections::HashSet;

fn facts(entry: QueueEntry, pr: Option<HostPr>, checks: CheckState) -> IssueFacts {
    IssueFacts {
        entry,
        pr,
        checks,
        lane_live: false,
        open_ask: false,
        integration: "staging".into(),
        max_rounds: 3,
        pre_impl: None,
        verify: false,
        behind: false,
        overlap: None,
        review_first: false,
        now: 0,
    }
}

fn wait_reason(action: &FlowAction) -> Option<&str> {
    match action {
        FlowAction::Wait { reason } => Some(reason),
        _ => None,
    }
}

fn is_fix(action: &FlowAction) -> bool {
    matches!(action, FlowAction::SpawnFix { .. })
}

fn is_escalate(action: &FlowAction) -> bool {
    matches!(action, FlowAction::EscalateAsk { .. })
}

#[test]
fn merged_and_closed_issues_wait_as_terminal_even_without_a_pr() {
    for (stage, name) in [(IssueStage::Merged, "merged"), (IssueStage::Closed, "closed")] {
        let action = decide(
            &facts(sample_entry(1, stage), None, CheckState::None),
            true,
            &HashSet::new(),
        );
        assert_eq!(wait_reason(&action), Some(format!("terminal ({name})").as_str()));
    }
}

#[test]
fn a_queued_issue_waits_at_the_in_flight_cap_but_an_in_flight_one_restarts() {
    let queued = decide(
        &facts(sample_entry(2, IssueStage::Queued), None, CheckState::None),
        false,
        &HashSet::new(),
    );
    assert_eq!(wait_reason(&queued), Some("in-flight cap reached"));
    let in_flight = decide(
        &facts(sample_entry(2, IssueStage::Impl), None, CheckState::None),
        false,
        &HashSet::new(),
    );
    assert_eq!(in_flight, FlowAction::SpawnImpl);
}

fn failed_checks_at_round(round: u32) -> FlowAction {
    let mut entry = sample_entry(7, IssueStage::Checking);
    entry.round = round;
    decide(
        &facts(entry, Some(green_pr(&"7".repeat(40))), CheckState::Fail),
        true,
        &HashSet::new(),
    )
}

#[test]
fn failed_checks_get_a_fix_round_until_max_rounds_then_escalate() {
    assert!(is_fix(&failed_checks_at_round(0)));
    assert!(is_fix(&failed_checks_at_round(2)));
    assert!(is_escalate(&failed_checks_at_round(3)));
    assert!(is_escalate(&failed_checks_at_round(5)));
}

fn conflicted_at_round(round: u32) -> FlowAction {
    let mut entry = sample_entry(7, IssueStage::Fix);
    entry.round = round;
    let mut pr = green_pr(&"7".repeat(40));
    pr.mergeable = false;
    decide(&facts(entry, Some(pr), CheckState::Pass), true, &HashSet::new())
}

#[test]
fn a_merge_conflict_gets_a_fix_round_until_max_rounds_then_escalates() {
    assert!(is_fix(&conflicted_at_round(2)));
    assert!(is_escalate(&conflicted_at_round(3)));
}

#[test]
fn stage_feedback_keys_name_their_stage() {
    assert_eq!(stage_feedback_key(PreImplStage::Design), "design-feedback");
    assert_eq!(stage_feedback_key(PreImplStage::Architect), "architect-feedback");
}

fn failing(issue: u64, stage: IssueStage, heads: &[&str]) -> QueueEntry {
    let mut e = sample_entry(issue, stage);
    e.pr_number = Some(issue + 100);
    e.failed_heads = heads.iter().map(|h| (*h).to_string()).collect();
    e
}

#[test]
fn a_repeated_failure_needs_two_distinct_heads_in_a_pr_stage() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    assert!(is_repeated_failure(&failing(1, IssueStage::Fix, &[&a, &b])));
    assert!(!is_repeated_failure(&failing(1, IssueStage::Fix, &[&a])));
    assert!(!is_repeated_failure(&failing(
        1,
        IssueStage::Fix,
        &[&a, &a.to_ascii_uppercase(), ""]
    )));
    assert!(!is_repeated_failure(&failing(1, IssueStage::Impl, &[&a, &b])));
}

#[test]
fn a_paused_repo_keeps_its_configured_cap_despite_repeated_failures() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let entries = [
        failing(1, IssueStage::Fix, &[&a, &b]),
        failing(2, IssueStage::Fix, &[&a, &b]),
    ];
    assert_eq!(effective_in_flight_cap(4, true, false, &entries), (2, true));
    assert_eq!(effective_in_flight_cap(4, true, true, &entries), (4, false));
}

#[test]
fn an_in_flight_issue_without_a_pr_yet_counts_as_occupied() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let mut entries = [
        failing(1, IssueStage::Fix, &[&a, &b]),
        failing(2, IssueStage::Fix, &[&a, &b]),
    ];
    for e in &mut entries {
        e.pr_number = None;
    }
    assert_eq!(effective_in_flight_cap(4, true, false, &entries), (2, true));
}

const HEAD: &str = "7777777777777777777777777777777777777777";

fn review_first(verdict: Option<&str>, change: impl FnOnce(&mut QueueEntry)) -> FlowAction {
    let mut entry = sample_entry(7, IssueStage::Review);
    entry.pr_number = Some(70);
    entry.head_sha = verdict.map(|_| HEAD.into());
    entry.last_verdict = verdict.map(Into::into);
    change(&mut entry);
    let mut facts = facts(entry, Some(green_pr(HEAD)), CheckState::None);
    facts.review_first = true;
    decide(&facts, true, &HashSet::new())
}

#[test]
fn with_batching_on_a_review_comes_before_the_first_check() {
    assert!(matches!(review_first(None, |_| {}), FlowAction::SpawnReview { .. }));
    assert!(matches!(
        review_first(Some("PASS"), |_| {}),
        FlowAction::RunChecks { pr_number: 70, .. }
    ));
    assert!(is_fix(&review_first(Some("FAIL"), |_| {})));
    let mut entry = sample_entry(7, IssueStage::Review);
    entry.pr_number = Some(70);
    let today = decide(
        &facts(entry, Some(green_pr(HEAD)), CheckState::None),
        true,
        &HashSet::new(),
    );
    assert!(matches!(today, FlowAction::RunChecks { .. }));
}

#[test]
fn a_pr_that_failed_its_own_check_is_checked_again_before_a_review_at_that_head_only() {
    let failed_at = |head: &str| {
        let failed = FailedInput {
            pr: 70,
            head: head.into(),
            branch: "drover/issue-7".into(),
            base: "staging".into(),
            body_digest: String::new(),
            retried_unchanged: false,
            refused: Vec::new(),
        };
        review_first(None, |e| {
            e.stage = IssueStage::Fix;
            e.workflow.failed_input = Some(failed);
        })
    };
    assert!(matches!(failed_at(HEAD), FlowAction::RunChecks { pr_number: 70, .. }));
    assert!(matches!(failed_at(&"8".repeat(40)), FlowAction::SpawnReview { .. }));
}

#[test]
fn a_batch_culprit_gets_a_fix_round_at_that_head_only() {
    let blamed = |head: &str, round: u32| {
        let mark = BatchMark {
            head: head.into(),
            failed: Some("b1".into()),
        };
        review_first(Some("PASS"), |e| {
            e.round = round;
            e.workflow.batch_mark = Some(mark);
        })
    };
    let action = blamed(HEAD, 0);
    assert!(
        matches!(&action, FlowAction::SpawnFix { reason, .. } if reason == "checks failed in batch b1"),
        "{action:?}"
    );
    assert!(is_escalate(&blamed(HEAD, 3)));
    assert!(matches!(blamed(&"8".repeat(40), 0), FlowAction::RunChecks { .. }));
}

#[test]
fn a_batch_member_lands_only_with_its_own_verdicts_and_a_green_batch() {
    let batch_head = "b".repeat(40);
    let mut entry = sample_entry(7, IssueStage::Review);
    let refused = |entry: &QueueEntry, reviewed: &str, base: &str, verify: bool, checked: bool| {
        batch_grant(entry, reviewed, &batch_head, base, verify, checked).err()
    };
    assert_eq!(refused(&entry, HEAD, "staging", false, true), Some(Refused::NoVerdict));
    entry.head_sha = Some(HEAD.into());
    entry.last_verdict = Some("PASS".into());
    assert_eq!(refused(&entry, HEAD, "staging", false, true), None);
    assert_eq!(
        refused(&entry, HEAD, "staging", false, false),
        Some(Refused::CiNotGreen)
    );
    assert!(refused(&entry, HEAD, "staging", true, true).is_some());
    assert!(refused(&entry, &"8".repeat(40), "staging", false, true).is_some());
    assert!(refused(&entry, HEAD, "main", false, true).is_some());
    entry.last_verdict = Some("FAIL".into());
    assert!(refused(&entry, HEAD, "staging", false, true).is_some());
}
