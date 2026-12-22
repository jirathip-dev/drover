//! Cross-repo heavy build slots shared by `heavy = true` repos (#24).

mod backlog;
mod commands;

use super::{finish, sample_entry};

use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::WorktreeManager;
use crate::heavy::HEAVY_WAIT;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{IssueStage, QueueEntry, StatusSnapshot};
use crate::service::DroverService;
use crate::shed::{FakeLaneRunner, LaneRunner};
use crate::worktree::BranchFacts;
use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Worktree manager with scripted per-head [`BranchFacts`] for heavy-repo fast-path and overlap tests.
#[derive(Default)]
struct HeavyWorktree {
    facts: Mutex<HashMap<String, BranchFacts>>,
}

impl HeavyWorktree {
    fn set_files(&self, head: &str, files: &[&str]) -> Result<()> {
        let mut map = self.facts.lock().map_err(|_| anyhow!("poisoned"))?;
        map.insert(
            head.to_string(),
            BranchFacts {
                behind: false,
                files: files.iter().map(|s| (*s).to_string()).collect(),
            },
        );
        Ok(())
    }
}

impl WorktreeManager for HeavyWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-heavy-test-issue-{issue}")))
    }

    fn run_checks(&self, _cwd: &Path, _check_cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-heavy-test-job-{job}")))
    }

    fn branch_facts(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        heads: &[String],
    ) -> Result<HashMap<String, BranchFacts>> {
        let map = self.facts.lock().map_err(|_| anyhow!("poisoned"))?;
        Ok(heads
            .iter()
            .filter_map(|h| map.get(h).map(|f| (h.clone(), f.clone())))
            .collect())
    }
}

/// Repos `app` and `big` (heavy) and `web` (not heavy), each on its own fake host with issue #1 queued.
struct Fleet {
    svc: Arc<DroverService>,
    hosts: BTreeMap<String, FakeHost>,
    lanes: Arc<FakeLaneRunner>,
    worktrees: Arc<HeavyWorktree>,
}

impl Fleet {
    fn new(max_heavy_in_flight: usize) -> Result<Self> {
        Self::with_repo_cap(max_heavy_in_flight, 4)
    }

    fn with_repo_cap(max_heavy_in_flight: usize, max_in_flight: usize) -> Result<Self> {
        Self::build(max_heavy_in_flight, None, max_in_flight, Some("cargo test"))
    }

    fn build(
        max_heavy_in_flight: usize,
        max_heavy_checks: Option<usize>,
        max_in_flight: usize,
        check_cmd: Option<&str>,
    ) -> Result<Self> {
        Self::build_custom(max_heavy_in_flight, max_heavy_checks, max_in_flight, check_cmd, |_| {})
    }

    fn build_custom(
        max_heavy_in_flight: usize,
        max_heavy_checks: Option<usize>,
        max_in_flight: usize,
        check_cmd: Option<&str>,
        tweak_repo: impl Fn(&mut RepoConfig),
    ) -> Result<Self> {
        let mut repo = BTreeMap::new();
        for (name, heavy) in [("app", true), ("big", true), ("web", false)] {
            let mut rcfg = RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: name.into(),
                check_cmd: check_cmd.map(Into::into),
                heavy,
                max_rounds: 7,
                max_in_flight,
                ..RepoConfig::default()
            };
            tweak_repo(&mut rcfg);
            repo.insert(name.to_string(), rcfg);
        }
        let cfg = Config {
            max_heavy_in_flight: Some(max_heavy_in_flight),
            max_heavy_checks,
            repo,
            ..Config::default()
        };
        Self::configured(cfg)
    }

    fn configured(cfg: Config) -> Result<Self> {
        let hosts: BTreeMap<_, _> = cfg.repo.keys().map(|name| (name.clone(), FakeHost::new())).collect();
        let lanes = Arc::new(FakeLaneRunner::new());
        let worktrees = Arc::new(HeavyWorktree::default());
        let by_slug = hosts.clone();
        let svc = DroverService::with_components(
            cfg,
            Store::open_memory()?,
            lanes.clone(),
            worktrees.clone(),
            Arc::new(move |r: &RepoConfig| {
                let host: Box<dyn RepoHost> = Box::new(
                    by_slug
                        .get(&r.slug)
                        .ok_or_else(|| anyhow!("no host {}", r.slug))?
                        .clone(),
                );
                Ok(host)
            }),
        );
        let fleet = Self {
            svc: Arc::new(svc),
            hosts,
            lanes,
            worktrees,
        };
        for name in ["app", "big", "web"] {
            let issue = fleet.host(name)?.create_issue("Build it", "Please build it", &[])?;
            fleet.svc.queue_add(name, issue.number, "test")?;
        }
        Ok(fleet)
    }

    fn host(&self, repo: &str) -> Result<&FakeHost> {
        self.hosts.get(repo).ok_or_else(|| anyhow!("no host {repo}"))
    }

    fn entry(&self, repo: &str, issue: u64) -> Result<QueueEntry> {
        self.svc
            .queue_list(Some(repo), true)?
            .into_iter()
            .find(|e| e.issue == issue)
            .ok_or_else(|| anyhow!("{repo}#{issue} not queued"))
    }

    fn lane_names(&self, repo: &str) -> Result<Vec<String>> {
        Ok(self.lanes.list_lanes(Some(repo))?.into_iter().map(|l| l.name).collect())
    }

    /// Set the shed state of lane `name`, as a lane stuck on the owner or a quota would report.
    fn set_lane_state(&self, name: &str, state: &str) -> Result<()> {
        self.lanes.with_state(|s| {
            if let Some(l) = s.lanes.get_mut(name) {
                l.state = state.into();
            }
        })
    }

    fn events(&self, kind: &str) -> Result<usize> {
        Ok(self
            .svc
            .recent_events(None, 200)?
            .into_iter()
            .filter(|e| e.kind == kind)
            .count())
    }

    fn drive(&self) -> Result<Vec<String>> {
        Ok(self
            .svc
            .drive_now(None, "test")?
            .into_iter()
            .flat_map(|r| r.actions)
            .collect())
    }
    /// One resident-scheduler tick that waits for the check it handed to the worker.
    fn daemon_tick(&self) -> Result<()> {
        self.svc.drive_daemon(None, "tick")?;
        self.svc.wait_check_worker();
        Ok(())
    }

    fn checks_started(&self, repo: &str, issue: u64) -> Result<usize> {
        Ok(self
            .svc
            .recent_events(Some(repo), 200)?
            .iter()
            .filter(|e| e.kind == "checks-started" && e.issue == Some(issue))
            .count())
    }
}

