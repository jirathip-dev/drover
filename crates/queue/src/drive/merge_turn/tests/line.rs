use super::{head, place, turn, Rig, Tree, AHEAD};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store};
use crate::drive::merge_turn::{can_land, edit, first, holds, next, MOVING};
use crate::flow::{decide, FlowAction, IssueFacts};
use crate::host::RepoHost;
use crate::model::{CheckState, HostPr, IssueStage, MergeRetry, MergeTurn, PendingMerge, QueueEntry};
use crate::test_support::{green_pr, sample_entry};
use anyhow::{anyhow, Result};
use std::collections::{HashSet, VecDeque};
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn bug_381_turns_that_are_off_leave_the_order_of_the_checks_alone() -> Result<()> {
    let off = |change: fn(&mut RepoConfig)| -> Result<Vec<u64>> {
        let mut rig = Rig::new(Tree::default())?;
        change(&mut rig.cfg);
        for issue in [2, 3, 5] {
            rig.add(issue, CheckState::None, None)?;
        }
        rig.edit(5, |e| e.workflow.merge_turn = Some(turn(1)))?;
        rig.drive()?;
        let checked = rig.tree.checked.lock().map_err(|_| anyhow!("poisoned"))?;
        Ok(checked.clone())
    };
    assert_eq!(off(|cfg| cfg.merge_turn_secs = 0)?, [2, 3, 5]);

    let mut last = sample_entry(5, IssueStage::Checking);
    last.workflow.merge_turn = Some(turn(1));
    let entries = [sample_entry(2, IssueStage::Checking), last];
    let batches = RepoConfig {
        batch_max: Some(4),
        ..RepoConfig::default()
    };
    for (cfg, batching) in [(batches, false), (RepoConfig::default(), true)] {
        let (mut queue, mut deferred) = (VecDeque::from([2, 5]), VecDeque::from([2, 5]));
        first(&cfg, batching, [&mut queue, &mut deferred], &entries);
        assert_eq!((queue, deferred), ([2, 5].into(), [2, 5].into()));
    }
    Ok(())
}

#[test]
fn bug_381_a_pr_for_another_branch_holds_nobody() -> Result<()> {
    let rig = Rig::new(Tree::default())?;
    rig.ready(1)?;
    rig.edit(1, |e| e.workflow.merge_turn = Some(turn(1)))?;
    rig.tree.host.with_state(|s| {
        if let Some(pr) = s.prs.get_mut(&10) {
            pr.base_branch = "other".into();
        }
    })?;
    rig.ready(3)?;
    rig.drive()?;
    let blocked = rig.entry(1)?;
    let reason = "PR #10 targets `other` instead of `staging`";
    assert_eq!((blocked.waiting.as_deref(), place(&blocked)), (Some(reason), Some(1)));
    assert_eq!(rig.landed()?, [3]);
    Ok(())
}

#[test]
fn bug_381_a_pending_merge_of_an_older_head_does_not_pass_the_line() -> Result<()> {
    let rig = Rig::repeating(Tree::default())?;
    rig.ready(3)?;
    let old = HostPr {
        head_sha: head(3, 99),
        ..rig.tree.host.get_pr(30)?
    };
    rig.edit(3, |e| e.workflow.pending_merge = Some(PendingMerge::reviewed(&old)))?;
    rig.drive()?;
    assert_eq!(rig.landed()?, Vec::<u64>::new());
    assert_eq!(rig.entry(3)?.waiting.as_deref(), Some(AHEAD));
    Ok(())
}

#[test]
fn bug_381_a_turn_ends_on_time_however_many_were_given_in_one_second() {
    let mut entries: Vec<QueueEntry> = Vec::new();
    for issue in 1..=12 {
        let mut entry = sample_entry(issue, IssueStage::Checking);
        entry.workflow.merge_turn = Some(next(&entries));
        entries.push(entry);
    }
    let now = Store::now_ts();
    let turns: Vec<MergeTurn> = entries.iter().filter_map(|e| e.workflow.merge_turn).collect();
    assert_eq!(
        turns.iter().map(|t| t.place).collect::<Vec<_>>(),
        (1..=12).collect::<Vec<_>>()
    );
    assert!(turns.iter().all(|t| t.since <= now), "{turns:?}");

    let taken = MergeTurn { place: 12, since: 100 };
    assert!(holds(taken, 60, 159));
    assert!(!holds(taken, 60, 160));
}

