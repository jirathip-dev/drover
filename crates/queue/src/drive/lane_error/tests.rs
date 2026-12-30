use crate::config::RepoConfig;
use crate::db::Store;
use crate::drive::merge_turn::tests::seed_pr;
use crate::host::fake::FakeHost;
use crate::model::{CheckState, EventRecord, IssueStage, LaneError, LaneInfo, LaneStep, QueueEntry, SpikeState};
use crate::shed::{Closed, FakeLaneRunner, LaneRunner, MayRun, SpawnSpec};
use crate::test_support::{drive_demo, sample_entry};
use crate::waiting::{explain, RepoFacts};
use crate::worktree::manager::WorktreeManager;
use crate::worktree::BranchFacts;
use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

mod git;

const GONE: &str = "sending prompt to shed lane: NO_SUCH_TERMINAL";

#[derive(Default)]
struct Rig {
    fails: Mutex<Option<(LaneStep, String)>>,
    tried: Mutex<usize>,
    no_clear_answer: bool,
    branch_unread: bool,
    lanes: FakeLaneRunner,
    closes_in: Option<PathBuf>,
}

impl Rig {
    fn failing(step: LaneStep) -> Self {
        let rig = Self::default();
        rig.fail(Some((step, GONE)));
        rig
    }

    fn fail(&self, with: Option<(LaneStep, &str)>) {
        *self.fails.lock().unwrap_or_else(PoisonError::into_inner) = with.map(|(step, why)| (step, why.into()));
    }

    fn step(&self, step: LaneStep, issue: u64) -> Result<()> {
        let fails = self.fails.lock().unwrap_or_else(PoisonError::into_inner);
        match fails.as_ref().filter(|(at, _)| *at == step && issue == 1) {
            Some((_, why)) => {
                *self.tried.lock().unwrap_or_else(PoisonError::into_inner) += 1;
                let err = anyhow!("{why}");
                Err(if self.no_clear_answer { err.context(MayRun) } else { err })
            }
            None => Ok(()),
        }
    }

    fn tried(&self) -> usize {
        *self.tried.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl WorktreeManager for Rig {
    fn prepare(&self, _: &str, _: &RepoConfig, issue: u64, _: &str) -> Result<PathBuf> {
        if !self.branch_unread {
            self.step(LaneStep::Worktree, issue)?;
        }
        Ok(std::env::temp_dir().join(format!("drv-lane-error-{issue}")))
    }
    fn checked_out_branch(&self, _: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
        if self.branch_unread && cwd.ends_with("drv-lane-error-1") {
            self.step(LaneStep::Worktree, 1)?;
        }
        Ok(None)
    }
    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ran".into()))
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(std::env::temp_dir())
    }
    fn branch_facts(&self, _: &str, _: &RepoConfig, heads: &[String]) -> Result<HashMap<String, BranchFacts>> {
        let behind = |head: &String| {
            let facts = BranchFacts {
                behind: true,
                files: vec![],
            };
            (head.clone(), facts)
        };
        Ok(heads.iter().map(behind).collect())
    }
}

impl LaneRunner for Rig {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        if let Some(db) = self.closes_in.as_ref().filter(|_| repo.is_none()) {
            let store = Store::open(db)?;
            let mut closed = entry(&store, 1)?;
            closed.stage = IssueStage::Closed;
            store.queue_upsert(&closed)?;
        }
        self.lanes.list_lanes(repo)
    }
    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        self.step(LaneStep::Lane, spec.issue)?;
        self.lanes.spawn_lane(spec)
    }
    fn spawn_cloud_lane(&self, spec: &SpawnSpec, upstream: &str) -> Result<LaneInfo> {
        self.lanes.spawn_cloud_lane(spec, upstream)
    }
    fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
        self.lanes.read_lane(name, lines)
    }
    fn close_lane(&self, name: &str) -> Result<Closed> {
        self.lanes.close_lane(name)
    }
    fn send_lane(&self, name: &str, text: &crate::cloud::Cleared<'_>) -> Result<()> {
        self.lanes.send_lane(name, text)
    }
}

fn cfg() -> RepoConfig {
    RepoConfig {
        update_before_review: false,
        serialize_overlaps: false,
        max_in_flight: 99,
        check_cmd: Some("gate".into()),
        ..RepoConfig::default()
    }
}

fn entry(store: &Store, issue: u64) -> Result<QueueEntry> {
    store
        .queue_get("demo", issue)?
        .ok_or_else(|| anyhow!("#{issue} is not queued"))
}

fn errors(store: &Store) -> Result<Vec<EventRecord>> {
    store.events_of_kinds("demo", &["drive-error"])
}