#[test]
fn low_disk_defers_build_and_check_then_resumes_without_holding_review() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("drive-disk")?;
    let mut fleet = Fleet::new(2)?;
    let svc = Arc::into_inner(fleet.svc).ok_or_else(|| anyhow!("shared test service"))?;
    fleet.svc = Arc::new(svc.with_drive_lock_for_test(tmp.join("drive.lock")));
    let mut cfg = (*fleet.svc.read_cfg()?).clone();
    cfg.work_dir = tmp.to_path_buf();
    cfg.min_free_disk_gb = Some(u64::MAX);
    fleet.svc.replace_config(cfg.clone())?;
    fleet
        .host("big")?
        .create_pr("Build it", "Fixes #1", "drover/issue-1", "staging")?;
    fleet.drive()?;
    for repo in ["app", "big"] {
        assert_eq!(fleet.lane_names(repo)?, Vec::<String>::new());
        let rows = fleet.svc.waiting(Some(repo))?;
        assert!(
            rows.first().is_some_and(|r| r.why.starts_with("low disk space")),
            "{rows:?}"
        );
    }
    assert!(fleet.host("big")?.with_state(|s| s.checks.is_empty())?);
    assert_eq!(fleet.lane_names("web")?, ["drv-web-1-impl"]);
    cfg.min_free_disk_gb = Some(0);
    fleet.svc.replace_config(cfg.clone())?;
    assert!(checks_passed_for(&fleet.drive()?, "big", 1));
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    cfg.min_free_disk_gb = Some(u64::MAX);
    fleet.svc.replace_config(cfg)?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("big")?, ["drv-big-1-review"]);
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    Ok(())
}

#[test]
fn a_second_heavy_repo_waits_for_the_slot_and_light_repos_do_not() -> Result<()> {
    let fleet = Fleet::new(1)?;
    fleet.drive()?;

    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    assert!(fleet.lane_names("big")?.is_empty(), "the slot was taken this same tick");
    assert_eq!(fleet.entry("big", 1)?.waiting.as_deref(), Some(HEAVY_WAIT));
    assert_eq!(fleet.lane_names("web")?, ["drv-web-1-impl"], "light repos never wait");

    // The impl lane ends with a PR open: the slot frees, so both heavy repos may build again.
    fleet
        .host("app")?
        .create_pr("Build it", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&fleet.lanes, "drv-app-1-impl", "done")?;
    let actions = fleet.drive()?;
    assert!(actions.iter().any(|a| a == "app#1: PR #2 checks passed"), "{actions:?}");
    assert_eq!(fleet.lane_names("big")?, ["drv-big-1-impl"]);
    assert_eq!(fleet.entry("big", 1)?.waiting, None);
    Ok(())
}

#[test]
fn check_runs_of_a_heavy_repo_wait_while_the_slots_are_held_when_overflow_checks_disabled() -> Result<()> {
    let fleet = Fleet::build(1, Some(0), 4, Some("cargo test"))?;
    // `big` already has a PR, so its next step is a local check run, not an impl lane.
    fleet
        .host("big")?
        .create_pr("Build it", "Fixes #1", "drover/issue-1", "staging")?;
    let actions = fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    assert!(!actions.iter().any(|a| a.starts_with("big#1")), "{actions:?}");
    assert_eq!(fleet.entry("big", 1)?.waiting.as_deref(), Some(HEAVY_WAIT));
    Ok(())
}

#[test]
fn overflow_check_pass_lets_ready_prs_advance_while_building_slots_are_full() -> Result<()> {
    let fleet = Fleet::new(1)?;
    // Queue a second ready PR on `big` while `app#1` occupies the single heavy building slot.
    let big2 = fleet.host("big")?.create_issue("Second", "Small PR", &[])?;
    fleet.svc.queue_add("big", big2.number, "test")?;
    fleet
        .host("big")?
        .create_pr("PR 1", "Fixes #1", "drover/issue-1", "staging")?;
    fleet.host("big")?.create_pr(
        "PR 2",
        &format!("Fixes #{}", big2.number),
        &format!("drover/issue-{}", big2.number),
        "staging",
    )?;

    // Tick 1: `app#1` takes the heavy building slot; `big#1` gets the 1 overflow check pass; `big#2` waits.
    let tick1 = fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    assert!(
        tick1
            .iter()
            .any(|a| a.starts_with("big#1: PR #") && a.contains("checks passed")),
        "{tick1:?}"
    );
    assert!(
        !tick1.iter().any(|a| a.starts_with(&format!("big#{}:", big2.number))),
        "{tick1:?}"
    );
    assert_eq!(fleet.entry("big", big2.number)?.waiting.as_deref(), Some(HEAVY_WAIT));

    // Tick 2 (while `app#1` still holds the building slot): `big#1` enters 0-slot review and `big#2` clears checks.
    let tick2 = fleet.drive()?;
    assert_eq!(fleet.lane_names("big")?, ["drv-big-1-review"]);
    assert!(
        tick2
            .iter()
            .any(|a| a.starts_with(&format!("big#{}: PR #", big2.number)) && a.contains("checks passed")),
        "{tick2:?}"
    );

    // Review passes while `app#1` still holds the building slot: `big#1` merges!
    finish(&fleet.lanes, "drv-big-1-review", "LGTM\nVERDICT: PASS")?;
    fleet.drive()?;
    assert_eq!(fleet.entry("big", 1)?.stage, IssueStage::Merged);
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);

    // `max_heavy_in_flight = 0` still pauses heavy checks even with default `max_heavy_checks`.
    let paused = Fleet::new(0)?;
    paused
        .host("big")?
        .create_pr("Build it", "Fixes #1", "drover/issue-1", "staging")?;
    let paused_actions = paused.drive()?;
    assert!(
        !paused_actions.iter().any(|a| a.starts_with("big#1")),
        "{paused_actions:?}"
    );
    assert_eq!(paused.entry("big", 1)?.waiting.as_deref(), Some(HEAVY_WAIT));
    Ok(())
}

#[test]
fn two_slots_let_two_heavy_repos_build_at_once() -> Result<()> {
    let fleet = Fleet::new(2)?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    assert_eq!(fleet.lane_names("big")?, ["drv-big-1-impl"]);
    Ok(())
}

#[test]
fn a_dependency_override_lifts_the_repo_cap_but_not_the_heavy_slot() -> Result<()> {
    let fleet = Fleet::with_repo_cap(1, 1)?;
    fleet.drive()?;
    // `big#5` is in flight and blocked by `big#1`, so `big#1` may start past `big`'s own cap of 1.
    let mut blocked = sample_entry(5, IssueStage::Impl);
    blocked.repo = "big".into();
    blocked.blocked_by = vec![1];
    fleet.svc.with_store_ro(|s| s.queue_upsert(&blocked))??;

    fleet.drive()?;
    assert_eq!(fleet.lane_names("big")?, Vec::<String>::new());
    assert_eq!(fleet.entry("big", 1)?.waiting.as_deref(), Some(HEAVY_WAIT));
    Ok(())
}

