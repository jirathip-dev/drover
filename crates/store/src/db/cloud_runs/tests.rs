use crate::db::{ExpectedPrState, Store};
use crate::model::cloud::run::{Aside, CloudRun, Outcome, Step};
use crate::model::{HostPr, IssueStage, QueueEntry, RETRY_MERGE_OPTION};
use crate::test_support::{cloud_run, lend, queue_entry};
use anyhow::{Context, Result};
use serde_json::json;
use std::collections::HashSet;

fn reserve(store: &Store, run: &mut CloudRun, entry: &QueueEntry) -> Result<bool> {
    let expected = ExpectedPrState::from_entry(entry);
    store.reserve_cloud_run(run, (entry.stage, &expected), &HashSet::new())
}

fn ends(store: &Store, run: &mut CloudRun) -> Result<()> {
    run.step = Step::Decided;
    run.outcome = Some(Outcome::Aside(Aside {
        why: "the push failed".into(),
        goes_on: true,
        ..Aside::default()
    }));
    store.save_cloud_run(run)?;
    store.end_cloud_run(run, &[], "t").map(drop)
}

fn entry(store: &Store, issue: u64) -> Result<QueueEntry> {
    store.queue_get("demo", issue)?.context("no entry")
}

fn pr(number: u64, branch: &str) -> HostPr {
    HostPr {
        number,
        head_branch: branch.into(),
        state: "open".into(),
        same_repo: true,
        ..HostPr::default()
    }
}

fn refusal<T>(result: Result<T>) -> String {
    result.err().map_or_default(|err| err.to_string())
}

#[test]
fn one_save_takes_the_issue_the_pr_and_its_branch() -> Result<()> {
    let store = Store::open_memory()?;
    let run = lend(&store, "demo", 1)?;
    assert_eq!(entry(&store, 1)?.stage, IssueStage::Fix);
    assert_eq!(run.back_to, Some((IssueStage::Checking, None)));
    assert_eq!(store.cloud_run_out("demo", 1)?, Some(run));

    let free = queue_entry("demo", 2, 0, IssueStage::Checking);
    store.queue_upsert(&free)?;
    for (pr, branch) in [(2, "other"), (3, "issue-1")] {
        let mut second = cloud_run("demo", 2);
        (second.pr, second.branch) = (pr, branch.into());
        assert!(!reserve(&store, &mut second, &free)?, "{pr} {branch}");
        assert_eq!(entry(&store, 2)?, free, "nothing is half taken");
    }
    for adopted in [pr(2, "other"), pr(3, "issue-1")] {
        let why = refusal(store.queue_add_from_pr("demo", 3, None, None, &[], &adopted, "t"));
        assert!(why.contains("in use by cloud fix lane"), "{why}");
    }
    let mut third = cloud_run("demo", 2);
    (third.pr, third.branch) = (3, "issue-2".into());
    assert!(reserve(&store, &mut third, &free)?);
    Ok(())
}

#[test]
fn a_branch_or_a_pr_has_one_worker_whoever_comes_first() -> Result<()> {
    let store = Store::open_memory()?;
    let mut run = cloud_run("demo", 1);
    run.branch = "drover/issue-2".into();
    let owner = queue_entry("demo", 1, 0, IssueStage::Checking);
    let mut others = [2, 3, 4].map(|issue| queue_entry("demo", issue, 1, IssueStage::Queued));
    let [_, same_pr, same_head] = &mut others;
    same_pr.pr_number = Some(run.pr);
    same_head.workflow.pr_head_branch = Some(run.branch.clone());
    for entry in others.iter().chain([&owner]) {
        store.queue_upsert(entry)?;
    }
    for entry in &others {
        let lane = Some("drv-demo-9-design".into());
        store.queue_upsert(&QueueEntry { lane, ..entry.clone() })?;
        assert!(!reserve(&store, &mut run, &owner)?, "#{} has it", entry.issue);
        store.queue_upsert(entry)?;
    }
    assert!(reserve(&store, &mut run, &owner)?);
    let starts = |entry: &QueueEntry| {
        let expected = ExpectedPrState::from_entry(entry);
        let (from, to) = (entry.stage, IssueStage::Design);
        store.queue_claim_spawn("demo", entry.issue, from, to, &expected, &HashSet::new())
    };
    for entry in &others {
        assert!(starts(entry)?.is_none(), "#{}", entry.issue);
    }
    ends(&store, &mut run)?;
    for entry in &others {
        assert!(starts(entry)?.is_some(), "#{}", entry.issue);
    }
    Ok(())
}

