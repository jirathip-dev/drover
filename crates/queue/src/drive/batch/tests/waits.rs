use super::{Change, Rig, LATER, MERGE_LIMIT_SECS};
use crate::db::{Store, StoreAccess};
use crate::drive::batch::BatchCtx;
use crate::drive::checks::Reservation;
use crate::drive::{DriveReport, DriveTurn, LaneAccounts, LaneCtx};
use crate::host::fake::{FakeHost, FakeState};
use crate::model::{HostPr, IssueStage};
use crate::records::batch::{Batch, Phase, BRANCH_PREFIX};
use crate::shed::FakeLaneRunner;
use crate::test_support::drive_turn;
use anyhow::{anyhow, ensure, Result};
use std::sync::atomic::Ordering::SeqCst;

const PAUSE_SECS: i64 = 60;

const OLD_BATCH_PR: u64 = 900;

fn is_batch_pr(pr: &HostPr) -> bool {
    pr.head_branch.starts_with(BRANCH_PREFIX)
}

pub(super) fn no_lookup_after_a_merge(host: &mut FakeState, number: u64) -> Result<()> {
    let batch_pr = host.prs.get(&number).is_some_and(is_batch_pr);
    ensure!(
        !batch_pr || host.merge_calls == 0,
        "host unavailable fetching PR #{number}"
    );
    Ok(())
}

fn retarget_during_the_gates(host: &FakeHost) -> Result<()> {
    host.with_state(|s| {
        s.on_get_pr = Some(|s, number| {
            let batch_pr = s.prs.values_mut().find(|p| number == 20 && is_batch_pr(p));
            if let Some(pr) = batch_pr {
                pr.base_branch = "release".into();
            }
            Ok(())
        });
    })
}

impl Rig {
    fn stage(&self, issue: u64) -> Result<Option<IssueStage>> {
        Ok(self.store.queue_get("demo", issue)?.map(|e| e.stage))
    }

    fn move_member(&self, issue: u64, stage: IssueStage) -> Result<()> {
        let entry = self.store.queue_get("demo", issue)?;
        let mut entry = entry.ok_or_else(|| anyhow!("#{issue} left the queue"))?;
        entry.stage = stage;
        self.store.queue_upsert(&entry)
    }

    fn change_pr(&self, number: u64, change: Change) -> Result<()> {
        self.host.with_state(|s| s.prs.get_mut(&number).map(change))?;
        Ok(())
    }

    fn drive_in(&self, turn: &mut DriveTurn) -> Result<DriveReport> {
        let lanes = FakeLaneRunner::new();
        for _ in 0..6 {
            let report = drive_turn(&self.cfg, &self.store, &self.host, &lanes, &self.tree, turn, None)?;
            if report.is_some() || turn.request.is_some() {
                return Ok(report.unwrap_or_default());
            }
        }
        Err(anyhow!("the drive did not end"))
    }

    fn advance_beside(&self, running: &[Reservation]) -> Result<()> {
        let lanes = FakeLaneRunner::new();
        let lane = LaneCtx {
            repo_name: "demo",
            cfg: &self.cfg,
            lanes: &lanes,
            host_tools: &[],
            policy_file: None,
            store: StoreAccess::Direct(&self.store),
            accounts: LaneAccounts::default(),
            slots: None,
            unclosed: crate::drive::unused::Survivors::default(),
            cloud: crate::config::cloud::MayUse::default(),
            trusted_authors: &[],
        };
        let ctx = BatchCtx {
            lane: &lane,
            host: &self.host,
            worktrees: &self.tree,
            actor: "test",
        };
        ctx.advance(running, &mut DriveReport::default()).map(|_| ())
    }
}