fn add_pr(store: &Store, host: &FakeHost, issue: u64, checks: CheckState, verdict: Option<&str>) -> Result<()> {
    seed_pr(store, host, issue, &format!("{issue:040x}"), checks, verdict)
}

pub(in crate::drive) fn end_pause(store: &Store, issue: u64) -> Result<()> {
    let mut entry = entry(store, issue)?;
    assert!(!entry.workflow.lane_errors.is_empty(), "no pause");
    for failed in entry.workflow.lane_errors.values_mut() {
        failed.retry_at = 0;
    }
    store.queue_upsert(&entry)
}

fn failed(entry: &QueueEntry, step: LaneStep) -> Result<LaneError> {
    let failed = entry.workflow.lane_errors.get(&step).cloned();
    failed.ok_or_else(|| anyhow!("no error of {step:?}"))
}

#[test]
fn issue_360_a_failed_worktree_or_lane_holds_only_its_own_issue() -> Result<()> {
    type Seed = fn(&Store, &FakeHost) -> Result<()>;
    let seeds: [(&str, Seed); 5] = [
        ("impl", |s, _| s.queue_add("demo", 1, None, None, "t").map(drop)),
        ("spike", |s, _| {
            let spike = SpikeState {
                branch: "wip/spike-1".into(),
                timebox_secs: 60,
                ..SpikeState::default()
            };
            s.queue_add_spike("demo", 1, None, None, spike, "t").map(drop)
        }),
        ("review", |s, h| add_pr(s, h, 1, CheckState::Pass, None)),
        ("fix", |s, h| add_pr(s, h, 1, CheckState::Fail, None)),
        ("rebase", |s, h| {
            h.with_state(|s| s.fail_merge = Some("conflict".into()))?;
            add_pr(s, h, 1, CheckState::Pass, Some("PASS"))
        }),
    ];
    for (role, seed) in seeds {
        for step in [LaneStep::Worktree, LaneStep::Lane] {
            let (store, host, rig) = (Store::open_memory()?, FakeHost::new(), Rig::failing(step));
            seed(&store, &host)?;
            store.queue_add("demo", 2, None, None, "t")?;
            let before = entry(&store, 1)?.stage;
            let report = drive_demo(&cfg(), &store, &host, &rig, &rig)?;
            assert!(report.lane_failed, "{role} {step:?}");
            assert_eq!(entry(&store, 2)?.stage, IssueStage::Impl, "{role} {step:?}");

            let held = entry(&store, 1)?;
            assert_eq!((held.stage, &held.lane), (before, &None), "{role} {step:?}");
            assert!(held.waiting.is_some_and(|w| w.contains(GONE)), "{role} {step:?}");
            let told = errors(&store)?;
            let named: Vec<_> = told.iter().map(|e| (e.issue, e.data["error"].as_str())).collect();
            assert_eq!(named, [(Some(1), Some(GONE))], "{role} {step:?}");

            drive_demo(&cfg(), &store, &host, &rig, &rig)?;
            assert_eq!((rig.tried(), errors(&store)?.len()), (1, 1), "{role} {step:?}");
            end_pause(&store, 1)?;
            drive_demo(&cfg(), &store, &host, &rig, &rig)?;
            assert_eq!((rig.tried(), errors(&store)?.len()), (2, 1), "{role} {step:?}");
            assert!(store.events_of_kinds("demo", &["merge-failed"])?.len() < 2, "{role}");
        }
    }
    Ok(())
}

#[test]
fn bug_361_a_checkout_whose_branch_cannot_be_read_holds_only_its_own_issue() -> Result<()> {
    let (store, host) = (Store::open_memory()?, FakeHost::new());
    let rig = Rig {
        branch_unread: true,
        ..Rig::failing(LaneStep::Worktree)
    };
    store.queue_add("demo", 1, None, None, "t")?;
    store.queue_add("demo", 2, None, None, "t")?;
    for tries in [1, 2] {
        assert!(drive_demo(&cfg(), &store, &host, &rig, &rig)?.lane_failed);
        assert_eq!(entry(&store, 2)?.stage, IssueStage::Impl);
        let held = entry(&store, 1)?;
        assert_eq!((held.stage, &held.lane), (IssueStage::Queued, &None));
        assert_eq!(failed(&held, LaneStep::Worktree)?.tries, tries);
        assert_eq!((rig.tried(), errors(&store)?.len()), (usize::try_from(tries)?, 1));
        end_pause(&store, 1)?;
    }
    rig.fail(None);
    drive_demo(&cfg(), &store, &host, &rig, &rig)?;
    assert_eq!(entry(&store, 1)?.stage, IssueStage::Impl);
    Ok(())
}