#[test]
fn status_reports_heavy_slot_use_and_per_repo_rounds() -> Result<()> {
    let fleet = Fleet::new(1)?;
    fleet.drive()?;
    let snap = fleet.svc.status()?;
    assert_eq!((snap.heavy.active, snap.heavy.max), (1, 1));
    assert_eq!((snap.heavy_in_flight, snap.heavy_cap), (1, 1));
    let holder = snap.heavy.holders.first().ok_or_else(|| anyhow!("no holder"))?;
    assert_eq!(
        (holder.repo.as_str(), holder.issue, holder.lane.as_str()),
        ("app", Some(1), "drv-app-1-impl")
    );

    let json = serde_json::to_value(&snap)?;
    assert_eq!(json["heavy"]["active"], 1);
    assert_eq!(json["heavy"]["max"], 1);
    assert_eq!(json["heavy"]["holders"][0]["repo"], "app");
    let repos = json["repos"].as_array().ok_or_else(|| anyhow!("no repos"))?;
    let heavy: Vec<(&str, bool, u64)> = repos
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap_or_default(),
                r["heavy"].as_bool().unwrap_or_default(),
                r["max_rounds"].as_u64().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(heavy, [("app", true, 7), ("big", true, 7), ("web", false, 7)]);
    Ok(())
}

#[test]
fn max_heavy_in_flight_parses_under_its_old_name_too() -> Result<()> {
    let new: Config = toml::from_str("max_heavy_in_flight = 3")?;
    let old: Config = toml::from_str("max_heavy = 4")?;
    let both: Config = toml::from_str("max_heavy = 4\nmax_heavy_in_flight = 3")?;
    let unset: Config = toml::from_str("")?;
    let paused: Config = toml::from_str("max_heavy = 0")?;
    assert_eq!(
        (
            new.heavy_cap(),
            old.heavy_cap(),
            both.heavy_cap(),
            unset.heavy_cap(),
            paused.heavy_cap()
        ),
        (3, 4, 3, 2, 0),
        "the new name wins over the old one, and `0` still means no heavy builds"
    );
    Ok(())
}

#[test]
fn a_zero_cap_pauses_heavy_builds_as_max_heavy_zero_did() -> Result<()> {
    let fleet = Fleet::new(0)?;
    fleet.drive()?;
    assert!(fleet.lane_names("app")?.is_empty() && fleet.lane_names("big")?.is_empty());
    assert_eq!(fleet.entry("app", 1)?.waiting.as_deref(), Some(HEAVY_WAIT));
    assert_eq!(fleet.lane_names("web")?, ["drv-web-1-impl"]);
    Ok(())
}

#[test]
fn a_heavy_lane_stuck_on_the_owner_or_a_quota_frees_its_slot() -> Result<()> {
    let fleet = Fleet::new(1)?;
    fleet.drive()?;
    assert!(
        fleet.lane_names("big")?.is_empty(),
        "app's impl lane holds the only slot"
    );

    for stuck in ["blocked", "waiting-approval", "rate-limited"] {
        fleet.set_lane_state("drv-app-1-impl", stuck)?;
        assert_eq!(fleet.svc.status()?.heavy.active, 0, "a {stuck} lane is not building");
    }
    fleet.drive()?;
    assert_eq!(fleet.lane_names("big")?, ["drv-big-1-impl"]);
    assert_eq!(fleet.entry("big", 1)?.waiting, None);
    Ok(())
}

#[test]
fn a_heavy_repo_without_a_check_command_does_not_wait_for_a_slot() -> Result<()> {
    let fleet = Fleet::build(1, Some(0), 4, None)?;
    fleet
        .host("big")?
        .create_pr("Build it", "Fixes #1", "drover/issue-1", "staging")?;
    let actions = fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"], "app holds the only slot");
    assert!(
        actions.iter().any(|a| a == "big#1: PR #2 checks passed (no check_cmd)"),
        "{actions:?}"
    );
    assert_ne!(fleet.entry("big", 1)?.waiting.as_deref(), Some(HEAVY_WAIT));
    Ok(())
}

#[test]
fn a_failed_merge_waiting_for_a_slot_logs_once_and_rebases_when_one_frees() -> Result<()> {
    let fleet = Fleet::new(1)?;
    fleet.drive()?;
    // app's PR goes green and passes review while big's impl lane takes the slot app's lane gave up.
    fleet
        .host("app")?
        .create_pr("Build it", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&fleet.lanes, "drv-app-1-impl", "done")?;
    let actions = fleet.drive()?;
    assert!(actions.iter().any(|a| a == "app#1: PR #2 checks passed"), "{actions:?}");
    assert_eq!(fleet.lane_names("big")?, ["drv-big-1-impl"]);
    fleet.drive()?;
    finish(&fleet.lanes, "drv-app-1-review", "Looks great!\nVERDICT: PASS")?;
    fleet
        .host("app")?
        .with_state(|s| s.fail_merge = Some("merge conflict".into()))?;

    let first = fleet.drive()?;
    assert!(
        first
            .iter()
            .any(|a| a.starts_with("app#1: merge PR #2 failed; rebase lane waits")),
        "{first:?}"
    );
    for _ in 0..3 {
        let again = fleet.drive()?;
        assert!(!again.iter().any(|a| a.starts_with("app#1")), "{again:?}");
    }
    assert_eq!(
        fleet.events("merge-failed")?,
        1,
        "the retry each tick is not logged again"
    );
    assert_eq!(fleet.entry("app", 1)?.waiting.as_deref(), Some(HEAVY_WAIT));
    let app_lanes = fleet.lane_names("app")?;
    assert!(
        !app_lanes.iter().any(|l| l.ends_with("-fix")),
        "no rebase lane yet: {app_lanes:?}"
    );

    // big's lane ends: the slot frees and the still-failing merge gets its rebase lane.
    finish(&fleet.lanes, "drv-big-1-impl", "done")?;
    fleet.drive()?;
    assert!(
        fleet.lane_names("app")?.iter().any(|l| l.ends_with("-fix")),
        "{:?}",
        fleet.lane_names("app")?
    );
    assert_eq!(fleet.entry("app", 1)?.stage, IssueStage::Fix);
    assert_eq!(fleet.events("merge-failed")?, 1);
    Ok(())
}

#[test]
fn a_status_snapshot_from_an_older_server_still_parses() -> Result<()> {
    let fleet = Fleet::new(1)?;
    fleet.drive()?;
    let mut json = serde_json::to_value(fleet.svc.status()?)?;
    let snap = json
        .as_object_mut()
        .ok_or_else(|| anyhow!("snapshot is not an object"))?;
    for key in ["heavy", "heavy_in_flight", "heavy_cap"] {
        snap.remove(key);
    }
    if let Some(repos) = snap.get_mut("repos").and_then(|r| r.as_array_mut()) {
        for r in repos.iter_mut().filter_map(|r| r.as_object_mut()) {
            r.remove("heavy");
            r.remove("max_rounds");
        }
    }
    let old: StatusSnapshot = serde_json::from_value(json)?;
    assert_eq!((old.heavy.active, old.heavy_in_flight, old.heavy_cap), (0, 0, 0));
    assert!(old.repos.iter().all(|r| !r.heavy && r.max_rounds == 0));
    Ok(())
}