#[test]
fn bug_354_a_wait_does_not_make_a_changed_member_ready_to_merge_again() -> Result<()> {
    for stage in [IssueStage::Review, IssueStage::Queued, IssueStage::Fix] {
        let rig = Rig::busy()?;
        rig.move_member(2, stage)?;
        for lookup_fails in [false, true, false] {
            rig.host.with_state(|s| {
                s.fail_get_pr.clear();
                s.fail_get_pr.extend(lookup_fails.then_some(rig.batch_pr));
            })?;
            rig.edit(|b| b.retry_at = 0)?;
            rig.drive()?;
            assert_eq!(rig.stage(2)?, Some(stage), "the wait changed the stage");
            assert_eq!(rig.merges_sent()?, 1, "a batch with a changed member was sent again");
            rig.assert_held()?;
        }
        let shown = rig.waiting(2)?;
        let why = format!("not asked again: #2 is now {}", stage.as_str());
        assert!(shown.contains(&why), "{shown}");
        rig.host_merges()?;
        rig.drive()?;
        rig.assert_landed_once()?;
    }
    Ok(())
}

#[test]
fn bug_354_a_pause_that_ends_during_a_lookup_holds_until_the_next_tick() -> Result<()> {
    for sent in [true, false] {
        let rig = Rig::busy()?;
        rig.edit(|b| {
            b.retry_at = Store::now_ts() + PAUSE_SECS;
            b.merge_sent = b.merge_sent.filter(|_| sent);
        })?;
        rig.host.with_state(|s| {
            s.on_get_pr = Some(|_, _| {
                LATER.set(PAUSE_SECS + 30);
                Ok(())
            });
        })?;
        rig.drive()?;
        assert_eq!(rig.merges_sent()?, 1, "it asked in the tick that began in the pause");
        for _ in 0..2 {
            rig.drive()?;
            assert_eq!(rig.merges_sent()?, 2, "the second busy answer started no pause");
        }
        assert!(rig.waiting(1)?.contains("asking again in 600s"), "{}", rig.waiting(1)?);
        rig.assert_held()?;
        LATER.set(0);
    }
    Ok(())
}

#[test]
fn bug_354_a_busy_answer_pauses_also_while_the_finished_check_holds_its_slot() -> Result<()> {
    let rig = Rig::busy()?;
    rig.edit(|b| {
        b.retry_at = 0;
        b.merge_sent = None;
    })?;
    let batch = rig.store.batches("demo")?.pop().ok_or_else(|| anyhow!("no batch"))?;
    let slot: Reservation = serde_json::from_value(serde_json::json!({
        "repo": "demo", "issue": 1, "pr": 0, "branch": "", "head": batch.head(2)?,
        "heavy": false, "overflow": false, "batch": true,
    }))?;
    assert!(slot.runs_batch("demo", &batch));
    for _ in 0..2 {
        rig.advance_beside(std::slice::from_ref(&slot))?;
        assert_eq!(rig.merges_sent()?, 2, "the busy answer started no pause");
    }
    assert_eq!(rig.tree.checks.load(SeqCst), 1);
    rig.assert_held()
}

#[test]
fn bug_354_a_batch_pr_retargeted_during_the_gates_is_not_merged() -> Result<()> {
    for already_sent in [false, true] {
        let mut rig = if already_sent {
            let rig = Rig::busy()?;
            rig.host.with_state(|s| s.defer_merge = None)?;
            retarget_during_the_gates(&rig.host)?;
            rig.edit(|b| b.retry_at = 0)?;
            rig.drive()?;
            rig
        } else {
            Rig::asked(retarget_during_the_gates)?
        };
        let sent = usize::from(already_sent);
        assert_eq!(rig.merges_sent()?, sent, "it asked to merge into `release`");
        rig.assert_held()?;
        rig.host.with_state(|s| s.on_get_pr = None)?;
        rig.change_batch_pr(|pr| pr.base_branch = "staging".into())?;
        rig.edit(|b| b.retry_at = 0)?;
        rig.restart()?;
        rig.drive()?;
        assert_eq!(rig.merges_sent()?, 1);
        if already_sent {
            rig.assert_held()?;
            rig.host_merges()?;
            rig.drive()?;
        }
        rig.assert_landed_once()?;
    }
    Ok(())
}

type Step = fn(&mut Rig) -> Result<()>;

