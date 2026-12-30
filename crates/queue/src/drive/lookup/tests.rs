use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::checks::ERROR_WAIT;
use crate::drive::{DriveReport, DriveTurn};
use crate::heavy::{HeavyHolder, HeavySlots, HEAVY_WAIT};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{CheckState, EventRecord, FailedInput, IssueStage, QueueEntry};
use crate::schedule::DriveBudget;
use crate::scratch::ScratchDir;
use crate::shed::{FakeLaneRunner, LaneRunner};
use crate::test_support::drive_turn;
use anyhow::{anyhow, Result};
use std::path::PathBuf;

const FIX: &str = "drv-demo-1-fix";

pub(crate) type Hook<'a> = &'a (dyn Fn() -> Result<()> + Sync);
pub(crate) const IDLE: Hook<'static> = &|| Ok(());

pub(crate) struct NoCheckout<'a>(pub(crate) Hook<'a>);

impl crate::drive::WorktreeManager for NoCheckout<'_> {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
        (self.0)().map(|()| PathBuf::from("/tmp/drv-no-checkout"))
    }
    drover_checks::checks_pass!();
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(PathBuf::from("/tmp/drv-no-checkout"))
    }
}

pub(crate) struct Bench {
    pub(crate) store: Store,
    pub(crate) host: FakeHost,
    pub(crate) lanes: FakeLaneRunner,
    all: Config,
    pub(crate) dir: ScratchDir,
    head: String,
}

impl Bench {
    fn new(change: impl FnOnce(&mut RepoConfig)) -> Result<Self> {
        let mut cfg = RepoConfig {
            check_cmd: Some("true".into()),
            heavy: true,
            serial: vec!["device".into()],
            ..RepoConfig::default()
        };
        change(&mut cfg);
        let mut bench = Self::on(Store::open_memory()?, ScratchDir::new("bench")?, cfg)?;
        let pr = bench
            .host
            .create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
        bench.head = pr.head_sha;
        Ok(bench)
    }

    pub(crate) fn on(store: Store, dir: ScratchDir, cfg: RepoConfig) -> Result<Self> {
        let mut all = Config {
            max_heavy_in_flight: Some(1),
            max_heavy_checks: Some(0),
            ..Config::default()
        };
        all.repo.insert("demo".into(), cfg);
        let bench = Self {
            store,
            host: FakeHost::new(),
            lanes: FakeLaneRunner::new(),
            all,
            dir,
            head: String::new(),
        };
        bench.add("Parse rows")?;
        Ok(bench)
    }

    pub(crate) fn add(&self, title: &str) -> Result<u64> {
        let issue = self.host.create_issue(title, "AC", &[])?.number;
        self.store.queue_add("demo", issue, None, None, "t")?;
        Ok(issue)
    }

    pub(crate) fn slots(&self) -> Result<HeavySlots> {
        Ok(HeavySlots::from_lanes(&self.all, &self.lanes.list_lanes(None)?))
    }

    pub(crate) fn turn(
        &self,
        lanes: &dyn LaneRunner,
        folder: Hook<'_>,
        turn: &mut DriveTurn,
        mut slots: Option<&mut HeavySlots>,
    ) -> Result<DriveReport> {
        let cfg = self.all.repo("demo")?;
        for _ in 0..6 {
            let report = drive_turn(
                cfg,
                &self.store,
                &self.host,
                lanes,
                &NoCheckout(folder),
                turn,
                slots.as_deref_mut(),
            )?;
            if let Some(report) = report {
                return Ok(report);
            }
        }
        Err(anyhow!("the drive did not end"))
    }

    fn drive_with(&self, slots: &mut HeavySlots) -> Result<Vec<String>> {
        let turn = &mut DriveTurn::default();
        Ok(self.turn(&self.lanes, IDLE, turn, Some(slots))?.actions)
    }

    fn drive(&self) -> Result<Vec<String>> {
        self.drive_with(&mut self.slots()?)
    }

    #[track_caller]
    fn drive_tells(&self, wanted: &[&str]) -> Result<()> {
        tells(&self.drive()?, wanted);
        Ok(())
    }

