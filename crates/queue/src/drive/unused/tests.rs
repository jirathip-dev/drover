use crate::config::RepoConfig;
use crate::db::{Store, UnusedLane};
use crate::drive::lookup::tests::{at_its_limit, claim, silent_after_a_nudge, tells, Bench, Hook, IDLE};
use crate::drive::DriveTurn;
use crate::heavy::HeavySlots;
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::scratch::ScratchDir;
use crate::shed::LaneRunner;
use anyhow::Result;
use drover_lanes::test_support::{lane_spec, refused_prompt, AfterStart};
use std::path::{Path, PathBuf};

const IMPL: &str = "drv-demo-1-impl";
const NOT_CLOSED: &str = "demo#1: lane drv-demo-1-impl could not be closed yet, trying again";
const NO_WORK: &str = "demo#1: lane drv-demo-1-impl got no work, closed";

type Change<'a> = &'a (dyn Fn(&Path) -> Result<()> + Sync);

impl Bench {
    fn two_issues(change: impl FnOnce(&mut RepoConfig)) -> Result<Self> {
        let mut cfg = RepoConfig {
            max_in_flight: 1,
            ..RepoConfig::default()
        };
        change(&mut cfg);
        let dir = ScratchDir::new("unused")?;
        let bench = Self::on(Store::open(&dir.join("drover.db"))?, dir, cfg)?;
        bench.add("Print rows")?;
        Ok(bench)
    }

    fn path(&self) -> PathBuf {
        self.dir.join("drover.db")
    }

    fn drive_then(&self, after_start: Hook<'_>) -> Result<Vec<String>> {
        self.drive_in(IDLE, after_start)
    }

    fn drive_in(&self, folder: Hook<'_>, after_start: Hook<'_>) -> Result<Vec<String>> {
        let lanes = AfterStart::new(self.lanes.clone(), after_start);
        Ok(self.turn(&lanes, folder, &mut DriveTurn::default(), None)?.actions)
    }

    #[track_caller]
    fn idle_drive_tells(&self, wanted: &[&str]) -> Result<()> {
        tells(&self.drive_then(IDLE)?, wanted);
        Ok(())
    }

    fn drive_counted(&self, after_start: Hook<'_>) -> Result<(HeavySlots, DriveTurn, bool)> {
        let lanes = AfterStart::new(self.lanes.clone(), after_start);
        let (mut slots, mut turn) = (self.slots()?, DriveTurn::default());
        let done = self.turn(&lanes, IDLE, &mut turn, Some(&mut slots));
        Ok((slots, turn, done.is_ok()))
    }

    fn names(&self) -> Result<Vec<String>> {
        Ok(self.lanes.list_lanes(None)?.into_iter().map(|l| l.name).collect())
    }
}

fn refused() -> Result<()> {
    refused_prompt("agent did not start", "busy")
}

fn claimed(path: &Path) -> Result<()> {
    claim(&Store::open(path)?)
}

fn dequeued(path: &Path) -> Result<()> {
    Store::open(path)?.queue_remove("demo", 1, "t").map(drop)
}

#[test]
fn issue_148_a_lane_without_a_prompt_that_shed_cannot_close_is_closed_by_a_later_drive() -> Result<()> {
    for end in ["running", "killed", "gone"] {
        let bench = Bench::two_issues(|_| {})?;
        bench.shed_closes(false)?;
        let err = bench.drive_then(&refused).err().map_or_default(|e| format!("{e:#}"));
        assert!(err.contains("agent did not start"), "{err}");
        if end == "killed" {
            bench.lanes.finish_lane(IMPL, 1, "")?;
        }
        for _ in 0..2 {
            let held = bench.entry()?;
            assert_eq!((held.stage, held.lane.as_deref()), (IssueStage::Impl, Some(IMPL)));
            bench.idle_drive_tells(&[NOT_CLOSED])?;
            assert_eq!(bench.names()?, [IMPL], "the other issue waits for the slot");
        }
        assert_eq!(bench.count("lane-unclosed")?, 1);

        if end == "gone" {
            bench.lanes.with_state(|s| s.lanes.clear())?;
        } else {
            bench.shed_closes(true)?;
        }
        bench.idle_drive_tells(&[NO_WORK, "spawned impl lane"])?;
        let now = bench.entry()?;
        assert_eq!((now.lane.as_deref(), now.stopping()), (Some(IMPL), None), "{end}");
        assert_eq!((now.workflow.impl_attempts, bench.asks()?), (0, 0), "{end}");
        assert_eq!(bench.names()?, [IMPL], "{end}");
    }
    Ok(())
}