#[test]
fn issue_360_the_same_error_is_told_once_with_a_growing_pause_until_a_lane_starts() -> Result<()> {
    for step in [LaneStep::Worktree, LaneStep::Lane] {
        let (store, host, rig) = (Store::open_memory()?, FakeHost::new(), Rig::failing(step));
        store.queue_add("demo", 1, None, None, "t")?;
        let mut pauses = Vec::new();
        for _ in 0..3 {
            drive_demo(&cfg(), &store, &host, &rig, &rig)?;
            let held = entry(&store, 1)?;
            let failed = failed(&held, step)?;
            assert_eq!(failed.retry_at - held.updated_at, failed.pause_secs);
            pauses.push(failed.pause_secs);
            end_pause(&store, 1)?;
        }
        assert_eq!(pauses, [30, 60, 120]);
        assert_eq!(errors(&store)?.len(), 1);

        rig.fail(Some((step, "no space left")));
        drive_demo(&cfg(), &store, &host, &rig, &rig)?;
        let held = entry(&store, 1)?;
        assert!(held.waiting.is_some_and(|w| w.contains("no space left")));
        assert_eq!(errors(&store)?.len(), 1, "one event for a row of failures");
        end_pause(&store, 1)?;

        rig.fail(None);
        let report = drive_demo(&cfg(), &store, &host, &rig, &rig)?;
        let started = entry(&store, 1)?;
        assert_eq!((started.stage, started.waiting), (IssueStage::Impl, None));
        assert_eq!((started.workflow.lane_errors.len(), report.lane_failed), (0, false));
    }
    Ok(())
}

#[test]
fn issue_360_a_pause_is_named_also_when_another_step_wrote_the_last_wait() -> Result<()> {
    let (store, host, rig) = (Store::open_memory()?, FakeHost::new(), Rig::failing(LaneStep::Lane));
    store.queue_add("demo", 1, None, None, "t")?;
    drive_demo(&cfg(), &store, &host, &rig, &rig)?;
    let mut held = entry(&store, 1)?;
    let note = held.waiting.replace("something else".into());
    let entries = [held.clone()];
    let facts = RepoFacts {
        repo: "demo",
        entries: &entries,
        ..RepoFacts::default()
    };
    let row = explain(&held, &facts).ok_or_else(|| anyhow!("no row"))?;
    assert!(note.is_some());
    assert_eq!(Some(row.why), note);
    Ok(())
}

#[test]
fn issue_360_a_check_that_cannot_prepare_its_checkout_pauses_too() -> Result<()> {
    let (store, host, rig) = (Store::open_memory()?, FakeHost::new(), Rig::failing(LaneStep::Worktree));
    for issue in [1, 2] {
        add_pr(&store, &host, issue, CheckState::None, None)?;
    }
    for _ in 0..2 {
        drive_demo(&cfg(), &store, &host, &rig, &rig)?;
    }
    assert_eq!((rig.tried(), errors(&store)?.len()), (1, 1));
    assert_eq!(entry(&store, 2)?.stage, IssueStage::Review);
    rig.fail(None);
    end_pause(&store, 1)?;
    drive_demo(&cfg(), &store, &host, &rig, &rig)?;
    assert!(entry(&store, 1)?.workflow.lane_errors.is_empty());
    Ok(())
}

#[test]
fn issue_360_an_update_that_cannot_prepare_its_checkout_pauses_too() -> Result<()> {
    let (store, host, rig) = (Store::open_memory()?, FakeHost::new(), Rig::failing(LaneStep::Worktree));
    let cfg = RepoConfig {
        update_before_review: true,
        ..cfg()
    };
    add_pr(&store, &host, 1, CheckState::Pass, None)?;
    for tried in [1, 1, 2] {
        if tried == 2 {
            end_pause(&store, 1)?;
        }
        assert!(drive_demo(&cfg, &store, &host, &rig, &rig)?.lane_failed);
        assert_eq!((rig.tried(), errors(&store)?.len()), (tried, 1));
        let held = entry(&store, 1)?;
        assert!(held.waiting.is_some_and(|w| w.contains(GONE)));
    }
    assert_eq!(store.events_of_kinds("demo", &["update-failed", "update-noop"])?, []);

    rig.fail(None);
    end_pause(&store, 1)?;
    assert!(!drive_demo(&cfg, &store, &host, &rig, &rig)?.lane_failed);
    let ready = entry(&store, 1)?;
    assert!(ready.workflow.lane_errors.is_empty());
    assert!(!ready.waiting.is_some_and(|w| w.contains(GONE)), "the old text is gone");
    assert_eq!(store.events_of_kinds("demo", &["update-noop"])?.len(), 1);
    Ok(())
}