    pub(crate) fn entry(&self) -> Result<QueueEntry> {
        self.store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("no entry"))
    }

    pub(crate) fn change_entry(&self, change: impl FnOnce(&mut QueueEntry)) -> Result<()> {
        let mut entry = self.entry()?;
        change(&mut entry);
        self.store.queue_upsert(&entry)
    }

    pub(crate) fn count(&self, kind: &str) -> Result<usize> {
        Ok(self.store.events_of_kinds("demo", &[kind])?.len())
    }

    pub(crate) fn asks(&self) -> Result<usize> {
        Ok(self.store.list_asks(Some("demo"), true)?.len())
    }

    pub(crate) fn spawned(&self) -> Result<usize> {
        self.lanes.with_state(|s| s.spawned.len())
    }

    pub(crate) fn shed_closes(&self, works: bool) -> Result<()> {
        self.lanes.with_state(|s| s.fail_close = !works)
    }

    fn fixing(&self) -> Result<()> {
        self.checks_are(CheckState::Fail)?;
        self.drive_tells(&[ROUND_ONE])
    }

    fn silent_after_a_nudge(&self) -> Result<()> {
        silent_after_a_nudge(&self.store, FIX, || self.drive())
    }

    fn drive_while_another_repo_builds(&self) -> Result<Vec<String>> {
        let mut full = self.slots()?;
        full.take(HeavyHolder {
            repo: "big".into(),
            issue: Some(9),
            lane: "drv-big-9-impl".into(),
            role: "impl".into(),
        });
        self.drive_with(&mut full)
    }

    fn checks_are(&self, state: CheckState) -> Result<()> {
        self.host.with_state(|s| s.checks.insert(self.head.clone(), state))?;
        Ok(())
    }
}

const ROUND_ONE: &str = "spawned fix round 1 (checks failed)";
const NOT_CLOSED: &str = "could not be closed yet";

pub(crate) fn acted(actions: &[String], what: &str) -> bool {
    actions.iter().any(|a| a.contains(what))
}

#[track_caller]
pub(crate) fn tells(actions: &[String], wanted: &[&str]) {
    for what in wanted {
        assert!(acted(actions, what), "{what}: {actions:?}");
    }
}

pub(crate) fn claim(store: &Store) -> Result<()> {
    store
        .queue_claim_with_event("demo", 1, None, None, "alice", None, true, None, "t")
        .map(drop)
}

pub(crate) fn silent_after_a_nudge(store: &Store, lane: &str, drive: impl Fn() -> Result<Vec<String>>) -> Result<()> {
    drive()?;
    store.lane_watch_backdate(lane, 100_000)?;
    tells(&drive()?, &["nudged"]);
    store.lane_watch_backdate(lane, 100_000)
}

pub(crate) fn at_its_limit(lanes: &FakeLaneRunner, name: &str) -> Result<()> {
    let accounts = serde_json::from_value(serde_json::json!([
        {"name": "alice", "state": "signed_in"}, {"name": "bob", "state": "signed_in"}
    ]))?;
    lanes.with_state(|s| {
        s.accounts.insert("claude".into(), accounts);
        if let Some(lane) = s.lanes.get_mut(name) {
            lane.state = "rate-limited".into();
            lane.account = Some("alice".into());
        }
    })
}

#[test]
fn issue_148_a_failed_checks_lookup_is_no_check_result() -> Result<()> {
    for check_cmd in [None, Some("true".to_string())] {
        for heavy in [false, true] {
            let case = format!("{check_cmd:?} heavy={heavy}");
            let bench = Bench::new(|c| {
                c.check_cmd.clone_from(&check_cmd);
                c.heavy = heavy;
            })?;
            bench.host.with_state(|s| s.fail_pr_checks = true)?;
            bench.drive_tells(&["demo#1: PR #2 checks lookup failed, waiting for the next tick: host unavailable"])?;
            let posted = bench.host.with_state(|s| s.checks.len())?;
            assert_eq!((posted, bench.spawned()?), (0, 0), "{case}");
            let held = bench.entry()?;
            assert_eq!(held.stage, IssueStage::Queued, "{case}");
            let waiting = "PR #2 checks lookup failed, waiting for the next tick";
            assert_eq!(held.waiting.as_deref(), Some(waiting), "{case}");

            bench.host.with_state(|s| s.fail_pr_checks = false)?;
            bench.drive_tells(&["checks passed"])?;
        }
    }
    Ok(())
}

#[test]
fn issue_148_a_pr_found_in_this_drive_counts_before_the_next_issue_starts() -> Result<()> {
    for lost in [true, false] {
        let bench = Bench::new(|c| {
            c.max_in_flight = 1;
            c.heavy = false;
        })?;
        bench.change_entry(|e| e.workflow.impl_attempts = 1)?;
        bench.add("Print rows")?;
        bench.host.with_state(|s| {
            s.fail_pr_checks = lost;
            for pr in s.prs.values_mut() {
                pr.draft = !lost;
            }
        })?;
        for _ in 0..2 {
            let actions = bench.drive()?;
            assert_eq!(bench.entry()?.pr_number, Some(2), "lost={lost}: {actions:?}");
            assert_eq!(bench.spawned()?, 0, "lost={lost}: {actions:?}");
        }
    }
    Ok(())
}