#[test]
fn a_stop_that_is_taken_back_after_the_run_does_not_bring_its_lane_back() -> Result<()> {
    for over in [false, true] {
        let store = Store::open_memory()?;
        let mut run = lend(&store, "demo", 1)?;
        let mut now = entry(&store, 1)?;
        now.lane = Some(run.lane.clone());
        store.queue_upsert(&now)?;
        let stopped = store.queue_stop_lane(&run.lane, "owner")?.context("not stopped")?;
        if over {
            ends(&store, &mut run)?;
        }
        store.queue_restore_stopped_lane(&run.lane, &stopped)?;
        let after = entry(&store, 1)?;
        let want = if over { IssueStage::Parked } else { now.stage };
        assert_eq!((after.lane.is_some(), after.stage), (!over, want));
    }
    Ok(())
}

#[test]
fn an_issue_leaves_the_queue_or_gets_another_pr_only_after_its_cloud_fix() -> Result<()> {
    let store = Store::open_memory()?;
    let mut run = lend(&store, "demo", 1)?;
    let mut claimed = entry(&store, 1)?;
    claimed.claimed_by = Some("alice".into());
    store.queue_upsert(&claimed)?;
    let removed = refusal(store.queue_remove("demo", 1, "t"));
    let closed = refusal(store.queue_unclaim_with_event("demo", 1, None, true, true, "t"));
    for why in [removed, closed] {
        assert!(why.contains("stays in the queue") && why.contains(&run.lane), "{why}");
    }
    let other = refusal(store.queue_add_from_pr("demo", 1, None, None, &[], &pr(7, "new"), "t"));
    assert!(other.contains("keeps PR #2"), "{other}");
    assert_eq!(entry(&store, 1)?, claimed);

    let expected = ExpectedPrState::from_entry(&claimed);
    store.queue_unclaim_with_event("demo", 1, None, true, false, "t")?;
    let (from, to) = (entry(&store, 1)?.stage, IssueStage::Review);
    let claim = store.queue_claim_spawn("demo", 1, from, to, &expected, &HashSet::new())?;
    assert!(claim.is_none(), "no other lane starts");

    ends(&store, &mut run)?;
    assert!(store.queue_remove("demo", 1, "t")?);
    Ok(())
}

#[test]
fn a_saved_step_is_never_taken_back_and_other_saves_do_not_touch_it() -> Result<()> {
    let store = Store::open_memory()?;
    let mut run = lend(&store, "demo", 1)?;
    let old = (run.clone(), entry(&store, 1)?);
    run.step = Step::Prompted;
    store.save_cloud_run(&run)?;
    let is_refused = |run: &CloudRun| refusal(store.save_cloud_run(run)).contains("later step");
    assert!(is_refused(&old.0));
    (run.step, run.outcome) = (Step::Decided, Some(Outcome::Aside(Aside::default())));
    store.save_cloud_run(&run)?;
    let mut other = run.clone();
    other.outcome = Some(Outcome::Published);
    assert!(is_refused(&old.0) && is_refused(&other), "decided once");

    store.queue_save_drive(&old.1)?;
    store.queue_claim_with_event("demo", 1, None, None, "alice", None, true, None, "t")?;
    store.queue_unclaim_with_event("demo", 1, None, true, false, "t")?;
    assert_eq!(store.cloud_run_out("demo", 1)?, Some(run));
    Ok(())
}