struct PrSeed<'a> {
    position: i64,
    round: u32,
    files: &'a [&'a str],
    checks_fail: bool,
    blocked_by: Vec<u64>,
}

impl<'a> PrSeed<'a> {
    fn ready(position: i64, round: u32, files: &'a [&'a str]) -> Self {
        Self {
            position,
            round,
            files,
            checks_fail: false,
            blocked_by: Vec::new(),
        }
    }

    fn failing(position: i64, round: u32, files: &'a [&'a str]) -> Self {
        Self {
            checks_fail: true,
            ..Self::ready(position, round, files)
        }
    }

    fn blocked(mut self, blockers: Vec<u64>) -> Self {
        self.blocked_by = blockers;
        self
    }
}

/// Seed a queued issue with an open PR, touched files, round, check state, and blockers in `repo`.
fn seed_heavy_pr(fleet: &Fleet, repo: &str, seed: PrSeed<'_>) -> Result<u64> {
    let host = fleet.host(repo)?;
    let issue = host.create_issue(&format!("Issue pos {}", seed.position), "work", &[])?;
    let pr = host.create_pr(
        &format!("PR pos {}", seed.position),
        &format!("Fixes #{}", issue.number),
        &format!("drover/issue-{}", issue.number),
        "staging",
    )?;
    fleet.worktrees.set_files(&pr.head_sha, seed.files)?;
    if seed.checks_fail {
        host.post_commit_status(&pr.head_sha, "failure", "drover/checks", "failed")?;
    }
    let mut entry = sample_entry(issue.number, IssueStage::Checking);
    entry.repo = repo.into();
    entry.position = seed.position;
    entry.round = seed.round;
    entry.pr_number = Some(pr.number);
    entry.pr_url = Some(pr.url);
    entry.head_sha = Some(pr.head_sha);
    entry.blocked_by = seed.blocked_by;
    fleet.svc.with_store_ro(|s| s.queue_upsert(&entry))??;
    Ok(issue.number)
}

fn seed_queued_issue(fleet: &Fleet, repo: &str, position: i64) -> Result<u64> {
    let issue = fleet
        .host(repo)?
        .create_issue(&format!("Fresh impl {position}"), "body", &[])?
        .number;
    let mut entry = sample_entry(issue, IssueStage::Queued);
    entry.repo = repo.into();
    entry.position = position;
    fleet.svc.with_store_ro(|s| s.queue_upsert(&entry))??;
    Ok(issue)
}

fn fast_path_fleet() -> Result<Fleet> {
    Fleet::build_custom(1, Some(1), 8, Some("cargo test"), |r| {
        r.serialize_overlaps = true;
        r.fast_path_max_files = 4;
        r.fast_path_max_bypasses = 2;
    })
}

fn park_initial_issues(fleet: &Fleet, repos: &[&str]) -> Result<()> {
    for repo in repos {
        let mut e = fleet.entry(repo, 1)?;
        e.stage = IssueStage::Parked;
        fleet.svc.with_store_ro(|s| s.queue_upsert(&e))??;
    }
    Ok(())
}

fn retire_merged_lane(fleet: &Fleet, repo: &str, issue: u64, lane: &str) -> Result<()> {
    fleet.lanes.close_lane(lane)?;
    let mut e = fleet.entry(repo, issue)?;
    e.stage = IssueStage::Merged;
    e.lane = None;
    fleet.svc.with_store_ro(|s| s.queue_upsert(&e))??;
    Ok(())
}

fn checks_passed_for(actions: &[String], repo: &str, issue: u64) -> bool {
    actions
        .iter()
        .any(|a| a.starts_with(&format!("{repo}#{issue}: PR #")) && a.contains("checks passed"))
}

#[test]
fn small_non_overlapping_ready_prs_advance_ahead_of_multi_round_fix_and_respect_overlaps_and_blockers() -> Result<()> {
    let fleet = fast_path_fleet()?;
    park_initial_issues(&fleet, &["app", "big", "web"])?;

    let big_files = ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs", "src/f.rs"];
    let big_fix = seed_heavy_pr(&fleet, "app", PrSeed::failing(10, 2, &big_files))?;
    let small_ready = seed_heavy_pr(&fleet, "app", PrSeed::ready(50, 0, &["src/small_50.rs"]))?;
    let overlapping = seed_heavy_pr(&fleet, "app", PrSeed::ready(60, 0, &["src/a.rs"]))?;
    let blocked = seed_heavy_pr(
        &fleet,
        "app",
        PrSeed::ready(70, 0, &["src/small_70.rs"]).blocked(vec![big_fix]),
    )?;

    let tick1 = fleet.drive()?;
    assert!(checks_passed_for(&tick1, "app", small_ready), "{tick1:?}");
    assert!(
        tick1
            .iter()
            .any(|a| a.starts_with(&format!("app#{big_fix}: spawned fix round 3"))),
        "{tick1:?}"
    );
    // The file overlap gives this PR no fast-path credit. Its CI still needs an available check pass.
    assert_eq!(fleet.entry("app", overlapping)?.waiting.as_deref(), Some(HEAVY_WAIT));
    assert_eq!(
        fleet.entry("app", blocked)?.waiting.as_deref(),
        Some(format!("blocked by #{big_fix}").as_str())
    );

    let tick2 = fleet.drive()?;
    assert!(checks_passed_for(&tick2, "app", overlapping), "{tick2:?}");
    assert!(fleet
        .lane_names("app")?
        .contains(&format!("drv-app-{small_ready}-review")));
    finish(&fleet.lanes, &format!("drv-app-{small_ready}-review"), "VERDICT: PASS")?;
    fleet.drive()?;
    assert_eq!(fleet.entry("app", small_ready)?.stage, IssueStage::Merged);
    assert_eq!(
        fleet.entry("app", overlapping)?.waiting.as_deref(),
        Some(format!("held behind #{big_fix} (both PRs change src/a.rs); review waits until it lands").as_str())
    );
    assert_eq!(fleet.entry("app", big_fix)?.stage, IssueStage::Fix);
    Ok(())
}