#[test]
fn issue_148_a_pr_whose_check_is_put_off_counts_before_a_new_build_starts() -> Result<()> {
    for (cap, builds) in [(1, 0), (2, 1)] {
        let mut bench = Bench::new(|c| {
            c.max_in_flight = cap;
            c.serial = Vec::new();
        })?;
        (bench.all.max_heavy_in_flight, bench.all.max_heavy_checks) = (Some(3), Some(1));
        bench.change_entry(|e| e.workflow.impl_attempts = 1)?;
        bench.add("Print rows")?;
        bench.add("Sort rows")?;
        let actions = bench.drive()?;
        tells(&actions, &["demo#1: PR #2 checks passed"]);
        let started = actions.iter().filter(|a| a.contains("spawned impl lane")).count();
        assert_eq!(started, builds, "cap={cap}: {actions:?}");
    }
    Ok(())
}

#[test]
fn issue_148_a_found_pr_whose_check_waits_for_a_later_pass_counts_once() -> Result<()> {
    for impl_attempts in [0, 1] {
        let bench = Bench::new(|c| c.heavy = false)?;
        bench.change_entry(|e| e.workflow.impl_attempts = impl_attempts)?;
        let mut turn = DriveTurn {
            background: true,
            ..DriveTurn::default()
        };
        let report = bench.turn(&bench.lanes, IDLE, &mut turn, None)?;
        tells(&report.actions, &["queued checks for PR #2"]);
        assert_eq!(report.in_flight, 1, "{impl_attempts}");
    }
    Ok(())
}

#[test]
fn issue_148_a_pr_that_the_drive_does_not_take_up_blocks_no_other_issue() -> Result<()> {
    for blocked in [false, true] {
        let bench = Bench::new(|c| {
            c.max_in_flight = 1;
            c.roles.push("design".into());
            c.role_labels.insert("design".into(), vec!["*".into()]);
        })?;
        let other = bench.add("Print rows")?;
        if blocked {
            bench.store.queue_set_blockers("demo", 1, &[other], "t")?;
        }
        let starts = format!("demo#{}: spawned design lane", if blocked { other } else { 1 });
        bench.drive_tells(&[&starts])?;
        assert_eq!(bench.spawned()?, 1, "blocked={blocked}");
    }
    Ok(())
}

#[test]
fn issue_148_a_stalled_lane_gives_its_slot_back_and_the_same_drive_starts_the_next_one() -> Result<()> {
    let bench = Bench::new(|_| {})?;
    bench.fixing()?;
    bench.silent_after_a_nudge()?;
    let mut slots = bench.slots()?;
    assert!(!slots.free());
    tells(&bench.drive_with(&mut slots)?, &["closed for respawn 1/3", ROUND_ONE]);
    assert_eq!((slots.active, slots.free()), (1, false));
    Ok(())
}

#[test]
fn issue_148_stalls_that_wait_for_a_slot_still_reach_the_respawn_limit_in_one_round() -> Result<()> {
    let bench = Bench::new(|c| c.max_rounds = 2)?;
    bench.fixing()?;
    for respawn in 1..=2 {
        bench.silent_after_a_nudge()?;
        let actions = bench.drive_while_another_repo_builds()?;
        tells(&actions, &[&format!("closed for respawn {respawn}/2")]);
        for _ in 0..2 {
            let held = bench.entry()?;
            assert_eq!((held.lane.as_deref(), held.round), (None, 1));
            assert_eq!(held.waiting.as_deref(), Some(HEAVY_WAIT));
            bench.drive_while_another_repo_builds()?;
        }
        bench.drive_tells(&[ROUND_ONE])?;
    }
    bench.silent_after_a_nudge()?;
    bench.drive_tells(&["stalled after 2 respawn(s), escalated ask"])?;
    let starts = bench.store.events_of_kinds("demo", &["spawn-fix"])?;
    let in_round_one = |e: &EventRecord| {
        e.data.get("round") == Some(&1.into()) && e.data.get("reason") == Some(&"checks failed".into())
    };
    assert!(starts.len() == 3 && starts.iter().all(in_round_one), "{starts:?}");
    Ok(())
}

#[test]
fn issue_148_moving_a_fix_lane_to_another_account_costs_no_round_on_the_last_one() -> Result<()> {
    let bench = Bench::new(|c| c.max_rounds = 1)?;
    bench.fixing()?;
    at_its_limit(&bench.lanes, FIX)?;
    bench.drive_tells(&["to account bob", ROUND_ONE])?;
    assert_eq!((bench.entry()?.round, bench.asks()?), (1, 0));
    Ok(())
}

