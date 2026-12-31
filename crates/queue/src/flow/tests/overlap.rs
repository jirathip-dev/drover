use crate::flow::{decide, find_overlap, FlowAction, IssueFacts, Overlap};
use crate::model::{CheckState, IssueStage, QueueEntry, StageVerdict, UpdateConflict};
use crate::test_support::{green_pr, sample_entry};
use anyhow::{anyhow, Result};
use drover_checks::test_support::{sha, strings};
use std::collections::{HashMap, HashSet};

fn with_pr(issue: u64, stage: IssueStage) -> QueueEntry {
    let mut e = sample_entry(issue, stage);
    e.pr_number = Some(issue * 10);
    e
}

fn touched(rows: &[(u64, &[&str])]) -> HashMap<u64, Vec<String>> {
    rows.iter().map(|(i, f)| (*i, strings(f))).collect()
}

#[test]
fn overlap_holds_only_behind_an_earlier_live_peer_sharing_files() {
    let me = with_pr(5, IssueStage::Checking);
    let early = with_pr(2, IssueStage::Review);
    let later = with_pr(9, IssueStage::Review);
    let files = touched(&[
        (5, &["src/a.rs", "src/b.rs"]),
        (2, &["src/b.rs", "src/c.rs", "src/a.rs"]),
        (9, &["src/a.rs"]),
    ]);
    let none = HashSet::new();
    let entries = vec![me.clone(), early.clone(), later.clone()];

    assert_eq!(
        find_overlap(&me, &entries, &files, &none),
        Some(Overlap {
            issue: 2,
            files: strings(&["src/a.rs", "src/b.rs"]),
        })
    );
    assert_eq!(find_overlap(&early, &entries, &files, &none), None);
    let disjoint = touched(&[(5, &["src/a.rs"]), (2, &["src/z.rs"])]);
    assert_eq!(find_overlap(&me, &entries, &disjoint, &none), None);
    assert_eq!(
        find_overlap(&me, &entries, &touched(&[(2, &["src/a.rs"])]), &none),
        None
    );

    for stage in [
        IssueStage::Merged,
        IssueStage::Closed,
        IssueStage::Parked,
        IssueStage::WaitingAsk,
    ] {
        let mut stuck = early.clone();
        stuck.stage = stage;
        assert_eq!(
            find_overlap(&me, &[me.clone(), stuck], &files, &none),
            None,
            "{stage:?}"
        );
    }
    let asked: HashSet<u64> = [2].into_iter().collect();
    assert_eq!(find_overlap(&me, &entries, &files, &asked), None);
    for until in [i64::MAX, 1] {
        let mut claimed = early.clone();
        claimed.claimed_by = Some("t3-code".into());
        claimed.claimed_until = Some(until);
        assert_eq!(
            find_overlap(&me, &[me.clone(), claimed], &files, &none),
            None,
            "{until}"
        );
    }
    let mut blocked = early;
    blocked.blocked_by = vec![5];
    assert_eq!(find_overlap(&me, &[me.clone(), blocked], &files, &none), None);
}

#[test]
fn overlap_picks_the_earliest_overlapping_peer_by_queue_position() {
    let me = with_pr(7, IssueStage::Checking);
    let mut first = with_pr(4, IssueStage::Fix);
    first.position = 1;
    let mut second = with_pr(3, IssueStage::Review);
    second.position = 2;
    let files = touched(&[(7, &["x.rs"]), (4, &["x.rs"]), (3, &["x.rs"])]);
    let got = find_overlap(&me, &[second, me.clone(), first], &files, &HashSet::new());
    assert_eq!(got.map(|o| o.issue), Some(4));
}

struct Case {
    entry: QueueEntry,
    head: String,
    checks: CheckState,
    verify: bool,
    behind: bool,
    overlap: Option<Overlap>,
}

impl Case {
    fn new(head: char) -> Self {
        let mut entry = sample_entry(7, IssueStage::Checking);
        entry.pr_number = Some(70);
        Self {
            entry,
            head: sha(head),
            checks: CheckState::Pass,
            verify: false,
            behind: false,
            overlap: None,
        }
    }

    fn reviewed(mut self, pass: bool) -> Self {
        self.entry.head_sha = Some(self.head.clone());
        self.entry.last_verdict = Some(if pass { "PASS" } else { "FAIL" }.into());
        self
    }

    fn decide(&self) -> FlowAction {
        decide(
            &IssueFacts {
                entry: self.entry.clone(),
                pr: Some(green_pr(&self.head)),
                checks: self.checks,
                lane_live: false,
                open_ask: false,
                integration: "staging".into(),
                max_rounds: 3,
                pre_impl: None,
                verify: self.verify,
                behind: self.behind,
                overlap: self.overlap.clone(),
                review_first: false,
                now: 0,
            },
            true,
            &HashSet::new(),
        )
    }
}