const CHANGED_AND_RESTORED: [(Step, Step, &str); 5] = [
    (
        |rig| rig.move_member(2, IssueStage::Review),
        |rig| rig.move_member(2, IssueStage::Checking),
        "#2 is now",
    ),
    (
        |rig| rig.change_pr(20, |pr| pr.base_branch = "release".into()),
        |rig| rig.change_pr(20, |pr| pr.base_branch = "staging".into()),
        "PR #20 is not the reviewed one",
    ),
    (
        |rig| rig.change_batch_pr(|pr| pr.base_branch = "release".into()),
        |rig| rig.change_batch_pr(|pr| pr.base_branch = "staging".into()),
        "is not at the checked head, branch and base",
    ),
    (
        |rig| {
            rig.tree.moved.store(true, SeqCst);
            Ok(())
        },
        |rig| {
            rig.tree.moved.store(false, SeqCst);
            Ok(())
        },
        "`staging` moved",
    ),
    (
        |rig| {
            rig.cfg.integration = "release".into();
            Ok(())
        },
        |rig| {
            rig.cfg.integration = "staging".into();
            Ok(())
        },
        "is now `release`, not `staging`",
    ),
];

const BATCH_PR_CHANGE: usize = 2;

#[test]
fn bug_354_a_change_seen_once_stops_retries_also_after_it_is_undone_and_a_restart() -> Result<()> {
    for (index, (change, restore, why)) in CHANGED_AND_RESTORED.into_iter().enumerate() {
        for (seen_in_the_pause, lookup_fails) in [(true, false), (false, false), (true, true), (false, true)] {
            if lookup_fails && index == BATCH_PR_CHANGE {
                continue;
            }
            let mut rig = Rig::busy()?;
            if !seen_in_the_pause {
                rig.edit(|b| b.retry_at = 0)?;
            }
            change(&mut rig)?;
            let unreachable = [rig.batch_pr, 10];
            rig.host.with_state(|s| {
                s.fail_get_pr.extend(unreachable.into_iter().filter(|_| lookup_fails));
            })?;
            rig.drive()?;
            rig.host.with_state(|s| s.fail_get_pr.clear())?;
            restore(&mut rig)?;
            rig.restart()?;
            for lookup_fails in [true, false] {
                rig.host.with_state(|s| {
                    s.on_get_pr = lookup_fails.then_some(no_lookup_after_a_merge);
                })?;
                rig.edit(|b| b.retry_at = 0)?;
                rig.drive()?;
                assert_eq!(rig.merges_sent()?, 1, "{why}: a changed batch was sent again");
                rig.assert_held()?;
                let shown = rig.waiting(1)?;
                assert!(shown.contains(why), "{shown}");
                assert_eq!(shown.contains("looking again"), lookup_fails, "{shown}");
                assert!(!shown.contains("asking again"), "{shown}");
            }
            if index % 2 == 0 {
                rig.host_merges()?;
                rig.drive()?;
                rig.assert_landed_once()?;
            } else {
                rig.edit(|b| b.merge_sent = b.merge_sent.map(|sent| sent - MERGE_LIMIT_SECS))?;
                rig.drive()?;
                let why = rig.dissolved_because()?;
                assert!(why.contains("was not confirmed as merged within 30 minutes"), "{why}");
            }
            assert_eq!(rig.merges_sent()?, 1);
        }
    }
    Ok(())
}

fn retarget_member_and_fail_after_the_merge(host: &mut FakeState, number: u64) -> Result<()> {
    let sent = host.merge_calls > 0;
    if let Some(pr) = host.prs.get_mut(&20).filter(|_| sent) {
        pr.base_branch = "release".into();
    }
    no_lookup_after_a_merge(host, number)
}

