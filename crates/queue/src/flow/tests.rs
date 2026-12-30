use crate::config::RepoConfig;
use crate::flow::FlowAction;
use crate::flow::{
    batch_grant, decide, in_flight_limit, is_dependency_of_occupied, is_repeated_failure, next_pre_impl_stage,
    stage_feedback_key, IssueFacts, PreImplStage,
};
use crate::model::{
    BatchMark, CheckState, FailedInput, HostPr, IssueStage, QueueEntry, SpikeDecision, SpikeState, StageVerdict,
};
use crate::test_support::{green_pr, sample_entry};
use drover_checks::test_support::strings;
use drover_laws::merge::Refused;
use std::collections::{BTreeMap, HashSet};

mod overlap;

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

fn limit_of_four(auto_recovery: bool, paused: bool) -> RepoConfig {
    RepoConfig {
        max_in_flight: 4,
        auto_recovery,
        paused,
        ..RepoConfig::default()
    }
}

fn cap(auto_recovery: bool, paused: bool, entries: &[QueueEntry]) -> (usize, bool) {
    let limit = in_flight_limit(&limit_of_four(auto_recovery, paused), entries, |_| false);
    (limit.effective_cap, limit.recovery_active)
}

fn claimed(mut e: QueueEntry, until: i64) -> QueueEntry {
    (e.claimed_by, e.claimed_until) = (Some("alice".into()), Some(until));
    e
}

#[test]
fn issue_541_a_claimed_issue_takes_a_place_only_while_a_lane_or_a_check_of_it_runs() {
    let counted = |e: &QueueEntry, active: bool| {
        in_flight_limit(&limit_of_four(true, false), std::slice::from_ref(e), |_| active).in_flight
    };
    let open = failing(1, IssueStage::Checking, &[]);
    assert_eq!(counted(&open, false), 1);
    for until in [i64::MAX, 0] {
        let mut held = claimed(open.clone(), until);
        assert_eq!((counted(&held, false), counted(&held, true)), (0, 1), "until {until}");
        held.blocked_by = vec![9];
        for active in [false, true] {
            let overrides = is_dependency_of_occupied(9, std::slice::from_ref(&held), |_| active);
            assert_eq!(overrides, active, "until {until}");
        }
        held.stage = IssueStage::Merged;
        assert_eq!(counted(&held, true), 0, "until {until}");
    }
    let queued = claimed(sample_entry(2, IssueStage::Queued), i64::MAX);
    assert_eq!(counted(&queued, true), 0);
}

#[test]
fn issue_541_a_claimed_issue_is_no_repeated_failure_for_the_brake() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let bad = |issue| failing(issue, IssueStage::Fix, &[&a, &b]);
    let mut entries = vec![bad(1), claimed(bad(2), i64::MAX), claimed(bad(3), 0)];
    let limit = in_flight_limit(&limit_of_four(true, false), &entries, |_| true);
    assert_eq!((limit.in_flight, limit.effective_cap), (3, 4));
    assert_eq!((limit.recovery_active, limit.recovery_issues), (false, vec![]));

    entries.push(bad(4));
    let limit = in_flight_limit(&limit_of_four(true, false), &entries, |e| e.issue == 2);
    assert_eq!((limit.in_flight, limit.effective_cap), (3, 3));
    assert_eq!((limit.recovery_active, limit.recovery_issues), (true, vec![1, 4]));
}

#[test]
fn a_paused_repo_keeps_its_cap_and_an_in_flight_issue_without_a_pr_yet_counts_as_occupied() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let mut entries = [1, 2].map(|issue| failing(issue, IssueStage::Fix, &[&a, &b]));
    assert_eq!(cap(true, false, &entries), (2, true));
    assert_eq!(cap(true, true, &entries), (4, false));
    for e in &mut entries {
        e.pr_number = None;
    }
    assert_eq!(cap(true, false, &entries), (2, true));
}