#[test]
fn stale_base_schedules_update_before_checks_and_review_lanes() {
    let head = sha('a');
    let update = FlowAction::Update {
        pr_number: 70,
        head_sha: head.clone(),
    };
    for checks in [CheckState::None, CheckState::Pass] {
        let case = Case {
            checks,
            behind: true,
            ..Case::new('a')
        };
        assert_eq!(case.decide(), update, "{checks:?}");
    }
    let fresh = Case {
        checks: CheckState::None,
        ..Case::new('a')
    };
    assert!(matches!(fresh.decide(), FlowAction::RunChecks { .. }));
    assert!(matches!(Case::new('a').decide(), FlowAction::SpawnReview { .. }));
    let pending = Case {
        checks: CheckState::Pending,
        behind: true,
        ..Case::new('a')
    };
    assert!(matches!(pending.decide(), FlowAction::Wait { .. }));
    let failing = Case {
        checks: CheckState::Fail,
        behind: true,
        ..Case::new('a')
    };
    assert!(matches!(failing.decide(), FlowAction::SpawnFix { .. }));
    let done = Case {
        behind: true,
        ..Case::new('a')
    }
    .reviewed(true);
    assert!(matches!(done.decide(), FlowAction::Merge { .. }));
    let failed = Case {
        behind: true,
        ..Case::new('a')
    }
    .reviewed(false);
    assert!(matches!(failed.decide(), FlowAction::SpawnFix { .. }));
}

#[test]
fn overlap_waits_for_a_green_check_and_preserves_updates_and_repairs() {
    let mut case = Case {
        checks: CheckState::None,
        overlap: Some(Overlap {
            issue: 2,
            files: strings(&["src/a.rs"]),
        }),
        ..Case::new('a')
    };
    assert!(matches!(case.decide(), FlowAction::RunChecks { .. }));
    case.behind = true;
    assert!(matches!(case.decide(), FlowAction::Update { .. }));
    case.checks = CheckState::Fail;
    assert!(matches!(case.decide(), FlowAction::SpawnFix { .. }));
    case.checks = CheckState::Pending;
    assert!(matches!(case.decide(), FlowAction::Wait { reason } if reason.contains("checks pending")));
}

#[test]
fn overlap_skips_clean_and_unavailable_peers_before_the_first_real_conflict() {
    let me = with_pr(8, IssueStage::Checking);
    let mut entries: Vec<_> = (1..=9).rev().map(|n| with_pr(n, IssueStage::Review)).collect();
    for p in &mut entries {
        if p.issue == 2 {
            p.blocked_by.push(me.issue);
        }
    }
    let mut files: HashMap<_, _> = (1..=9).map(|i| (i, strings(&["shared"]))).collect();
    files.insert(3, strings(&["other"]));
    let asked = HashSet::from([1]);
    let mut probed = Vec::new();
    let hold = crate::flow::find_overlap_unless(&me, &entries, &files, &asked, |p, _| {
        probed.push(p.issue);
        p.issue == 4
    });
    assert_eq!(probed, [4, 5]);
    assert_eq!(hold.map(|o| o.issue), Some(5));
}

#[test]
fn overlap_holds_review_ahead_of_update() -> Result<()> {
    let held = Case {
        behind: true,
        overlap: Some(Overlap {
            issue: 2,
            files: strings(&["src/a.rs"]),
        }),
        ..Case::new('a')
    };
    let FlowAction::Wait { reason } = held.decide() else {
        return Err(anyhow!("expected hold"));
    };
    assert!(reason.contains("#2") && reason.contains("src/a.rs"), "{reason}");
    let reviewed = Case {
        overlap: held.overlap.clone(),
        ..Case::new('a')
    }
    .reviewed(true);
    assert!(matches!(reviewed.decide(), FlowAction::Merge { .. }));
    Ok(())
}

#[test]
fn update_conflict_at_head_becomes_a_fix_round_then_an_ask() -> Result<()> {
    let mut case = Case::new('a');
    case.entry.workflow.update_conflict = Some(UpdateConflict {
        head: sha('a'),
        files: strings(&["src/a.rs", "Cargo.lock"]),
        extra: Vec::new(),
    });
    let FlowAction::SpawnFix { reason, next_round, .. } = case.decide() else {
        return Err(anyhow!("expected fix"));
    };
    assert_eq!(next_round, 1);
    assert_eq!(reason, "merging origin/staging conflicts in src/a.rs, Cargo.lock");
    if let Some(conflict) = case.entry.workflow.update_conflict.as_mut() {
        conflict.extra = (1..=14).map(|n| format!("x{n}")).collect();
    }
    let FlowAction::SpawnFix { reason, .. } = case.decide() else {
        return Err(anyhow!("expected fix"));
    };
    assert!(
        reason.contains("outside the conflict: x1, ") && reason.ends_with("x12 and 2 more"),
        "{reason}"
    );
    case.entry.round = 3;
    assert!(matches!(case.decide(), FlowAction::EscalateAsk { .. }));
    let mut moved = Case::new('b');
    moved.entry.workflow.update_conflict = case.entry.workflow.update_conflict.clone();
    assert!(matches!(moved.decide(), FlowAction::SpawnReview { .. }));
    Ok(())
}

#[test]
fn verify_runs_at_the_reviewed_head_without_an_update() -> Result<()> {
    let mut case = Case {
        behind: true,
        verify: true,
        ..Case::new('a')
    }
    .reviewed(true);
    assert!(matches!(case.decide(), FlowAction::SpawnVerify { ref head_sha, .. } if *head_sha == sha('a')));
    case.entry.workflow.verify = Some(StageVerdict {
        sha: sha('a'),
        pass: true,
    });
    let FlowAction::Merge { grant, .. } = case.decide() else {
        return Err(anyhow!("expected merge"));
    };
    assert_eq!(grant.head().to_string(), sha('a'));
    Ok(())
}