#[test]
fn bug_354_a_change_seen_after_an_accepted_merge_stops_retries_also_after_it_is_undone() -> Result<()> {
    type Hook = fn(&mut FakeState, u64) -> Result<()>;
    let cases: [(Hook, &str); 2] = [
        (
            |s, number| {
                let sent = s.merge_calls > 0;
                let batch_pr = s.prs.get_mut(&number).filter(|pr| sent && is_batch_pr(pr));
                if let Some(pr) = batch_pr {
                    pr.base_branch = "release".into();
                }
                Ok(())
            },
            "is not at the checked head, branch and base",
        ),
        (
            retarget_member_and_fail_after_the_merge,
            "PR #20 is not the reviewed one",
        ),
    ];
    for (hook, why) in cases {
        let mut rig = Rig::asked(|host| {
            host.with_state(|s| {
                s.merge_shows_late = true;
                s.on_get_pr = Some(hook);
            })
        })?;
        rig.assert_held()?;
        let shown = rig.waiting(1)?;
        assert!(shown.contains(why), "{shown}");
        assert!(shown.contains("the host accepted the merge"), "{shown}");
        assert!(!shown.contains("asking again"), "{shown}");
        rig.host.with_state(|s| s.on_get_pr = None)?;
        rig.change_batch_pr(|pr| pr.base_branch = "staging".into())?;
        rig.change_pr(20, |pr| pr.base_branch = "staging".into())?;
        rig.restart()?;
        for _ in 0..2 {
            rig.edit(|b| b.retry_at = 0)?;
            rig.drive()?;
            assert_eq!(rig.merges_sent()?, 1, "{why}: a changed batch was sent again");
            rig.assert_held()?;
        }
        rig.host_merges()?;
        rig.drive()?;
        rig.assert_landed_once()?;
    }
    Ok(())
}

#[test]
fn bug_354_a_pause_that_ends_during_the_cleanup_of_an_older_batch_holds_until_the_next_tick() -> Result<()> {
    let rig = Rig::busy()?;
    rig.edit(|b| b.retry_at = Store::now_ts() + PAUSE_SECS)?;
    let batch = rig.store.batches("demo")?.pop().ok_or_else(|| anyhow!("no batch"))?;
    let older = Batch {
        id: "older".into(),
        phase: Phase::Dropped,
        pr: Some(OLD_BATCH_PR),
        merge_sent: None,
        ..batch.clone()
    };
    rig.store.batch_delete("demo", &batch.id)?;
    rig.store.batch_put(&older)?;
    rig.store.batch_put(&batch)?;
    rig.host.with_state(|s| {
        let mut closed = s.prs.get(&rig.batch_pr).cloned();
        if let Some(pr) = closed.as_mut() {
            pr.number = OLD_BATCH_PR;
            pr.state = "closed".into();
        }
        s.prs.extend(closed.map(|pr| (OLD_BATCH_PR, pr)));
        s.on_get_pr = Some(|_, number| {
            if number == OLD_BATCH_PR {
                LATER.set(PAUSE_SECS + 30);
            }
            Ok(())
        });
    })?;
    rig.drive()?;
    assert_eq!(LATER.get(), PAUSE_SECS + 30, "the older batch was not cleaned up");
    assert_eq!(rig.store.batches("demo")?.len(), 1);
    assert_eq!(rig.merges_sent()?, 1, "it asked in the tick that began in the pause");
    rig.drive()?;
    assert_eq!(rig.merges_sent()?, 2);
    rig.assert_held()
}

#[test]
fn issue_541_a_claimed_member_keeps_its_place_until_the_check_of_its_dissolved_batch_ends() -> Result<()> {
    let mut rig = Rig::asked(|_| Ok(()))?;
    rig.store = Store::open_memory()?;
    rig.host = FakeHost::new();
    for issue in [1, 2] {
        rig.reviewed(issue)?;
    }
    let turn = |checking: Vec<Reservation>| -> Result<(DriveTurn, DriveReport)> {
        let mut turn = DriveTurn {
            background: true,
            checking,
            ..DriveTurn::default()
        };
        let report = rig.drive_in(&mut turn)?;
        Ok((turn, report))
    };
    let (started, _) = turn(Vec::new())?;
    let work = started.request.ok_or_else(|| anyhow!("no check was asked for"))?;
    let saved = serde_json::to_value(work.reservation(&rig.cfg))?;
    for issue in [1, 2] {
        rig.store
            .queue_claim_with_event("demo", issue, None, None, "alice", None, true, None, "t")?;
    }
    for _ in 0..2 {
        let (_, report) = turn(vec![serde_json::from_value(saved.clone())?])?;
        assert_eq!((rig.members()?, report.in_flight), (vec![], 2), "{:?}", report.actions);
    }
    assert_eq!(rig.events("batch-dissolved")?.len(), 1);
    assert_eq!(turn(Vec::new())?.1.in_flight, 0);
    Ok(())
}