#[test]
fn a_stop_of_the_owner_is_saved_with_the_run_and_an_unpark_does_not_undo_it() -> Result<()> {
    for how in ["stop", "stop of an ended lane", "park", "answer"] {
        let store = Store::open_memory()?;
        let run = lend(&store, "demo", 1)?;
        let mut now = entry(&store, 1)?;
        let park_from = |stage| QueueEntry { stage, ..now.clone() };
        match how {
            "park" => {
                store.queue_upsert(&park_from(IssueStage::Queued))?;
                store.queue_set_parked("demo", 1, true, "owner")?;
            }
            "answer" => {
                store.queue_upsert(&park_from(IssueStage::WaitingAsk))?;
                store.queue_upsert(&park_from(IssueStage::Parked))?;
            }
            _ => {
                now.lane = (how == "stop").then(|| run.lane.clone());
                store.queue_upsert(&now)?;
                let parked = store.queue_stop_lane(&run.lane, "owner")?;
                assert_eq!(parked.is_some(), how == "stop");
            }
        }
        let stopped = || -> Result<bool> { Ok(store.cloud_run(&run.lane)?.context("no run")?.stopped) };
        assert!(stopped()?, "{how}");
        if entry(&store, 1)?.stage == IssueStage::Parked {
            store.queue_set_parked("demo", 1, false, "owner")?;
        }
        store.save_cloud_run(&run)?;
        assert!(stopped()?, "{how}: neither an unpark nor a later step undoes it");
    }
    Ok(())
}

#[test]
fn what_was_set_aside_is_found_by_its_pr_whatever_happens_to_the_issue() -> Result<()> {
    let store = Store::open_memory()?;
    let mut run = lend(&store, "demo", 1)?;
    run.pins = vec!["refs/drover/cloud/x/pin/ccc".into()];
    assert_eq!(store.last_cloud_fix_left("demo", 2)?, None);
    ends(&store, &mut run)?;
    let told = |entry: &QueueEntry| entry.workflow.notes.values().any(|left| left.contains("pin/ccc"));
    assert!(told(&entry(&store, 1)?), "the issue says it");
    store.queue_remove("demo", 1, "t")?;
    store.queue_upsert(&queue_entry("demo", 1, 0, IssueStage::Queued))?;
    assert!(!told(&entry(&store, 1)?));
    let known = store.last_cloud_fix_left("demo", 2)?;
    assert!(known.is_some_and(|left| left.contains("the push failed") && left.contains("pin/ccc")));
    assert_eq!(store.last_cloud_fix_left("demo", 3)?, None);
    let mut done = lend(&store, "other", 2)?;
    (done.step, done.outcome) = (Step::Decided, Some(Outcome::Published));
    store.end_cloud_run(&done, &[], "t")?;
    assert_eq!(store.last_cloud_fix_left("other", 2)?, None);
    Ok(())
}

#[test]
fn a_started_cloud_fix_counts_as_a_start_but_never_as_work_in_the_normal_checkout() -> Result<()> {
    let store = Store::open_memory()?;
    let ask = store.create_ask("demo", Some(1), "merge", "Retry?", &[RETRY_MERGE_OPTION.into()], "t")?;
    store.answer_ask(&ask.id, RETRY_MERGE_OPTION, "alice")?;
    assert!(store.merge_retry_answered("demo", 1)?);
    let run = cloud_run("demo", 1);
    let start = json!({"lane": run.lane, "branch": run.branch, "pr": run.pr, "head_sha": run.from, "round": 1});
    for kind in ["cloud-fix-started", "cloud-fix-ended"] {
        store.append_event("demo", Some(1), kind, "t", &start)?;
    }
    assert!(!store.merge_retry_answered("demo", 1)?, "it was for the fix before");
    let shown = store.lane_spawn_meta(&run.lane, Some("demo"), Some(1))?;
    assert_eq!((shown.branch.as_deref(), shown.pr_number), (Some("issue-1"), Some(2)));

    let work_here = store.conflict_attempt(&queue_entry("demo", 1, 0, IssueStage::Fix))?;
    assert_eq!(work_here.events, []);
    assert_eq!(store.last_lane_end("demo", 1, &["drv-demo-1-fix".into()])?, None);
    Ok(())
}