#[test]
fn issue_148_merged_and_closed_issues_with_a_pr_do_not_count_as_occupied() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let mut entries = vec![
        failing(1, IssueStage::Fix, &[&a, &b]),
        failing(2, IssueStage::Fix, &[&a, &b]),
    ];
    for (issue, stage) in [
        (3, IssueStage::Merged),
        (4, IssueStage::Closed),
        (5, IssueStage::Merged),
    ] {
        let mut ended = failing(issue, stage, &[]);
        ended.blocked_by = vec![9];
        entries.push(ended);
    }
    assert_eq!(cap(true, false, &entries), (2, true));
    assert!(!is_dependency_of_occupied(9, &entries, |_| false));

    let mut waiting = failing(6, IssueStage::Queued, &[]);
    waiting.blocked_by = vec![9];
    entries.push(waiting);
    assert_eq!(cap(true, false, &entries), (3, true));
    assert!(is_dependency_of_occupied(9, &entries, |_| false));
}

#[test]
fn issue_148_a_fix_lane_that_drover_stopped_goes_on_in_its_last_round() {
    let stopped = |checks: CheckState, change: fn(&mut IssueFacts)| {
        let mut entry = sample_entry(7, IssueStage::Fix);
        entry.pr_number = Some(70);
        entry.start_round(3, HEAD, "review failed");
        entry.interrupt_fix();
        let mut facts = facts(entry, Some(green_pr(HEAD)), checks);
        change(&mut facts);
        decide(&facts, true, &HashSet::new())
    };
    let goes_on = |action: &FlowAction, why: &str| {
        matches!(action, FlowAction::SpawnFix { pr_number: 70, head_sha, next_round: 3, reason }
            if head_sha == HEAD && reason == why)
    };
    for checks in [CheckState::Pass, CheckState::Fail, CheckState::None] {
        let action = stopped(checks, |_| {});
        assert!(goes_on(&action, "review failed"), "{action:?}");
    }
    let conflict = stopped(CheckState::Pass, |f| {
        f.pr.iter_mut().for_each(|pr| pr.mergeable = false);
    });
    assert!(goes_on(&conflict, "merge conflict with staging"), "{conflict:?}");
    let pushed = stopped(CheckState::Fail, |f| {
        f.pr.iter_mut().for_each(|pr| pr.head_sha = "8".repeat(40));
    });
    assert!(is_escalate(&pushed), "{pushed:?}");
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

fn failed_input(head: &str, retried_unchanged: bool) -> FailedInput {
    FailedInput {
        pr: 70,
        head: head.into(),
        branch: "drover/issue-7".into(),
        base: "staging".into(),
        body_digest: String::new(),
        command_digest: None,
        retried_unchanged,
        recheck_due: false,
        refused: Vec::new(),
    }
}

#[test]
fn a_pr_that_failed_its_own_check_is_checked_again_before_a_review_at_that_head_only() {
    let failed_at = |head: &str| {
        review_first(None, |e| {
            e.stage = IssueStage::Fix;
            e.workflow.failed_input = Some(failed_input(head, false));
        })
    };
    assert!(matches!(failed_at(HEAD), FlowAction::RunChecks { pr_number: 70, .. }));
    assert!(matches!(failed_at(&"8".repeat(40)), FlowAction::SpawnReview { .. }));
}

#[test]
fn a_batch_culprit_gets_a_fix_round_at_that_head_only() {
    let blamed = |head: &str, round: u32| {
        let mark = BatchMark::culprit(head, "b1");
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

#[test]
fn recovery_cap_triggers_on_two_repeated_failures_and_allows_dep_override() {
    let mut a = sample_entry(1, IssueStage::Fix);
    a.pr_number = Some(10);
    a.failed_heads = vec!["a".repeat(40), "b".repeat(40)];
    a.blocked_by = vec![3];

    let mut b = sample_entry(2, IssueStage::Fix);
    b.pr_number = Some(11);
    b.failed_heads = vec!["c".repeat(40), "d".repeat(40)];

    let c = sample_entry(3, IssueStage::Queued);
    let entries = vec![a, b, c];

    let (lowered, active) = cap(true, false, &entries);
    assert!(active);
    assert_eq!(lowered, 2);
    assert!(is_dependency_of_occupied(3, &entries, |_| false));
    assert!(!is_dependency_of_occupied(99, &entries, |_| false));

    let (cap_off, active_off) = cap(false, false, &entries);
    assert!(!active_off);
    assert_eq!(cap_off, 4);
}

#[test]
fn pre_impl_stage_needs_role_and_matching_label() {
    let roles = strings(&["impl", "rev", "design", "architect"]);
    let none = BTreeMap::new();
    let labels = strings(&["Design", "architect"]);

    assert_eq!(
        next_pre_impl_stage(&strings(&["impl", "rev"]), &none, &labels, &[]),
        None
    );
    assert_eq!(next_pre_impl_stage(&roles, &none, &strings(&["bug"]), &[]), None);

    assert_eq!(
        next_pre_impl_stage(&roles, &none, &labels, &[]),
        Some(PreImplStage::Design)
    );
    assert_eq!(
        next_pre_impl_stage(&roles, &none, &labels, &strings(&["design"])),
        Some(PreImplStage::Architect)
    );
    assert_eq!(
        next_pre_impl_stage(&roles, &none, &labels, &strings(&["design", "architect"])),
        None
    );

    let mut custom = BTreeMap::new();
    custom.insert("design".to_string(), strings(&["needs-design"]));
    custom.insert("architect".to_string(), strings(&["*"]));
    assert_eq!(
        next_pre_impl_stage(&roles, &custom, &labels, &[]),
        Some(PreImplStage::Architect)
    );
    assert_eq!(
        next_pre_impl_stage(&roles, &custom, &strings(&["needs-design"]), &[]),
        Some(PreImplStage::Design)
    );
}

#[test]
fn pre_impl_stages_run_in_roles_order() {
    let none = BTreeMap::new();
    let labels = strings(&["design", "architect"]);
    let roles = strings(&["Architect", "design", "impl", "rev"]);
    assert_eq!(
        next_pre_impl_stage(&roles, &none, &labels, &[]),
        Some(PreImplStage::Architect)
    );
    assert_eq!(
        next_pre_impl_stage(&roles, &none, &labels, &strings(&["architect"])),
        Some(PreImplStage::Design)
    );
    assert_eq!(
        next_pre_impl_stage(&roles, &none, &labels, &strings(&["design", "architect"])),
        None
    );
    assert_eq!(
        next_pre_impl_stage(&roles, &none, &strings(&["design"]), &[]),
        Some(PreImplStage::Design)
    );
    assert_eq!(PreImplStage::from_role(" DESIGN "), Some(PreImplStage::Design));
    assert_eq!(PreImplStage::from_role("impl"), None);
}

#[test]
fn a_blocker_of_an_issue_in_flight_counts_with_or_without_a_pr() {
    let mut waiting = sample_entry(1, IssueStage::Impl);
    waiting.blocked_by = vec![3];
    assert!(is_dependency_of_occupied(3, std::slice::from_ref(&waiting), |_| false));
    waiting.stage = IssueStage::Queued;
    assert!(!is_dependency_of_occupied(3, std::slice::from_ref(&waiting), |_| false));
    waiting.pr_number = Some(10);
    assert!(is_dependency_of_occupied(3, &[waiting], |_| false));
}

#[test]
fn a_check_that_fails_again_on_unchanged_input_asks_the_owner() {
    let failed_again = |stage: IssueStage, head: &str, retried_unchanged: bool| {
        let mut entry = sample_entry(7, stage);
        entry.workflow.failed_input = Some(failed_input(head, retried_unchanged));
        decide(
            &facts(entry, Some(green_pr(HEAD)), CheckState::Fail),
            true,
            &HashSet::new(),
        )
    };
    assert!(is_escalate(&failed_again(IssueStage::Checking, HEAD, true)));
    assert!(is_fix(&failed_again(IssueStage::Checking, HEAD, false)));
    assert!(is_fix(&failed_again(IssueStage::Checking, &"8".repeat(40), true)));
    assert!(is_fix(&failed_again(IssueStage::Fix, HEAD, true)));
}

#[test]
fn a_failed_verdict_names_the_stage_that_failed() {
    let failed = |review: &str| {
        let mut entry = sample_entry(7, IssueStage::Verify);
        entry.head_sha = Some(HEAD.into());
        entry.last_verdict = Some(review.into());
        entry.workflow.verify = Some(StageVerdict {
            sha: HEAD.into(),
            pass: false,
        });
        let mut facts = facts(entry, Some(green_pr(HEAD)), CheckState::Pass);
        facts.verify = true;
        match decide(&facts, true, &HashSet::new()) {
            FlowAction::SpawnFix { reason, .. } => reason,
            other => format!("{other:?}"),
        }
    };
    assert_eq!(failed("PASS"), "verify failed");
    assert_eq!(failed("FAIL"), "review failed");
}

#[test]
fn a_new_spike_waits_at_the_in_flight_cap_but_a_running_one_goes_on() {
    let spike = |stage: IssueStage, can_start_new: bool| {
        let mut entry = sample_entry(7, stage);
        entry.workflow.spike = Some(SpikeState::default());
        decide(&facts(entry, None, CheckState::None), can_start_new, &HashSet::new())
    };
    let capped = spike(IssueStage::Queued, false);
    assert_eq!(wait_reason(&capped), Some("in-flight cap reached"));
    assert_eq!(spike(IssueStage::Queued, true), FlowAction::SpawnSpike);
    assert_eq!(spike(IssueStage::Spike, false), FlowAction::SpawnSpike);
    assert_eq!(spike(IssueStage::Spike, true), FlowAction::SpawnSpike);
}

#[test]
fn decide_waits_during_impl_retry_backoff_and_spawns_once_elapsed() {
    let mut e = sample_entry(1, IssueStage::Impl);
    e.workflow.impl_retry_after = Some(1000);
    let make = |now: i64| IssueFacts {
        now,
        ..facts(e.clone(), None, CheckState::None)
    };
    assert_eq!(
        decide(&make(970), true, &HashSet::new()),
        FlowAction::Wait {
            reason: "impl retry backoff (30s remaining)".into()
        }
    );
    assert_eq!(decide(&make(1000), true, &HashSet::new()), FlowAction::SpawnImpl);
}

#[test]
fn flow_never_merges_a_spike_or_a_spike_branch() {
    let sha = "7".repeat(40);
    let reviewed = |mut e: QueueEntry| {
        e.pr_number = Some(70);
        e.head_sha = Some(sha.clone());
        e.last_verdict = Some("PASS".into());
        e
    };
    let facts_on = |e: QueueEntry, branch: &str| {
        let pr = HostPr {
            head_branch: branch.into(),
            ..green_pr(&sha)
        };
        facts(e, Some(pr), CheckState::Pass)
    };
    let states = [
        SpikeState::default(),
        SpikeState {
            started_at: Some(1),
            ..SpikeState::default()
        },
        SpikeState {
            started_at: Some(1),
            findings: Some("## Spike findings".into()),
            ..SpikeState::default()
        },
        SpikeState {
            findings: Some("x".into()),
            decision: Some(SpikeDecision::Promote),
            ..SpikeState::default()
        },
    ];
    for spike in states {
        let mut e = reviewed(sample_entry(7, IssueStage::Review));
        e.workflow.spike = Some(spike.clone());
        let action = decide(&facts_on(e, "drover/issue-7"), true, &HashSet::new());
        assert!(
            !matches!(
                action,
                FlowAction::Merge { .. } | FlowAction::SpawnReview { .. } | FlowAction::RunChecks { .. }
            ),
            "{spike:?} -> {action:?}"
        );
    }
    let e = reviewed(sample_entry(7, IssueStage::Review));
    let action = decide(&facts_on(e, "wip/spike-7-x"), true, &HashSet::new());
    assert!(
        matches!(&action, FlowAction::Wait { reason } if reason.contains("never merged")),
        "{action:?}"
    );
    assert!(!crate::dispatch::action_needs_slot(&FlowAction::SpawnSpike));
}

#[test]
fn issue_288_the_ask_counts_the_rounds_the_owner_granted() {
    let mut entry = sample_entry(7, IssueStage::Checking);
    entry.round = 20;
    for _ in 0..9 {
        entry.grant_round();
        entry.start_round(20, HEAD, "checks failed");
    }
    for mergeable in [true, false] {
        let mut pr = green_pr(HEAD);
        pr.mergeable = mergeable;
        let mut facts = facts(entry.clone(), Some(pr), CheckState::Fail);
        facts.max_rounds = 20;
        let asked = format!("{:?}", decide(&facts, true, &HashSet::new()));
        let words = ["EscalateAsk", "after 29 rounds"];
        assert!(words.iter().all(|w| asked.contains(w)), "{asked}");
    }
}