#[test]
fn issue_148_nothing_is_free_while_shed_cannot_list_the_lanes() -> Result<()> {
    let bench = Bench::new(|_| {})?;
    bench.fixing()?;
    bench.lanes.with_state(|s| s.fail_list = true)?;
    let mut budget = DriveBudget::from_listing(&bench.all, None);
    assert!(!budget.heavy.free() && !budget.heavy.can_run_check());
    assert!(budget.held_serial.contains("device"));
    tells(&bench.drive_with(&mut budget.heavy)?, &["lane listing failed"]);
    let kept = bench.entry()?;
    assert_eq!((kept.stage, kept.lane.as_deref()), (IssueStage::Fix, Some(FIX)));

    let known = DriveBudget::from_listing(&bench.all, Some(&[]));
    assert!(known.heavy.free() && known.held_serial.is_empty());
    Ok(())
}

#[test]
fn issue_148_a_lane_that_shed_could_not_close_keeps_its_slot_and_stays_tracked() -> Result<()> {
    for case in ["stall", "rotation", "finished"] {
        let bench = Bench::new(|c| c.max_in_flight = 2)?;
        bench.fixing()?;
        bench.add("Print rows")?;
        match case {
            "stall" => bench.silent_after_a_nudge()?,
            "finished" => {
                bench.checks_are(CheckState::None)?;
                bench.lanes.finish_lane(FIX, 0, "done")?;
            }
            _ => at_its_limit(&bench.lanes, FIX)?,
        }
        bench.shed_closes(false)?;
        for _ in 0..2 {
            let mut slots = bench.slots()?;
            let held = |slots: &HeavySlots| slots.holders.iter().filter(|h| h.lane == FIX).count();
            assert_eq!(held(&slots), usize::from(case == "stall"), "{case}");
            let before = held(&slots);
            let told = "lane drv-demo-1-fix could not be closed yet, trying again: fake lane close failed";
            tells(&bench.drive_with(&mut slots)?, &[told]);
            assert_eq!(bench.entry()?.lane.as_deref(), Some(FIX), "{case}");
            assert_eq!(held(&slots), before, "{case}");
        }
        assert_eq!(
            (bench.count("spawn-fix")?, bench.count("lane-ended")?),
            (1, 0),
            "{case}"
        );

        bench.shed_closes(true)?;
        bench.drive()?;
        assert_eq!(bench.count("lane-ended")?, 1, "{case}");
    }
    Ok(())
}

#[test]
fn issue_148_a_lane_shed_killed_but_could_not_remove_ends_as_the_stop_it_was() -> Result<()> {
    for (rotated, told) in [(false, "closed for respawn 1/1"), (true, "to account bob")] {
        for (killed, gone) in [(true, false), (true, true), (false, true)] {
            let case = format!("rotated={rotated} killed={killed} gone={gone}");
            let bench = Bench::new(|c| c.max_rounds = 1)?;
            bench.fixing()?;
            if rotated {
                at_its_limit(&bench.lanes, FIX)?;
            } else {
                bench.silent_after_a_nudge()?;
            }
            bench.shed_closes(false)?;
            bench.drive_tells(&[NOT_CLOSED])?;
            if killed {
                bench.lanes.finish_lane(FIX, 1, "killed")?;
                bench.drive_tells(&[NOT_CLOSED])?;
            }
            assert_eq!(bench.count("lane-ended")?, 0, "{case}");

            bench.checks_are(CheckState::None)?;
            bench.lanes.with_state(|s| {
                s.fail_close = gone;
                s.lanes.retain(|_, _| !gone);
            })?;
            let mut slots = bench.slots()?;
            assert!(slots.free(), "{case}");
            tells(&bench.drive_with(&mut slots)?, &[told, ROUND_ONE]);
            assert_eq!((bench.entry()?.stopping(), bench.asks()?), (None, 0), "{case}");
            assert_eq!(bench.count("lane-ended")?, 1, "{case}");
        }
    }
    Ok(())
}

#[test]
fn issue_148_a_stop_at_the_respawn_limit_still_asks_after_shed_only_killed_the_lane() -> Result<()> {
    let bench = Bench::new(|c| c.max_rounds = 1)?;
    bench.fixing()?;
    bench.silent_after_a_nudge()?;
    bench.drive()?;
    bench.silent_after_a_nudge()?;
    bench.shed_closes(false)?;
    bench.drive()?;
    bench.lanes.finish_lane(FIX, 1, "killed")?;
    bench.shed_closes(true)?;
    bench.drive_tells(&["stalled after 1 respawn(s), escalated ask"])?;
    assert_eq!(bench.count("spawn-fix")?, 2);
    Ok(())
}

