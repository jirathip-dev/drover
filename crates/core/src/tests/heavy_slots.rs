//! Cross-repo heavy build slots shared by `heavy = true` repos (#24).

use super::{finish, sample_entry, DummyWorktree};

use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::heavy::HEAVY_WAIT;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{IssueStage, QueueEntry, StatusSnapshot};
use crate::service::DroverService;
use crate::shed::{FakeLaneRunner, LaneRunner};
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Repos `app` and `big` (heavy) and `web` (not heavy), each on its own fake host with issue #1 queued.
struct Fleet {
    svc: DroverService,
    hosts: BTreeMap<String, FakeHost>,
    lanes: Arc<FakeLaneRunner>,
}

impl Fleet {
    fn new(max_heavy_in_flight: usize) -> Result<Self> {
        Self::with_repo_cap(max_heavy_in_flight, 4)
    }

    fn with_repo_cap(max_heavy_in_flight: usize, max_in_flight: usize) -> Result<Self> {
        Self::build(max_heavy_in_flight, max_in_flight, Some("cargo test"))
    }

    fn build(max_heavy_in_flight: usize, max_in_flight: usize, check_cmd: Option<&str>) -> Result<Self> {
        let mut repo = BTreeMap::new();
        let mut hosts = BTreeMap::new();
        for (name, heavy) in [("app", true), ("big", true), ("web", false)] {
            repo.insert(
                name.to_string(),
                RepoConfig {
                    provider: ProviderKind::Forgejo,
                    slug: name.into(),
                    check_cmd: check_cmd.map(Into::into),
                    heavy,
                    max_rounds: 7,
                    max_in_flight,
                    ..RepoConfig::default()
                },
            );
            hosts.insert(name.to_string(), FakeHost::new());
        }
        let cfg = Config {
            max_heavy_in_flight: Some(max_heavy_in_flight),
            repo,
            ..Config::default()
        };
        let lanes = Arc::new(FakeLaneRunner::new());
        let by_slug = hosts.clone();
        let svc = DroverService::with_components(
            cfg,
            Store::open_memory()?,
            lanes.clone(),
            Arc::new(DummyWorktree { checks_ok: true }),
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
        let fleet = Self { svc, hosts, lanes };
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
fn check_runs_of_a_heavy_repo_wait_while_the_slots_are_held() -> Result<()> {
    let fleet = Fleet::new(1)?;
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
    let fleet = Fleet::build(1, 4, None)?;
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