#[test]
fn fast_path_small_pr_fix_enforces_anti_starvation() -> Result<()> {
    let fleet = fast_path_fleet()?;
    park_initial_issues(&fleet, &["app", "big", "web"])?;

    let big_files = ["src/shared.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs"];
    let high_round = seed_heavy_pr(&fleet, "app", PrSeed::failing(10, 2, &big_files))?;
    let fresh_issue = seed_queued_issue(&fleet, "app", 20)?;
    let small_50 = seed_heavy_pr(&fleet, "app", PrSeed::failing(50, 0, &["src/s50.rs"]))?;
    let small_60 = seed_heavy_pr(&fleet, "app", PrSeed::failing(60, 0, &["src/s60.rs"]))?;
    let _small_70 = seed_heavy_pr(&fleet, "app", PrSeed::failing(70, 0, &["src/s70.rs"]))?;

    // Tick 1: `small_50` jumps ahead; idle Tick 2 does NOT inflate `heavy_bypasses`.
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, [format!("drv-app-{small_50}-fix")]);
    assert_eq!(fleet.entry("app", high_round)?.waiting.as_deref(), Some(HEAVY_WAIT));
    assert_eq!(fleet.entry("app", high_round)?.workflow.heavy_bypasses, 1);
    fleet.drive()?;
    assert_eq!(fleet.entry("app", high_round)?.workflow.heavy_bypasses, 1);

    // Tick 3: `small_60` jumps ahead -> both `high_round` and `fresh_issue` reach 2 bypasses.
    retire_merged_lane(&fleet, "app", small_50, &format!("drv-app-{small_50}-fix"))?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, [format!("drv-app-{small_60}-fix")]);
    assert_eq!(fleet.entry("app", high_round)?.workflow.heavy_bypasses, 2);
    assert_eq!(fleet.entry("app", fresh_issue)?.workflow.heavy_bypasses, 2);

    // Tick 4 & 5: anti-starvation guarantees `high_round` then `fresh_issue` run ahead of `small_70` and reset.
    retire_merged_lane(&fleet, "app", small_60, &format!("drv-app-{small_60}-fix"))?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, [format!("drv-app-{high_round}-fix")]);
    assert_eq!(fleet.entry("app", high_round)?.workflow.heavy_bypasses, 0);

    retire_merged_lane(&fleet, "app", high_round, &format!("drv-app-{high_round}-fix"))?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, [format!("drv-app-{fresh_issue}-impl")]);
    assert_eq!(fleet.entry("app", fresh_issue)?.workflow.heavy_bypasses, 0);
    Ok(())
}

#[test]
fn fast_path_skips_large_and_overlapping_prs_ahead_of_fresh_impl() -> Result<()> {
    let fleet = fast_path_fleet()?;
    park_initial_issues(&fleet, &["app", "big", "web"])?;

    let anchor = seed_heavy_pr(&fleet, "app", PrSeed::ready(10, 0, &["src/shared.rs"]))?;
    let anchor_sha = fleet
        .entry("app", anchor)?
        .head_sha
        .ok_or_else(|| anyhow!("missing head_sha"))?;
    fleet
        .host("app")?
        .post_commit_status(&anchor_sha, "success", "drover/checks", "passed")?;

    let fresh_20 = seed_queued_issue(&fleet, "app", 20)?;
    let small_50 = seed_heavy_pr(&fleet, "app", PrSeed::failing(50, 0, &["src/s50.rs"]))?;
    let large_files = ["src/l1.rs", "src/l2.rs", "src/l3.rs", "src/l4.rs", "src/l5.rs"];
    let large_80 = seed_heavy_pr(&fleet, "app", PrSeed::failing(80, 0, &large_files))?;
    let overlap_90 = seed_heavy_pr(&fleet, "app", PrSeed::failing(90, 0, &["src/shared.rs"]))?;

    // Tick 1: `anchor` spawns 0-slot review and `small_50` jumps ahead of `fresh_20`.
    fleet.drive()?;
    assert!(fleet.lane_names("app")?.contains(&format!("drv-app-{anchor}-review")));
    assert!(fleet.lane_names("app")?.contains(&format!("drv-app-{small_50}-fix")));
    assert_eq!(fleet.entry("app", fresh_20)?.workflow.heavy_bypasses, 1);

    // Tick 2: after `small_50` retires, neither `large_80` (> 4 files) nor `overlap_90` jumps ahead of `fresh_20`.
    retire_merged_lane(&fleet, "app", small_50, &format!("drv-app-{small_50}-fix"))?;
    fleet.drive()?;
    assert!(fleet.lane_names("app")?.contains(&format!("drv-app-{fresh_20}-impl")));
    assert_eq!(fleet.entry("app", large_80)?.waiting.as_deref(), Some(HEAVY_WAIT));
    assert_eq!(fleet.entry("app", overlap_90)?.waiting.as_deref(), Some(HEAVY_WAIT));
    Ok(())
}

/// `big` with a large ready check ahead of three small fast-path ready checks, while `app`'s impl will take the
/// only building slot so every `big` check needs the single overflow pass.
fn overflow_check_fleet() -> Result<(Fleet, [u64; 4])> {
    check_fleet(&["big", "web"])
}

/// The same `big` checks with `parked` repos' initial issues parked.
fn check_fleet(parked: &[&str]) -> Result<(Fleet, [u64; 4])> {
    let fleet = fast_path_fleet()?;
    park_initial_issues(&fleet, parked)?;

    let big_files = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"];
    let large_10 = seed_heavy_pr(&fleet, "big", PrSeed::ready(10, 2, &big_files))?;
    let small_50 = seed_heavy_pr(&fleet, "big", PrSeed::ready(50, 0, &["s50.rs"]))?;
    let small_60 = seed_heavy_pr(&fleet, "big", PrSeed::ready(60, 0, &["s60.rs"]))?;
    let small_70 = seed_heavy_pr(&fleet, "big", PrSeed::ready(70, 0, &["s70.rs"]))?;
    Ok((fleet, [large_10, small_50, small_60, small_70]))
}

#[test]
fn overflow_check_fast_path_enforces_anti_starvation_when_building_slots_are_full() -> Result<()> {
    let (fleet, [large_10, small_50, small_60, small_70]) = overflow_check_fleet()?;

    let tick1 = fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    assert!(checks_passed_for(&tick1, "big", small_50), "{tick1:?}");
    assert_eq!(fleet.entry("big", large_10)?.waiting.as_deref(), Some(HEAVY_WAIT));
    assert_eq!(fleet.entry("big", large_10)?.workflow.heavy_bypasses, 1);

    let tick2 = fleet.drive()?;
    assert!(checks_passed_for(&tick2, "big", small_60), "{tick2:?}");
    assert_eq!(fleet.entry("big", large_10)?.workflow.heavy_bypasses, 2);

    let tick3 = fleet.drive()?;
    assert!(checks_passed_for(&tick3, "big", large_10), "{tick3:?}");
    assert!(
        !tick3.iter().any(|a| a.starts_with(&format!("big#{small_70}:"))),
        "{tick3:?}"
    );
    assert_eq!(fleet.entry("big", large_10)?.workflow.heavy_bypasses, 0);
    Ok(())
}

/// Three daemon ticks over [`check_fleet`]'s `big` checks: two small checks jump the large one, each wait for the
/// worker counts as a bypass, and the large check then runs ahead of the third small one.
fn assert_daemon_bypass_limit(fleet: &Fleet, [large_10, small_50, small_60, small_70]: [u64; 4]) -> Result<()> {
    fleet.daemon_tick()?;
    assert_eq!(fleet.checks_started("big", small_50)?, 1);
    assert_eq!(fleet.checks_started("big", large_10)?, 0);
    assert_eq!(fleet.entry("big", large_10)?.workflow.heavy_bypasses, 1);

    fleet.daemon_tick()?;
    assert_eq!(fleet.checks_started("big", small_60)?, 1);
    assert_eq!(fleet.entry("big", large_10)?.workflow.heavy_bypasses, 2);

    fleet.daemon_tick()?;
    assert_eq!(fleet.checks_started("big", large_10)?, 1);
    assert_eq!(fleet.checks_started("big", small_70)?, 0);
    assert_eq!(fleet.entry("big", large_10)?.workflow.heavy_bypasses, 0);
    Ok(())
}

