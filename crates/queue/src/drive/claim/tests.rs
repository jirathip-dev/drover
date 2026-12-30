use crate::config::RepoConfig;
use crate::db::Store;
use crate::drive::lookup::tests::{claim, Bench, IDLE};
use crate::drive::{DriveReport, DriveTurn};
use crate::heavy::HeavySlots;
use crate::host::fake::FakeState;
use crate::host::RepoHost;
use crate::model::{IssueStage, QueueEntry, CAP_WAIT};
use crate::scratch::ScratchDir;
use anyhow::{anyhow, Result};

fn bench(max_in_flight: usize) -> Result<Bench> {
    let cfg = RepoConfig {
        max_in_flight,
        ..RepoConfig::default()
    };
    Bench::on(Store::open_memory()?, ScratchDir::new("claimed")?, cfg)
}

fn drive(bench: &Bench) -> Result<DriveReport> {
    bench.turn(&bench.lanes, IDLE, &mut DriveTurn::default(), None)
}

fn change(bench: &Bench, issue: u64, change: impl FnOnce(&mut QueueEntry)) -> Result<()> {
    let mut entry = get(bench, issue)?;
    change(&mut entry);
    bench.store.queue_upsert(&entry)
}

fn get(bench: &Bench, issue: u64) -> Result<QueueEntry> {
    let entry = bench.store.queue_get("demo", issue)?;
    entry.ok_or_else(|| anyhow!("no #{issue}"))
}

fn failing_pr(bench: &Bench, issue: u64, stage: IssueStage) -> Result<u64> {
    let (title, head) = (format!("Fixes #{issue}"), format!("drover/issue-{issue}"));
    let pr = bench.host.create_pr(&title, &title, &head, "staging")?;
    change(bench, issue, |e| {
        (e.stage, e.pr_number, e.head_sha) = (stage, Some(pr.number), Some(pr.head_sha));
        e.failed_heads = vec!["a".repeat(40), "b".repeat(40)];
    })?;
    Ok(pr.number)
}

fn close_pr(bench: &Bench, pr: u64) -> Result<()> {
    let close = |s: &mut FakeState| s.prs.get_mut(&pr).map(|pr| pr.state = "closed".into());
    bench.host.with_state(close).map(drop)
}

#[test]
fn issue_541_a_claimed_pr_leaves_its_place_to_the_next_issue() -> Result<()> {
    for (lane, started) in [(None, 1), (Some("drv-demo-1-fix"), 0)] {
        let bench = bench(1)?;
        failing_pr(&bench, 1, IssueStage::Fix)?;
        claim(&bench.store)?;
        bench.add("Print rows")?;
        bench.lanes.with_state(|s| s.fail_list = lane.is_some())?;
        change(&bench, 1, |e| e.lane = lane.map(Into::into))?;
        let DriveReport { in_flight, actions, .. } = drive(&bench)?;
        assert_eq!((bench.spawned()?, in_flight), (started, 1), "{actions:?}");
    }
    Ok(())
}

#[test]
fn issue_541_the_brake_counts_no_claimed_issue_and_a_held_issue_names_it() -> Result<()> {
    for claimed in [false, true] {
        let bench = bench(4)?;
        let other = bench.add("Sort rows")?;
        for issue in [1, other] {
            failing_pr(&bench, issue, IssueStage::Review)?;
        }
        if claimed {
            claim(&bench.store)?;
        }
        let next = bench.add("Print rows")?;
        let failing = drive(&bench)?.recovery_issues;
        let held = get(&bench, next)?;
        if claimed {
            assert_eq!((failing, held.stage), (vec![], IssueStage::Impl));
        } else {
            let brake = format!("auto_recovery holds new starts until fewer than two of #1, #{other} keep failing");
            assert_eq!((failing, held.waiting), (vec![1, other], Some(brake)));
        }
    }
    Ok(())
}

#[test]
fn issue_541_a_claim_that_ends_in_a_drive_takes_its_place_back_at_once() -> Result<()> {
    let bench = bench(1)?;
    let pr = failing_pr(&bench, 1, IssueStage::Queued)?;
    claim(&bench.store)?;
    change(&bench, 1, |e| e.claimed_until = Some(1))?;
    close_pr(&bench, pr)?;
    bench.add("Print rows")?;
    for _ in 0..3 {
        let report = drive(&bench)?;
        assert!(report.in_flight <= 1 && bench.spawned()? <= 1, "{:?}", report.actions);
    }
    assert_eq!((bench.spawned()?, get(&bench, 1)?.has_claim()), (1, false));
    Ok(())
}

#[test]
fn issue_541_a_released_issue_without_its_pr_waits_for_a_free_place() -> Result<()> {
    for case in ["ends in the drive", "ends later", "unclaimed"] {
        let bench = bench(1)?;
        let pr = failing_pr(&bench, 1, IssueStage::Fix)?;
        claim(&bench.store)?;
        close_pr(&bench, pr)?;
        let next = bench.add("Print rows")?;
        bench.store.queue_reorder("demo", &[next, 1], "t")?;
        if case != "ends in the drive" {
            drive(&bench)?;
        }
        if case == "unclaimed" {
            bench
                .store
                .queue_unclaim_with_event("demo", 1, None, true, false, "t")?;
        } else {
            change(&bench, 1, |e| e.claimed_until = Some(1))?;
        }
        for _ in 0..3 {
            let DriveReport { in_flight, actions, .. } = drive(&bench)?;
            assert_eq!((bench.spawned()?, in_flight), (1, 1), "{case}: {actions:?}");
        }
        let held = get(&bench, 1)?;
        assert_eq!(
            (held.stage, held.waiting.as_deref()),
            (IssueStage::Queued, Some(CAP_WAIT)),
            "{case}"
        );
        assert_eq!((held.pr_number, held.has_claim()), (None, false));

        change(&bench, next, |e| (e.stage, e.lane) = (IssueStage::Closed, None))?;
        drive(&bench)?;
        assert_eq!(
            (bench.spawned()?, get(&bench, 1)?.stage),
            (2, IssueStage::Impl),
            "{case}"
        );
    }
    Ok(())
}

#[test]
fn issue_541_a_blocker_of_an_idle_claimed_pr_does_not_pass_a_full_repo() -> Result<()> {
    for (idle, heavy, started) in [(true, false, 1), (true, true, 1), (false, false, 2)] {
        let bench = bench(1)?;
        failing_pr(&bench, 1, IssueStage::Fix)?;
        let (other, blocker) = (bench.add("Print rows")?, bench.add("Sort rows")?);
        bench.store.queue_set_blockers("demo", 1, &[blocker], "t")?;
        bench.store.queue_reorder("demo", &[other, blocker, 1], "t")?;
        if idle {
            claim(&bench.store)?;
        }
        change(&bench, other, |e| {
            (e.stage, e.lane) = (IssueStage::Impl, Some("drv-demo-2-impl".into()));
        })?;
        bench.lanes.with_state(|s| s.fail_list = true)?;
        let mut slots = HeavySlots::default();
        slots.max = 4;
        let turn = &mut DriveTurn::default();
        let report = bench.turn(&bench.lanes, IDLE, turn, heavy.then_some(&mut slots))?;
        assert_eq!(
            1 + bench.spawned()?,
            started,
            "idle={idle} heavy={heavy}: {:?}",
            report.actions
        );
    }
    Ok(())
}