#[test]
fn issue_148_a_lane_whose_issue_was_claimed_as_it_started_is_closed_later() -> Result<()> {
    let bench = Bench::two_issues(|_| {})?;
    let path = bench.path();
    bench.shed_closes(false)?;
    bench.drive_then(&|| claimed(&path))?;
    let held = bench.entry()?;
    assert_eq!((held.stage, held.lane.as_deref()), (IssueStage::Queued, Some(IMPL)));
    bench.shed_closes(true)?;
    bench.idle_drive_tells(&[NO_WORK])?;
    let now = bench.entry()?;
    assert_eq!(
        (now.stage, now.lane, now.claimed_by.as_deref()),
        (IssueStage::Queued, None, Some("alice"))
    );
    assert!(!bench.names()?.contains(&IMPL.to_string()));
    Ok(())
}

#[test]
fn issue_148_a_lane_that_could_not_be_closed_holds_its_slot_and_serial_lock_in_the_same_drive() -> Result<()> {
    let cases: [(&str, Change<'_>, bool); 3] = [
        ("prompt", &|_| refused(), false),
        ("dequeued", &dequeued, true),
        ("claimed", &claimed, true),
    ];
    for (case, change, goes_on) in cases {
        let bench = Bench::two_issues(|c| {
            c.heavy = true;
            c.serial = vec!["device".into()];
            c.max_in_flight = 3;
        })?;
        let path = bench.path();
        bench.shed_closes(false)?;
        let (slots, turn, ok) = bench.drive_counted(&|| change(&path))?;
        assert_eq!(ok, goes_on, "{case}");
        assert_eq!((slots.active, slots.free(), turn.spawned), (1, false, true), "{case}");
        let holders: Vec<_> = slots.holders.iter().map(|h| h.lane.as_str()).collect();
        assert_eq!(holders, [IMPL], "{case}");
        assert_eq!(bench.names()?, [IMPL], "{case}: the other issue waits for the slot");
    }
    Ok(())
}

#[test]
fn issue_148_a_kept_lane_that_is_closed_gives_its_slot_to_the_next_build_of_the_same_drive() -> Result<()> {
    let bench = Bench::two_issues(|c| c.heavy = true)?;
    let path = bench.path();
    bench.shed_closes(false)?;
    bench.drive_counted(&|| dequeued(&path))?;
    assert_eq!(bench.names()?, [IMPL]);
    bench.shed_closes(true)?;
    let (slots, _, ok) = bench.drive_counted(IDLE)?;
    let next = "drv-demo-2-impl";
    let holders: Vec<_> = slots.holders.iter().map(|h| h.lane.as_str()).collect();
    assert_eq!((ok, slots.active, holders), (true, 1, vec![next]));
    assert_eq!(bench.names()?, [next]);
    Ok(())
}

#[test]
fn issue_148_a_claim_during_a_respawn_ends_the_interrupted_fix() -> Result<()> {
    for (case, starts) in [("before", 0), ("after", 1)] {
        let bench = Bench::two_issues(|_| {})?;
        let path = bench.path();
        bench.store.queue_remove("demo", 2, "t")?;
        let pr = bench
            .host
            .create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
        bench.change_entry(|entry| {
            entry.stage = IssueStage::Fix;
            entry.pr_number = Some(pr.number);
            entry.workflow.pr_head_branch = Some(pr.head_branch.clone());
            entry.head_sha = Some(pr.head_sha.clone());
            entry.start_round(1, &pr.head_sha, "review failed");
            entry.interrupt_fix();
        })?;
        let take_over = |at: &str| {
            if at == case {
                let store = Store::open(&path)?;
                claim(&store)?;
                store.queue_unclaim_with_event("demo", 1, None, true, false, "t")?;
            }
            Ok(())
        };
        bench.drive_in(&|| take_over("before"), &|| take_over("after"))?;
        let now = bench.entry()?;
        assert_eq!((now.lane, now.workflow.review_rounds.fix), (None, None), "{case}");
        assert_eq!((bench.spawned()?, bench.names()?.len()), (starts, 0), "{case}");
        assert_eq!(bench.count("spawn-fix")?, 0, "{case}");
    }
    Ok(())
}

#[test]
fn issue_148_a_lane_whose_issue_was_dequeued_as_it_started_is_closed_later() -> Result<()> {
    for (case, queued_again, alone, lost) in [
        ("other-issue", false, false, false),
        ("empty-queue", false, true, false),
        ("gone", false, true, true),
        ("queued-again", true, false, false),
    ] {
        let bench = Bench::two_issues(|_| {})?;
        let path = bench.path();
        if alone {
            bench.store.queue_remove("demo", 2, "t")?;
        }
        bench.shed_closes(false)?;
        bench.drive_then(&|| dequeued(&path))?;
        assert_eq!(bench.names()?, [IMPL], "{case}: it counts toward max_in_flight at once");
        assert!(bench.store.queue_get("demo", 1)?.is_none(), "{case}");
        assert_eq!(bench.count("lane-unclosed")?, 1, "{case}");
        if queued_again {
            bench.store.queue_add("demo", 1, None, None, "t")?;
        }
        for _ in 0..2 {
            bench.idle_drive_tells(&[NOT_CLOSED])?;
            assert_eq!(bench.names()?, [IMPL], "{case}: nothing starts beside it");
        }
        bench.shed_closes(true)?;
        if lost {
            bench.lanes.with_state(|s| s.lanes.clear())?;
        }
        if queued_again {
            bench.idle_drive_tells(&[NO_WORK])?;
            assert_eq!(bench.entry()?.stopping(), None, "{case}");
        } else {
            bench.idle_drive_tells(&["demo#1: closed lane drv-demo-1-impl"])?;
            assert!(bench.store.queue_get("demo", 1)?.is_none(), "{case}: not resurrected");
            assert!(!bench.names()?.contains(&IMPL.to_string()), "{case}");
        }
        let next = usize::from(!alone);
        assert_eq!(bench.names()?.len(), next, "{case}: the next lane starts");
        assert_eq!(bench.store.unused_lanes("demo")?, [], "{case}");
    }
    Ok(())
}

#[test]
fn issue_148_captures_an_unused_verify_lane_wrote_after_the_failed_close_are_cleared() -> Result<()> {
    let name = "drv-demo-1-verify";
    for dequeued in [false, true] {
        for listed in [true, false] {
            let case = format!("dequeued={dequeued} listed={listed}");
            let bench = Bench::two_issues(|_| {})?;
            let cwd = bench.dir.join("lane");
            let hars = crate::har::resolve_verify_har_dir(&cwd);
            std::fs::create_dir_all(&hars)?;
            let capture = hars.join("late.har");
            let lane = UnusedLane {
                name,
                cwd: cwd.display().to_string(),
                claimed: IssueStage::Verify,
                back_to: (IssueStage::Queued, None),
                note: "busy".into(),
            };
            bench.store.queue_track_unused("demo", 1, lane, "t")?;
            if dequeued {
                bench.store.queue_remove("demo", 1, "t")?;
            }
            let mut spec = lane_spec(name, "verify", "claude");
            spec.cwd.clone_from(&cwd);
            bench.lanes.spawn_lane(&spec)?;
            bench.shed_closes(false)?;
            bench.drive_then(IDLE)?;
            std::fs::write(&capture, "{}")?;
            bench.shed_closes(true)?;
            if !listed {
                bench.lanes.with_state(|s| s.lanes.clear())?;
            }
            bench.drive_then(IDLE)?;
            assert!(!bench.names()?.contains(&name.to_string()), "{case}");
            assert!(!capture.exists(), "{case}");
        }
    }
    Ok(())
}

#[test]
fn issue_148_a_stop_that_could_not_be_saved_leaves_the_lane_running() -> Result<()> {
    let bench = Bench::two_issues(|_| {})?;
    let path = bench.path();
    bench.drive_then(IDLE)?;
    silent_after_a_nudge(&bench.store, IMPL, || bench.drive_then(IDLE))?;
    bench.lanes.on_next_list(move || claimed(&path))?;
    bench.idle_drive_tells(&["lane drv-demo-1-impl not closed"])?;
    assert_eq!(bench.names()?, [IMPL]);
    let held = bench.entry()?;
    assert_eq!((held.lane.as_deref(), held.stopping()), (Some(IMPL), None));

    bench.idle_drive_tells(&["on a claimed issue, closed"])?;
    assert!(!bench.names()?.contains(&IMPL.to_string()));
    assert_eq!(bench.entry()?.claimed_by.as_deref(), Some("alice"));
    Ok(())
}

#[test]
fn issue_148_a_stop_does_not_give_an_issue_a_lane_back_that_it_lost_meanwhile() -> Result<()> {
    let bench = Bench::two_issues(|_| {})?;
    let path = bench.path();
    bench.drive_then(IDLE)?;
    at_its_limit(&bench.lanes, IMPL)?;
    bench
        .lanes
        .on_next_list(move || Store::open(&path)?.queue_stop_lane(IMPL, "owner").map(drop))?;
    bench.idle_drive_tells(&["lane drv-demo-1-impl not closed"])?;
    let held = bench.entry()?;
    assert_eq!((held.stage, held.lane.as_deref()), (IssueStage::Parked, None));
    Ok(())
}