/// The resident scheduler's single worker is busy with the fast-path check when the bypassed check is reached,
/// and that wait still counts toward the bypass limit, so the bypassed check runs after `fast_path_max_bypasses`.
#[test]
fn daemon_overflow_check_fast_path_enforces_anti_starvation_while_the_worker_is_busy() -> Result<()> {
    let (fleet, checks) = overflow_check_fleet()?;
    assert_daemon_bypass_limit(&fleet, checks)?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    Ok(())
}

/// With the building slot free no check needs the overflow pass, yet the fast-path check still takes the
/// resident scheduler's one worker ahead of the older check, so that wait counts toward the bypass limit too.
#[test]
fn daemon_fast_path_check_on_a_free_slot_counts_as_a_bypass() -> Result<()> {
    let (fleet, checks) = check_fleet(&["app", "big", "web"])?;
    assert_daemon_bypass_limit(&fleet, checks)
}

#[test]
fn zero_fast_path_bypasses_keeps_strict_position_order() -> Result<()> {
    let fleet = Fleet::build_custom(1, Some(1), 8, Some("cargo test"), |r| {
        r.fast_path_max_bypasses = 0;
    })?;
    park_initial_issues(&fleet, &["app", "big", "web"])?;

    let high_round = seed_heavy_pr(&fleet, "app", PrSeed::failing(10, 2, &["a.rs", "b.rs"]))?;
    let small_50 = seed_heavy_pr(&fleet, "app", PrSeed::failing(50, 0, &["s50.rs"]))?;

    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, [format!("drv-app-{high_round}-fix")]);
    assert_eq!(fleet.entry("app", small_50)?.waiting.as_deref(), Some(HEAVY_WAIT));
    Ok(())
}

#[test]
fn fleet_shares_builds_before_a_second_impl_or_fix_in_the_same_repo() -> Result<()> {
    for cap in [2, 3] {
        let fleet = Fleet::new(cap)?;
        let fix = seed_heavy_pr(&fleet, "app", PrSeed::failing(5, 0, &["src/small.rs"]))?;
        seed_queued_issue(&fleet, "big", 20)?;
        let reports = fleet.svc.drive_now(None, "test")?;
        assert_eq!(reports.len(), 3, "one report per repo, even on a second pass");
        assert_eq!(fleet.entry("app", fix)?.stage, IssueStage::Fix);
        assert_eq!(fleet.lane_names("big")?, ["drv-big-1-impl"]);
        assert_eq!(fleet.lane_names("app")?.len(), cap - 1);
        assert_eq!(fleet.svc.status()?.heavy.active, cap);
        assert_eq!(fleet.events("spawn-impl")?, cap, "includes one light impl");
        assert_eq!(fleet.events("spawn-fix")?, 1);
    }
    Ok(())
}

#[test]
fn a_blocked_peer_does_not_reserve_capacity_or_replay_an_earlier_check() -> Result<()> {
    let fleet = Fleet::new(3)?;
    park_initial_issues(&fleet, &["big"])?;
    let check = seed_heavy_pr(&fleet, "app", PrSeed::ready(5, 0, &["src/check.rs"]))?;
    seed_queued_issue(&fleet, "app", 20)?;
    seed_queued_issue(&fleet, "app", 30)?;
    let actions = fleet.drive()?;
    assert!(checks_passed_for(&actions, "app", check));
    assert_eq!(fleet.entry("app", check)?.stage, IssueStage::Checking);
    assert_eq!(fleet.lane_names("app")?.len(), 3);
    assert_eq!(fleet.events("spawn-review")?, 0);
    assert_eq!(fleet.host("app")?.with_state(|h| h.list_open_prs_calls)?, 1);
    Ok(())
}

#[test]
fn a_busy_tick_does_not_cost_the_waiter_its_turn_at_a_released_slot() -> Result<()> {
    let fleet = Fleet::new(1)?;
    seed_queued_issue(&fleet, "app", 20)?;
    seed_queued_issue(&fleet, "big", 20)?;
    fleet.drive()?;
    for _ in 0..2 {
        fleet.drive()?;
    }
    retire_merged_lane(&fleet, "app", 1, "drv-app-1-impl")?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("big")?, ["drv-big-1-impl"]);
    assert_eq!(fleet.lane_names("app")?, Vec::<String>::new());
    retire_merged_lane(&fleet, "big", 1, "drv-big-1-impl")?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-2-impl"]);
    Ok(())
}

#[test]
fn serial_lock_passes_to_the_waiter_and_blocks_pr_fixes_too() -> Result<()> {
    let fleet = Fleet::build_custom(4, None, 4, None, |cfg| {
        if cfg.heavy {
            cfg.serial = vec!["shared".into()];
        }
    })?;
    let fix = seed_heavy_pr(&fleet, "big", PrSeed::failing(5, 0, &["src/fix.rs"]))?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    assert_eq!(fleet.lane_names("big")?, Vec::<String>::new());
    seed_queued_issue(&fleet, "app", 20)?;
    fleet.drive()?;
    assert!(fleet.lane_names("big")?.is_empty(), "live holder retains the lock");
    retire_merged_lane(&fleet, "app", 1, "drv-app-1-impl")?;
    fleet.drive()?;
    assert_eq!(fleet.entry("big", fix)?.stage, IssueStage::Fix);
    assert_eq!(fleet.lane_names("app")?, Vec::<String>::new());
    Ok(())
}

#[test]
fn scheduled_agent_jobs_rotate_independently_of_listing_and_targeted_runs() -> Result<()> {
    let fleet = Fleet::build_custom(1, None, 4, None, |cfg| {
        cfg.job.insert(
            "audit".into(),
            crate::config::ScheduledJobConfig {
                kind: "triage".into(),
                prompt: Some("Triage the backlog.".into()),
                ..Default::default()
            },
        );
    })?;
    let run = |repo| -> Result<Vec<String>> {
        Ok(fleet
            .svc
            .run_due_non_ratchet_jobs(true, repo, "test")?
            .into_iter()
            .filter(|r| r.job == "audit")
            .map(|r| r.repo)
            .collect())
    };
    assert_eq!(run(None)?, ["app", "big", "web"]);
    assert_eq!(run(Some("web"))?, ["web"]);
    let jobs = fleet.svc.list_jobs_status(None)?;
    assert!(jobs.iter().map(|j| &j.repo).is_sorted());
    assert_eq!(run(None)?, ["big", "web", "app"]);
    assert_eq!(run(None)?, ["web", "app", "big"]);
    let status = fleet.svc.status()?;
    assert_eq!(
        status.repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
        ["app", "big", "web"]
    );
    Ok(())
}

