//! Scheduled agent job lanes: staggered per repo, each in its own worktree, harvested when they end (#27).

use super::{acted, demo_service, finish, DummyWorktree};
use crate::config::{Config, ProviderKind, RepoConfig, ScheduledJobConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::ops::JobRunReport;
use crate::service::DroverService;
use crate::shed::{FakeLaneRunner, LaneRunner};
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

fn agent_job() -> ScheduledJobConfig {
    ScheduledJobConfig {
        kind: "triage".into(),
        interval_secs: None,
        cmd: None,
        prompt: Some("Triage the backlog.".into()),
        enabled: true,
        ratchet: false,
        playbook: None,
    }
}

/// A repo with agent jobs `audit`, `docs` and `triage`, all due.
fn three_jobs(max_job_lanes: usize) -> RepoConfig {
    let job: BTreeMap<String, ScheduledJobConfig> = ["audit", "docs", "triage"]
        .iter()
        .map(|j| ((*j).to_string(), agent_job()))
        .collect();
    RepoConfig {
        job,
        max_job_lanes,
        ..RepoConfig::default()
    }
}

/// `job`'s status in `reports`, if it ran (or was deferred) this pass.
fn status(reports: &[JobRunReport], job: &str) -> Option<String> {
    reports.iter().find(|r| r.job == job).map(|r| r.status.clone())
}

fn spawned_cwds(lanes: &FakeLaneRunner) -> Result<Vec<PathBuf>> {
    lanes.with_state(|s| {
        s.spawned
            .iter()
            .filter(|sp| sp.issue == 0)
            .map(|sp| sp.cwd.clone())
            .collect()
    })
}

fn lane_ended_events(svc: &DroverService) -> Result<Vec<serde_json::Value>> {
    Ok(svc
        .recent_events(Some("demo"), 100)?
        .into_iter()
        .filter(|e| e.kind == "lane-ended")
        .map(|e| e.data)
        .collect())
}

#[test]
fn due_agent_jobs_take_turns_one_lane_per_repo() -> Result<()> {
    let (svc, _host, lanes) = demo_service(three_jobs(1))?;

    let first = svc.run_due_jobs(false, Some("demo"), "test")?;
    assert_eq!(status(&first, "audit").as_deref(), Some("spawned"), "{first:?}");
    assert_eq!(status(&first, "docs").as_deref(), Some("deferred"), "{first:?}");
    assert_eq!(status(&first, "triage").as_deref(), Some("deferred"), "{first:?}");
    assert_eq!(lanes.list_lanes(Some("demo"))?.len(), 1);

    // While `audit` runs, nothing else starts and `audit` is not run again.
    let busy = svc.run_due_jobs(false, Some("demo"), "test")?;
    assert_eq!(status(&busy, "audit"), None, "{busy:?}");
    assert_eq!(status(&busy, "docs").as_deref(), Some("deferred"));
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 1);

    // Once it ends, the next pass harvests it and starts the next due job.
    finish(&lanes, "drv-demo-job-audit", "Filed #12.")?;
    let next = svc.run_due_jobs(false, Some("demo"), "test")?;
    assert_eq!(status(&next, "docs").as_deref(), Some("spawned"), "{next:?}");
    assert_eq!(status(&next, "triage").as_deref(), Some("deferred"));
    let live: Vec<String> = lanes.list_lanes(Some("demo"))?.into_iter().map(|l| l.name).collect();
    assert_eq!(live, vec!["drv-demo-job-docs".to_string()], "audit's lane was closed");
    let ended = lane_ended_events(&svc)?;
    assert!(
        ended
            .iter()
            .any(|d| d.get("job").and_then(|v| v.as_str()) == Some("audit")
                && d.get("tail").and_then(|v| v.as_str()) == Some("Filed #12.")),
        "{ended:?}"
    );
    Ok(())
}

#[test]
fn max_job_lanes_lets_more_jobs_run_at_once() -> Result<()> {
    let (svc, _host, _lanes) = demo_service(three_jobs(2))?;
    let reports = svc.run_due_jobs(false, Some("demo"), "test")?;
    assert_eq!(status(&reports, "audit").as_deref(), Some("spawned"));
    assert_eq!(status(&reports, "docs").as_deref(), Some("spawned"));
    assert_eq!(status(&reports, "triage").as_deref(), Some("deferred"));
    Ok(())
}

