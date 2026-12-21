//! Cross-repo heavy build slots shared by `heavy = true` repos (#24).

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
    svc: DroverService,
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
        let mut hosts = BTreeMap::new();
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
            hosts.insert(name.to_string(), FakeHost::new());
        }
        let cfg = Config {
            max_heavy_in_flight: Some(max_heavy_in_flight),
            max_heavy_checks,
            repo,
            ..Config::default()
        };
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
            svc,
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
    assert_eq!(
        fleet.entry("app", overlapping)?.waiting.as_deref(),
        Some(format!("held behind #{big_fix} (both PRs change src/a.rs); review waits until it lands").as_str())
    );
    assert_eq!(
        fleet.entry("app", blocked)?.waiting.as_deref(),
        Some(format!("blocked by #{big_fix}").as_str())
    );

    fleet.drive()?;
    assert!(fleet
        .lane_names("app")?
        .contains(&format!("drv-app-{small_ready}-review")));
    finish(&fleet.lanes, &format!("drv-app-{small_ready}-review"), "VERDICT: PASS")?;
    fleet.drive()?;
    assert_eq!(fleet.entry("app", small_ready)?.stage, IssueStage::Merged);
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

#[test]
fn overflow_check_fast_path_enforces_anti_starvation_when_building_slots_are_full() -> Result<()> {
    let fleet = fast_path_fleet()?;
    park_initial_issues(&fleet, &["big", "web"])?;

    let big_files = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"];
    let large_10 = seed_heavy_pr(&fleet, "big", PrSeed::ready(10, 2, &big_files))?;
    let small_50 = seed_heavy_pr(&fleet, "big", PrSeed::ready(50, 0, &["s50.rs"]))?;
    let small_60 = seed_heavy_pr(&fleet, "big", PrSeed::ready(60, 0, &["s60.rs"]))?;
    let small_70 = seed_heavy_pr(&fleet, "big", PrSeed::ready(70, 0, &["s70.rs"]))?;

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