#[test]
fn a_lane_completion_kick_shares_the_released_slot_but_a_manual_drive_stays_scoped() -> Result<()> {
    let fleet = Fleet::new(1)?;
    seed_queued_issue(&fleet, "app", 20)?;
    seed_heavy_pr(&fleet, "big", PrSeed::ready(5, 0, &["src/quick.rs"]))?;
    let actions = fleet.drive()?;
    assert!(actions
        .iter()
        .any(|a| a.contains("big#") && a.contains("checks passed")));
    retire_merged_lane(&fleet, "app", 1, "drv-app-1-impl")?;
    let named = fleet.svc.drive_now(Some("web"), "test")?;
    assert_eq!(named.len(), 1);
    assert_eq!(fleet.svc.status()?.heavy.active, 0);
    let kicked = fleet
        .svc
        .drive_kicked(&["app".into(), "removed".into()].into(), "kick")?;
    assert_eq!(kicked.len(), 2, "only app and its waiting peer should run");
    assert_eq!(fleet.entry("big", 1)?.stage, IssueStage::Impl);
    assert_eq!(fleet.lane_names("app")?, Vec::<String>::new());
    Ok(())
}

#[test]
fn batched_kicks_share_one_overflow_budget_and_preserve_each_pr_order() -> Result<()> {
    let fleet = Fleet::build(1, Some(2), 8, Some("test"))?;
    fleet.svc.drive_now(Some("app"), "test")?;
    let mut checks = Vec::new();
    for repo in ["app", "big"] {
        let first = seed_heavy_pr(&fleet, repo, PrSeed::ready(5, 0, &["src/first.rs"]))?;
        let second = seed_heavy_pr(&fleet, repo, PrSeed::ready(15, 0, &["src/second.rs"]))?;
        checks.push((repo, first, second));
    }
    let actions: Vec<_> = fleet
        .svc
        .drive_kicked(&["app".into(), "big".into()].into(), "kick")?
        .into_iter()
        .flat_map(|r| r.actions)
        .collect();
    for (repo, first, second) in checks {
        assert!(checks_passed_for(&actions, repo, first), "{actions:?}");
        assert!(!checks_passed_for(&actions, repo, second), "{actions:?}");
        assert_eq!(fleet.entry(repo, second)?.waiting.as_deref(), Some(HEAVY_WAIT));
    }
    Ok(())
}

#[test]
fn a_failed_repo_does_not_waste_capacity_or_interrupt_a_second_turn() -> Result<()> {
    let fleet = Fleet::new(2)?;
    seed_queued_issue(&fleet, "app", 20)?;
    fleet.host("big")?.with_state(|h| h.fail_list_prs = true)?;
    fleet.drive()?;
    assert_eq!(fleet.events("drive-error")?, 1);
    assert_eq!(fleet.lane_names("app")?.len(), 2);
    assert_eq!(fleet.lane_names("web")?, ["drv-web-1-impl"]);
    Ok(())
}

#[test]
fn ratchet_preflight_does_not_consume_the_next_job_turn() -> Result<()> {
    let fleet = Fleet::new(1)?;
    let run = || -> Result<Vec<String>> {
        let mut jobs: Vec<_> = fleet
            .svc
            .run_due_ratchet_jobs(true, None, "test")?
            .into_iter()
            .map(|r| r.repo)
            .collect();
        jobs.dedup();
        Ok(jobs)
    };
    assert_eq!(run()?, ["app", "big", "web"]);
    crate::ops::list_due_ratchet_jobs(&fleet.svc, true, None)?;
    assert_eq!(run()?, ["big", "web", "app"]);
    Ok(())
}

#[test]
fn mirror_watch_rotates_only_eligible_repos_independently_of_sync() -> Result<()> {
    let fleet = Fleet::build_custom(1, None, 4, None, |cfg| {
        cfg.provider = ProviderKind::Anvil;
        cfg.paused = cfg.slug == "big";
        cfg.clone_url = Some("/no/such/fixture".into());
        cfg.mirror = vec![crate::config::MirrorConfig {
            watch: Some(vec!["push".into()]),
            branch: "main".into(),
            publish_releases: false,
            ..super::demo_mirror()
        }];
    })?;
    let gh = super::FakeGh::new();
    let watch = |repo| -> Result<Vec<String>> {
        Ok(crate::mirror_watch::watch_mirrors(&fleet.svc, &gh, repo, "test")?
            .into_iter()
            .map(|r| r.repo)
            .collect())
    };
    assert_eq!(watch(None)?, ["app", "web"]);
    assert_eq!(watch(Some("big"))?, ["big"]);
    fleet.svc.sync_mirrors(None, "test")?;
    fleet.svc.sync_mirrors(Some("big"), "test")?;
    // The fixture has no local ref to push. Inspect the next sync order without any network I/O.
    let (cfg, schedule) = fleet.svc.scheduling_snapshot()?;
    assert_eq!(
        schedule.mirror_sync.targets(&cfg, None, |_| true)?,
        ["big", "web", "app"]
    );
    assert_eq!(watch(None)?, ["web", "app"]);
    Ok(())
}

#[test]
fn three_continuously_ready_repos_share_two_slots_across_busy_ticks() -> Result<()> {
    let fleet = Fleet::build_custom(2, Some(0), 4, None, |cfg| cfg.heavy = true)?;
    for repo in ["app", "big", "web"] {
        for position in [20, 30, 40, 50] {
            seed_queued_issue(&fleet, repo, position)?;
        }
    }
    let mut wins = BTreeMap::from([("app".to_string(), 0), ("big".into(), 0), ("web".into(), 0)]);
    for tick in 0..6 {
        fleet.drive()?;
        let holders = fleet.svc.status()?.heavy.holders;
        assert_eq!(holders.len(), 2);
        assert_ne!(holders.first().map(|h| &h.repo), holders.last().map(|h| &h.repo));
        for _ in 0..tick % 3 {
            fleet.drive()?;
        }
        for holder in holders {
            *wins.entry(holder.repo.clone()).or_default() += 1;
            let issue = holder.issue.ok_or_else(|| anyhow!("no issue for {}", holder.lane))?;
            retire_merged_lane(&fleet, &holder.repo, issue, &holder.lane)?;
        }
        let min = wins.values().min().copied().unwrap_or_default();
        assert!(wins.values().all(|count| *count <= min + 1), "{wins:?}");
    }
    assert!(wins.values().all(|count| *count == 4), "{wins:?}");
    Ok(())
}