#[test]
fn issue_360_the_alert_stays_while_a_full_cap_holds_the_failed_issue() -> Result<()> {
    let (store, host, rig) = (Store::open_memory()?, FakeHost::new(), Rig::failing(LaneStep::Lane));
    let cfg = RepoConfig {
        max_in_flight: 1,
        ..cfg()
    };
    for issue in [1, 2] {
        store.queue_add("demo", issue, None, None, "t")?;
    }
    let failed = || drive_demo(&cfg, &store, &host, &rig, &rig).map(|r| r.lane_failed);
    assert!(failed()?);
    assert_eq!(entry(&store, 2)?.stage, IssueStage::Impl);
    assert!(failed()?, "paused behind a full cap");
    assert_eq!(rig.tried(), 1);

    let held = entry(&store, 1)?;
    for stage in [IssueStage::Parked, IssueStage::WaitingAsk, IssueStage::Closed] {
        store.queue_upsert(&QueueEntry { stage, ..held.clone() })?;
        assert!(!failed()?, "{stage:?}");
    }
    store.queue_upsert(&held)?;
    assert!(failed()?);
    let ask = store.create_ask("demo", Some(1), "question", "Which one?", &[], "t")?;
    assert!(!failed()?, "the owner's turn");
    store.answer_ask(&ask.id, "this one", "t")?;
    assert!(failed()?);
    store.queue_claim_with_event("demo", 1, None, None, "someone", None, true, None, "t")?;
    assert!(!failed()?, "claimed");
    Ok(())
}

#[test]
fn issue_360_only_a_start_without_a_clear_answer_keeps_its_places_for_the_pass() -> Result<()> {
    for no_clear_answer in [false, true] {
        let (store, host) = (Store::open_memory()?, FakeHost::new());
        let rig = Rig {
            no_clear_answer,
            ..Rig::failing(LaneStep::Lane)
        };
        let cfg = RepoConfig {
            max_in_flight: 1,
            ..cfg()
        };
        for issue in [1, 2] {
            store.queue_add("demo", issue, None, None, "t")?;
        }
        let wanted = if no_clear_answer {
            IssueStage::Queued
        } else {
            IssueStage::Impl
        };
        drive_demo(&cfg, &store, &host, &rig, &rig)?;
        assert_eq!(entry(&store, 2)?.stage, wanted, "{no_clear_answer}");
        assert_eq!(errors(&store)?.len(), 1);
        drive_demo(&cfg, &store, &host, &rig, &rig)?;
        assert_eq!(
            entry(&store, 2)?.stage,
            IssueStage::Impl,
            "the next pass counts from the list"
        );
    }
    Ok(())
}

#[test]
fn issue_360_a_pr_found_in_the_pass_counts_for_the_cap_also_when_its_checkout_fails() -> Result<()> {
    let (store, host, rig) = (Store::open_memory()?, FakeHost::new(), Rig::failing(LaneStep::Worktree));
    let cfg = RepoConfig {
        max_in_flight: 1,
        ..cfg()
    };
    add_pr(&store, &host, 1, CheckState::None, None)?;
    store.queue_upsert(&sample_entry(1, IssueStage::Queued))?;
    store.queue_add("demo", 2, None, None, "t")?;
    let report = drive_demo(&cfg, &store, &host, &rig, &rig)?;
    let held = entry(&store, 1)?;
    assert_eq!((rig.tried(), report.in_flight), (1, 1));
    assert!(failed(&held, LaneStep::Worktree).is_ok());
    assert_eq!(entry(&store, 2)?.stage, IssueStage::Queued);
    Ok(())
}

#[test]
fn issue_360_a_paused_issue_with_a_ready_pr_still_lands() -> Result<()> {
    let (store, host, rig) = (Store::open_memory()?, FakeHost::new(), Rig::default());
    add_pr(&store, &host, 1, CheckState::Pass, Some("PASS"))?;
    let mut ready = entry(&store, 1)?;
    let paused = LaneError {
        error: GONE.into(),
        tries: 1,
        pause_secs: 300,
        retry_at: Store::now_ts() + 300,
    };
    ready.workflow.lane_errors.insert(LaneStep::Lane, paused);
    store.queue_upsert(&ready)?;
    drive_demo(&cfg(), &store, &host, &rig, &rig)?;
    assert_eq!(entry(&store, 1)?.stage, IssueStage::Merged);
    Ok(())
}