fn park(store: &Store) -> Result<()> {
    store.in_immediate_tx(|s| {
        let mut entry = s.queue_get("demo", 1)?.ok_or_else(|| anyhow!("gone"))?;
        entry.stage = IssueStage::Parked;
        s.queue_upsert(&entry)
    })
}

#[test]
fn bug_381_giving_up_a_turn_keeps_a_change_made_at_the_same_time() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("drv-turn-race-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    let path = dir.join("drover.db");
    let (store, other) = (Store::open(&path)?, Store::open(&path)?);
    let mut entry = sample_entry(1, IssueStage::Checking);
    (entry.pr_number, entry.head_sha) = (Some(10), Some(head(1, 0)));
    entry.workflow.merge_turn = Some(turn(1));
    store.queue_upsert(&entry)?;

    let expected = ExpectedPrState::from_entry(&entry);
    let (done, parked) = mpsc::channel();
    std::thread::scope(|scope| -> Result<()> {
        let saved = edit(&store, "demo", 1, &expected, |e| {
            scope.spawn(move || drop(done.send(park(&other))));
            assert!(
                parked.recv_timeout(Duration::from_millis(300)).is_err(),
                "the row is not locked"
            );
            e.workflow.merge_turn = None;
        })?;
        assert!(saved);
        parked.recv_timeout(Duration::from_secs(5))??;
        Ok(())
    })?;
    let both = store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("gone"))?;
    assert_eq!((both.stage, both.workflow.merge_turn), (IssueStage::Parked, None));
    drop(store);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn bug_381_giving_up_a_turn_leaves_a_changed_pr_alone() -> Result<()> {
    let rig = Rig::new(Tree::default())?;
    rig.ready(1)?;
    let expected = ExpectedPrState::from_entry(&rig.entry(1)?);
    rig.edit(1, |e| {
        e.head_sha = Some(head(1, 5));
        e.workflow.merge_turn = Some(turn(1));
    })?;
    let moved = rig.entry(1)?;
    assert!(!edit(&rig.store, "demo", 1, &expected, |e| e.workflow.merge_turn = None)?);
    assert_eq!(rig.entry(1)?, moved);
    Ok(())
}

fn decided_wait(checks: CheckState, lane_live: bool, base: &str) -> String {
    let pr = HostPr {
        base_branch: base.into(),
        ..green_pr(&head(7, 0))
    };
    let facts = IssueFacts {
        entry: sample_entry(7, IssueStage::Review),
        pr: Some(pr),
        checks,
        lane_live,
        open_ask: false,
        integration: "staging".into(),
        max_rounds: 3,
        pre_impl: None,
        verify: false,
        behind: false,
        overlap: None,
        review_first: false,
        now: Store::now_ts(),
    };
    match decide(&facts, true, &HashSet::new()) {
        FlowAction::Wait { reason } => reason,
        other => format!("not a wait: {other:?}"),
    }
}

#[test]
fn bug_381_only_a_known_moving_wait_holds_others() {
    let holds = |waiting: &str| {
        let mut entry = sample_entry(1, IssueStage::Checking);
        entry.pr_number = Some(10);
        entry.workflow.merge_retry = Some(MergeRetry {
            pr: 10,
            head: head(1, 0),
            tries: 1,
            retry_at: 0,
            reason: "the host said no".into(),
            unconfirmed: false,
            refresh: false,
            update_error: None,
        });
        entry.waiting = Some(waiting.into());
        can_land(&entry, &HashSet::new())
    };
    assert!(MOVING.iter().all(|known| holds(known)));
    assert!(holds("the host said no"));
    assert!(holds(&decided_wait(CheckState::Pending, false, "staging")));
    assert!(holds(&decided_wait(CheckState::Pass, true, "staging")));

    assert!(!holds(&decided_wait(CheckState::Pass, false, "other")));
    assert!(!holds(&format!("{} on PR #10", crate::drive::repair::dirty::WAIT)));
    for stuck in [
        "REFUSED OWNER_APPROVE: owner rejected the `[law]` gate list",
        "REFUSED CI_EDIT: owner rejected CI/policy file edits",
        "no check runner can take this PR: local is off",
        "cannot clear the update a stopped Drover left: locked",
        "checks not green",
        "a reason nobody has listed",
    ] {
        assert!(!holds(stuck), "{stuck}");
    }
}