#[test]
fn every_job_runs_in_its_own_worktree() -> Result<()> {
    let (svc, _host, lanes) = demo_service(three_jobs(3))?;
    let _ = svc.run_due_jobs(false, Some("demo"), "test")?;
    let cwds = spawned_cwds(&lanes)?;
    let want: Vec<PathBuf> = ["audit", "docs", "triage"]
        .iter()
        .map(|j| PathBuf::from(format!("/tmp/drv-test-job-{j}")))
        .collect();
    assert_eq!(cwds, want);
    Ok(())
}

#[test]
fn no_job_lane_spawns_when_shed_cannot_list_lanes() -> Result<()> {
    let (svc, _host, lanes) = demo_service(three_jobs(1))?;
    lanes.with_state(|s| s.fail_list = true)?;
    let reports = svc.run_due_jobs(false, Some("demo"), "test")?;
    assert!(
        ["audit", "docs", "triage"]
            .iter()
            .all(|j| status(&reports, j).as_deref() == Some("deferred")),
        "{reports:?}"
    );
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 0);
    Ok(())
}

#[test]
fn a_drive_tick_closes_finished_job_lanes() -> Result<()> {
    let (svc, _host, lanes) = demo_service(three_jobs(1))?;
    let _ = svc.run_due_jobs(false, Some("demo"), "test")?;
    finish(&lanes, "drv-demo-job-audit", "done")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&reports, "spawned"), "{reports:?}");
    assert!(
        lanes.list_lanes(Some("demo"))?.is_empty(),
        "the finished job lane was closed"
    );
    assert_eq!(lane_ended_events(&svc)?.len(), 1);

    // A live job lane is left alone.
    let _ = svc.run_due_jobs(false, Some("demo"), "test")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?.len(), 1);
    Ok(())
}

#[test]
fn housekeep_closes_finished_job_lanes_and_keeps_live_worktrees() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-job-hk-test-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let live_wt = tmp.join("demo/job-audit");
    let old_shared = tmp.join("demo/issue-0");
    std::fs::create_dir_all(&live_wt)?;
    std::fs::create_dir_all(&old_shared)?;

    let host = FakeHost::new();
    let lanes = Arc::new(FakeLaneRunner::new());
    let mut repos = BTreeMap::new();
    let _ = repos.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            ..RepoConfig::default()
        },
    );
    let cfg = Config {
        repo: repos,
        work_dir: tmp.clone(),
        derived_data_max_age_hours: 0,
        ..Config::default()
    };
    let host_clone = host.clone();
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        lanes.clone(),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
    );
    let spec = |name: &str, cwd: &PathBuf| crate::shed::SpawnSpec {
        name: name.into(),
        repo: "demo".into(),
        issue: 0,
        role: name.into(),
        cwd: cwd.clone(),
        agent: "claude".into(),
        model: None,
        effort: None,
        account: None,
        prompt: String::new(),
        env: BTreeMap::new(),
        mcp_servers: Vec::new(),
    };
    let _ = lanes.spawn_lane(&spec("drv-demo-job-audit", &live_wt))?;
    let _ = lanes.spawn_lane(&spec("drv-demo-job-docs", &tmp.join("demo/job-docs")))?;
    finish(&lanes, "drv-demo-job-docs", "done")?;

    let rep = svc.housekeep("test")?;
    assert_eq!(rep.harvested_job_lanes, vec!["drv-demo-job-docs".to_string()]);
    assert_eq!(rep.removed_worktrees, vec!["demo/issue-0".to_string()]);
    assert!(live_wt.exists(), "a live job lane's worktree is kept");
    let live: Vec<String> = lanes.list_lanes(Some("demo"))?.into_iter().map(|l| l.name).collect();
    assert_eq!(live, vec!["drv-demo-job-audit".to_string()]);
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn a_harvested_job_lane_tail_is_scrubbed_of_private_names() -> Result<()> {
    let (svc, _host, lanes) = demo_service(RepoConfig {
        private_names: vec!["Acme Corp".into()],
        ..three_jobs(1)
    })?;
    let _ = svc.run_due_jobs(false, Some("demo"), "test")?;
    finish(&lanes, "drv-demo-job-audit", "Filed #3 about Acme Corp billing.")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    let ended = lane_ended_events(&svc)?;
    let tail = ended
        .first()
        .and_then(|d| d.get("tail"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    assert!(tail.contains("Filed #3"), "{ended:?}");
    assert!(!tail.to_lowercase().contains("acme"), "{tail}");
    Ok(())
}