#[test]
fn serial_waiters_join_release_kicks_even_when_they_are_light() -> Result<()> {
    let fleet = Fleet::build_custom(0, None, 4, None, |cfg| {
        cfg.heavy = false;
        if cfg.slug != "web" {
            cfg.serial = vec!["device".into()];
        }
    })?;
    seed_queued_issue(&fleet, "app", 20)?;
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    assert_eq!(fleet.entry("big", 1)?.waiting.as_deref(), Some("serial lock busy"));
    retire_merged_lane(&fleet, "app", 1, "drv-app-1-impl")?;
    let reports = fleet.svc.drive_kicked(&["app".into()].into(), "kick")?;
    assert_eq!(reports.len(), 2);
    assert_eq!(fleet.lane_names("big")?, ["drv-big-1-impl"]);
    assert_eq!(fleet.lane_names("app")?, Vec::<String>::new());
    Ok(())
}

#[test]
fn ready_builders_start_before_a_backlog_of_synchronous_checks() -> Result<()> {
    // Four starts fit. Neither the first repo's own fixes nor another repo should
    // wait through its entire Gatekeeper backlog when overflow checks are enabled.
    let fleet = Fleet::build(4, Some(1), 8, Some("test"))?;
    let first = seed_heavy_pr(&fleet, "app", PrSeed::ready(5, 0, &["src/one.rs"]))?;
    let second = seed_heavy_pr(&fleet, "app", PrSeed::ready(6, 0, &["src/two.rs"]))?;
    seed_heavy_pr(&fleet, "app", PrSeed::failing(7, 0, &["src/three.rs"]))?;
    seed_queued_issue(&fleet, "big", 20)?;
    let actions = fleet.drive()?;
    let events = fleet.svc.recent_events(None, 200)?;
    let checked = events
        .iter()
        .find(|e| e.kind == "checks-pass")
        .ok_or_else(|| anyhow!("no check"))?;
    let mut builds: Vec<_> = events
        .iter()
        .filter(|e| e.repo != "web" && matches!(e.kind.as_str(), "spawn-fix" | "spawn-impl"))
        .collect();
    builds.sort_by_key(|e| e.seq);
    assert_eq!(
        builds.iter().map(|e| e.repo.as_str()).collect::<Vec<_>>(),
        ["app", "big", "app", "big"]
    );
    assert!(
        builds.iter().all(|e| e.seq < checked.seq),
        "a synchronous check delayed a ready lane"
    );
    assert!(checks_passed_for(&actions, "app", first));
    assert_eq!(fleet.entry("app", second)?.waiting.as_deref(), Some(HEAVY_WAIT));
    assert_eq!(fleet.events("checks-pass")?, 1);
    Ok(())
}

#[test]
fn without_overflow_the_last_slot_still_serves_a_ready_check_before_a_build() -> Result<()> {
    let fleet = Fleet::build(1, Some(0), 4, Some("test"))?;
    let check = seed_heavy_pr(&fleet, "app", PrSeed::ready(5, 0, &["a.rs"]))?;
    let actions = fleet.drive()?;
    assert!(checks_passed_for(&actions, "app", check));
    assert_eq!(fleet.lane_names("app")?, ["drv-app-1-impl"]);
    Ok(())
}

#[test]
fn checks_take_turns_even_when_the_fleet_has_free_slots() -> Result<()> {
    let fleet = Fleet::build(6, Some(1), 8, Some("test"))?;
    for repo in ["app", "big"] {
        seed_heavy_pr(&fleet, repo, PrSeed::ready(5, 0, &["a.rs"]))?;
        seed_heavy_pr(&fleet, repo, PrSeed::ready(6, 0, &["b.rs"]))?;
    }
    fleet.drive()?;
    let mut events = fleet.svc.recent_events(None, 200)?;
    events.sort_by_key(|e| e.seq);
    let checks: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "checks-pass")
        .map(|e| e.repo.as_str())
        .collect();
    assert_eq!(checks, ["app", "big", "app", "big"]);
    Ok(())
}

#[test]
fn each_overflow_grant_moves_the_winner_behind_other_waiting_repos() -> Result<()> {
    let fleet = Fleet::build(1, Some(1), 8, Some("test"))?;
    fleet.svc.drive_now(Some("app"), "test")?;
    for repo in ["app", "big"] {
        seed_heavy_pr(&fleet, repo, PrSeed::ready(5, 0, &["a.rs"]))?;
        seed_heavy_pr(&fleet, repo, PrSeed::ready(6, 0, &["b.rs"]))?;
    }
    for count in 1..=4 {
        fleet.drive()?;
        assert_eq!(fleet.events("checks-pass")?, count);
        let events = fleet.svc.recent_events(None, 200)?;
        let app = events
            .iter()
            .filter(|e| e.repo == "app" && e.kind == "checks-pass")
            .count();
        assert!(
            app.abs_diff(count - app) <= 1,
            "one repo took multiple check passes before its peer"
        );
    }
    Ok(())
}

#[test]
fn a_large_adopted_backlog_refills_six_idle_slots_before_running_checks() -> Result<()> {
    let fleet = Fleet::build_custom(8, Some(1), 4, Some("test"), |r| r.serialize_overlaps = false)?;
    park_initial_issues(&fleet, &["app", "big", "web"])?;
    for position in 1..=2 {
        seed_heavy_pr(&fleet, "app", PrSeed::failing(position, 0, &["active.rs"]))?;
    }
    fleet.drive()?;
    assert_eq!(fleet.svc.status()?.heavy.active, 2);

    // Adopted PRs already count against the repo cap. Their conflicts still need
    // fix lanes even when a long list of checks appears earlier in queue order.
    for position in 3..=10 {
        seed_heavy_pr(&fleet, "app", PrSeed::ready(position, 0, &["ready.rs"]))?;
    }
    for position in 11..=50 {
        let issue = seed_heavy_pr(&fleet, "app", PrSeed::ready(position, 0, &["shared.rs"]))?;
        let mut entry = fleet.entry("app", issue)?;
        entry.stage = IssueStage::Queued;
        entry.workflow.update_conflict = Some(crate::model::UpdateConflict {
            head: entry.head_sha.take().ok_or_else(|| anyhow!("missing PR head"))?,
            files: vec!["shared.rs".into()],
        });
        entry.waiting = Some(HEAVY_WAIT.into());
        fleet.svc.with_store_ro(|s| s.queue_upsert(&entry))??;
    }
    let fresh = seed_queued_issue(&fleet, "app", 51)?;
    fleet.drive()?;
    let events = fleet.svc.recent_events(Some("app"), 200)?;
    let check = events
        .iter()
        .find(|e| e.kind == "checks-pass")
        .ok_or_else(|| anyhow!("no check"))?;
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "spawn-fix" && e.seq < check.seq)
            .count(),
        8
    );
    assert_eq!(fleet.svc.status()?.heavy.active, 8);
    assert_eq!(fleet.events("checks-pass")?, 1, "one shared overflow pass");
    assert_eq!(
        fleet.entry("app", fresh)?.waiting.as_deref(),
        Some("in-flight cap reached")
    );
    assert_eq!(fleet.events("spawn-impl")?, 0, "no new issues bypass the repo cap");
    Ok(())
}