#[test]
fn issue_148_a_claim_ends_an_interrupted_fix_for_good() -> Result<()> {
    let bench = Bench::new(|_| {})?;
    bench.fixing()?;
    bench.silent_after_a_nudge()?;
    bench.drive_while_another_repo_builds()?;
    let head = bench.head.clone();
    assert_eq!(bench.entry()?.interrupted_fix(&head), Some("checks failed"));

    claim(&bench.store)?;
    bench
        .store
        .queue_unclaim_with_event("demo", 1, None, true, false, "t")?;
    assert_eq!(bench.entry()?.interrupted_fix(&head), None);
    bench.checks_are(CheckState::Pass)?;
    let actions = [bench.drive()?, bench.drive()?].concat();
    tells(&actions, &["spawned review lane"]);
    assert_eq!(bench.count("spawn-fix")?, 1, "{actions:?}");
    Ok(())
}

#[test]
fn issue_148_pending_host_ci_keeps_an_interrupted_fix_that_waits_for_a_slot() -> Result<()> {
    let bench = Bench::new(|c| {
        c.provider = ProviderKind::Github;
        c.slug = "example/demo".into();
        c.max_rounds = 1;
    })?;
    bench.fixing()?;
    bench.silent_after_a_nudge()?;
    for checks in [CheckState::Pending, CheckState::Pending, CheckState::Fail] {
        bench.checks_are(checks)?;
        bench.drive_while_another_repo_builds()?;
        let held = bench.entry()?;
        assert_eq!((held.stage, held.round), (IssueStage::Fix, 1), "{checks:?}");
        assert_eq!((held.lane, held.waiting.as_deref()), (None, Some(HEAVY_WAIT)));
    }
    bench.drive_tells(&[ROUND_ONE])?;
    assert_eq!(bench.asks()?, 0);
    Ok(())
}

#[test]
fn issue_148_a_failed_lookup_keeps_the_mark_of_a_check_that_has_to_run_again() -> Result<()> {
    for lost in ["checks", "pr"] {
        let bench = Bench::new(|c| c.heavy = false)?;
        let pr = bench.host.get_pr(2)?;
        bench.checks_are(CheckState::Fail)?;
        let error = format!("{ERROR_WAIT}: no disk");
        bench.change_entry(|entry| {
            entry.stage = IssueStage::Checking;
            entry.pr_number = Some(pr.number);
            entry.head_sha = Some(pr.head_sha.clone());
            entry.waiting = Some(error.clone());
            entry.workflow.failed_input = Some(FailedInput {
                pr: pr.number,
                head: pr.head_sha.clone(),
                branch: pr.head_branch.clone(),
                base: pr.base_branch.clone(),
                body_digest: crate::check_runner::digest(&pr.body),
                command_digest: None,
                retried_unchanged: false,
                recheck_due: false,
                refused: Vec::new(),
            });
        })?;
        let fail = |on: bool| {
            bench.host.with_state(|s| {
                s.fail_pr_checks = on && lost == "checks";
                s.prs.insert(pr.number, pr.clone());
                s.prs.retain(|_, _| !on || lost == "checks");
            })
        };
        fail(true)?;
        bench.drive_tells(&["lookup failed, waiting for the next tick"])?;
        assert_eq!(bench.entry()?.waiting, Some(error), "{lost}");

        fail(false)?;
        bench.drive_tells(&["checks passed"])?;
        assert_eq!(bench.count("spawn-fix")?, 0, "{lost}");
    }
    Ok(())
}

#[test]
fn count_in_flight_takes_working_stages_and_open_prs() {
    let entry = |stage, pr| QueueEntry {
        pr_number: pr,
        ..crate::test_support::sample_entry(12, stage)
    };
    let count = |entries: &[QueueEntry]| {
        let (cfg, mut report) = (RepoConfig::default(), DriveReport::default());
        super::count_in_flight(&cfg, entries, &super::Running::default(), &mut report)
    };
    let (merged, queued) = (entry(IssueStage::Merged, Some(1)), entry(IssueStage::Queued, Some(2)));
    assert_eq!(count(std::slice::from_ref(&queued)), 1);
    assert_eq!(count(std::slice::from_ref(&merged)), 0);
    let (waits, works) = (entry(IssueStage::Queued, None), entry(IssueStage::Impl, None));
    assert_eq!(count(&[merged, queued, waits, works]), 2);
}
