//! Unit tests for `GET /api/v1/jobs` read model and single-job triggering (#103).

use super::DummyWorktree;
use crate::config::{Config, ProviderKind, RepoConfig, ScheduledJobConfig};
use crate::db::{JobHistory, Store};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{IssueStage, LaneInfo};
use crate::ops::{
    jobs_status_at, list_jobs, next_job_run, JobStatus, RatchetMetricStatus, RATCHET_ERROR_BACKOFF_MAX_SECS,
    RATCHET_ERROR_BACKOFF_SECS,
};
use crate::ratchet::recipe::Better;
use crate::ratchet::store as rstore;
use crate::service::{DroverService, JobStartError, JobsListError};
use crate::shed::{FakeLaneRunner, LaneRunner, SpawnSpec};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

fn find_job<'a>(jobs: &'a [JobStatus], repo: &str, job: &str) -> Result<&'a JobStatus> {
    jobs.iter()
        .find(|j| j.repo == repo && j.job == job)
        .ok_or_else(|| anyhow::anyhow!("missing job {repo}/{job} in {jobs:?}"))
}

fn hist(last_completed_ts: Option<i64>, last_error_ts: Option<i64>, consecutive_errors: u32) -> JobHistory {
    JobHistory {
        last_completed_ts,
        last_error_ts,
        consecutive_errors,
    }
}

#[test]
fn next_job_run_handles_never_scheduled_overdue_and_ratchet_backoff() {
    let now = 1_800_000_000_i64;
    let day = 86_400_u64;
    let week = 7 * day;

    // Never run -> due now.
    assert_eq!(next_job_run(false, day, &JobHistory::default(), now), (true, now));
    assert_eq!(next_job_run(true, week, &JobHistory::default(), now), (true, now));

    // Completed recently -> next_run_at = last_completed_ts + interval_secs, not due.
    assert_eq!(
        next_job_run(false, day, &hist(Some(now - 3600), None, 0), now),
        (false, now - 3600 + 86_400)
    );
    // Completed >= interval ago -> due, next_run_at = now.
    assert_eq!(
        next_job_run(false, day, &hist(Some(now - 86_400), None, 0), now),
        (true, now)
    );

    // Non-ratchet job that only errored retries immediately.
    let errored_once = hist(None, Some(now - 600), 1);
    assert_eq!(next_job_run(false, day, &errored_once, now), (true, now));

    // Ratchet job backs off 1h after 1 error, 2h after 2 errors, capped at 1 day and interval.
    assert_eq!(
        next_job_run(true, week, &errored_once, now),
        (false, now - 600 + RATCHET_ERROR_BACKOFF_SECS)
    );
    assert_eq!(
        next_job_run(true, week, &hist(None, Some(now - 600), 2), now),
        (false, now - 600 + 2 * RATCHET_ERROR_BACKOFF_SECS)
    );
    assert_eq!(
        next_job_run(true, week, &hist(None, Some(now - 600), 10), now),
        (false, now - 600 + RATCHET_ERROR_BACKOFF_MAX_SECS)
    );
    // Past backoff -> due now.
    assert_eq!(
        next_job_run(true, week, &hist(None, Some(now - RATCHET_ERROR_BACKOFF_SECS), 1), now),
        (true, now)
    );
}

#[test]
fn next_job_run_keeps_later_of_completion_and_ratchet_backoff_deadlines() {
    let now = 1_800_000_000_i64;
    let day = 86_400_u64;

    // Forced ratchet failure shortly before normal completion deadline extends next_run_at to the later deadline.
    let forced_failure_late = hist(Some(now - (86_400 - 300)), Some(now - 600), 1);
    let backoff_deadline = now - 600 + RATCHET_ERROR_BACKOFF_SECS;
    assert_eq!(
        next_job_run(true, day, &forced_failure_late, now),
        (false, backoff_deadline)
    );
    assert_eq!(
        next_job_run(true, day, &forced_failure_late, now + 300),
        (false, backoff_deadline)
    );
    assert_eq!(
        next_job_run(true, day, &forced_failure_late, backoff_deadline),
        (true, backoff_deadline)
    );
    // Non-ratchet ignores error backoff and still uses the completion deadline.
    assert_eq!(next_job_run(false, day, &forced_failure_late, now), (false, now + 300));

    // Forced ratchet failure well before normal completion deadline keeps the later completion deadline.
    let forced_failure_early = hist(Some(now - 1_000), Some(now - 600), 1);
    assert_eq!(
        next_job_run(true, day, &forced_failure_early, now),
        (false, now - 1_000 + 86_400)
    );
}

fn status_fixture_config() -> Config {
    let mut cfg = Config::default();
    let mut alpha_jobs = BTreeMap::new();
    alpha_jobs.insert(
        "advisory".into(),
        ScheduledJobConfig {
            kind: "agent".into(),
            interval_secs: Some(43_200),
            prompt: Some("Audit advisories".into()),
            ..ScheduledJobConfig::default()
        },
    );
    cfg.repo.insert(
        "alpha".into(),
        RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "alpha".into(),
            local_nightly: true,
            job: alpha_jobs,
            ..RepoConfig::default()
        },
    );
    cfg.repo.insert(
        "beta".into(),
        RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "beta".into(),
            paused: true,
            ..RepoConfig::default()
        },
    );
    cfg
}

fn seed_non_ratchet_events(store: &Store, now: i64) -> Result<()> {
    store.append_event_at(
        now - 1_000,
        "alpha",
        None,
        "job-nightly",
        "daemon",
        &json!({ "ok": true, "tail": "all green" }),
    )?;
    store.append_event_at(
        now - 100_000,
        "alpha",
        None,
        "job-rethink",
        "daemon",
        &json!({ "kind": "rethink", "status": "pass", "detail": "no subsystem due" }),
    )?;
    store.append_event_at(
        now - 500,
        "alpha",
        None,
        "job-rethink",
        "daemon",
        &json!({ "kind": "rethink", "status": "error", "detail": "host timeout" }),
    )?;
    Ok(())
}

fn seed_speed_app_ratchet_events(store: &Store, now: i64) -> Result<()> {
    let events = [
        (
            now - 10_000,
            None,
            rstore::SEEDED,
            json!({ "job": "speed-app", "metric": "status-ms", "value": 50.0, "unit": "ms", "better": "lower", "sha": "aaa", "host": "mini", "why": "first" }),
        ),
        (
            now - 8_000,
            Some(41),
            rstore::MOVED,
            json!({ "job": "speed-app", "metric": "status-ms", "from": 50.0, "to": 32.5, "unit": "ms", "better": "lower", "sha": "bbb", "host": "mini", "pr": 100 }),
        ),
        (
            now - 9_000,
            None,
            rstore::SEEDED,
            json!({ "job": "speed-app", "metric": "throughput", "value": 1200.0, "unit": "req/s", "better": "higher", "sha": "aaa", "host": "mini", "why": "first" }),
        ),
        (
            now - 4_000,
            None,
            rstore::SLIPPED,
            json!({ "job": "speed-app", "metric": "throughput", "held": 1200.0, "value": 950.0, "band_pct": 5.0, "sha": "ccc", "prs": [101] }),
        ),
        (
            now - 3_000,
            Some(42),
            rstore::RUN,
            json!({ "job": "speed-app", "issue": 42, "playbook": "perf" }),
        ),
        (
            now - 3_000,
            None,
            "job-speed-app",
            json!({ "kind": "ratchet", "status": "filed", "detail": "#42 speed-app: alpha week", "ratchet": true }),
        ),
    ];
    for (ts, issue, kind, payload) in events {
        store.append_event_at(ts, "alpha", issue, kind, "drover", &payload)?;
    }
    drop(store.queue_add("alpha", 42, Some("speed-app: alpha week"), None, "drover")?);
    Ok(())
}

fn seed_other_ratchet_events(store: &Store, now: i64) -> Result<()> {
    // Legacy seeded event without `better` (falls back to built-in recipe -> Better::Lower)
    // plus a merged ratchet issue #19 (should NOT appear as open_issue).
    store.append_event_at(
        now - 20_000,
        "alpha",
        None,
        rstore::SEEDED,
        "drover",
        &json!({
            "job": "shrink", "metric": "src-lines-rust", "value": 12_345.0,
            "unit": "lines", "sha": "ddd", "host": "mini", "why": "first"
        }),
    )?;
    store.append_event_at(
        now - 20_000,
        "alpha",
        Some(19),
        rstore::RUN,
        "drover",
        &json!({ "job": "shrink", "issue": 19, "playbook": "refactor" }),
    )?;
    let mut merged = store.queue_add("alpha", 19, Some("shrink: old"), None, "drover")?;
    merged.stage = IssueStage::Merged;
    store.queue_upsert(&merged)?;
    store.append_event_at(
        now - 2_000,
        "alpha",
        None,
        rstore::JOB_SKIPPED,
        "drover",
        &json!({ "job": "speed-build", "why": "no recipe for no detected language" }),
    )?;
    store.append_event_at(
        now - 2_000,
        "alpha",
        None,
        "job-speed-build",
        "drover",
        &json!({
            "kind": "ratchet", "status": "skipped",
            "detail": "skip: no recipe for no detected language", "ratchet": true
        }),
    )?;
    Ok(())
}

fn assert_alpha_non_ratchet_jobs(alpha: &[JobStatus], now: i64) -> Result<()> {
    let nightly = find_job(alpha, "alpha", "nightly")?;
    assert_eq!(nightly.status, "ok");
    assert_eq!(nightly.last_run_at, Some(now - 1_000));
    assert_eq!(nightly.next_run_at, now - 1_000 + 86_400);
    assert!(!nightly.due);
    assert_eq!(nightly.last_summary.as_deref(), Some("nightly checks green"));
    assert_eq!(nightly.metrics, Vec::<RatchetMetricStatus>::new());

    let rethink = find_job(alpha, "alpha", "rethink")?;
    assert_eq!(rethink.status, "error");
    assert_eq!(rethink.last_run_at, Some(now - 100_000));
    assert_eq!(rethink.next_run_at, now);
    assert!(rethink.due);
    assert_eq!(rethink.last_summary.as_deref(), Some("host timeout"));

    let hotspots = find_job(alpha, "alpha", "hotspots")?;
    assert_eq!(hotspots.status, "running");
    assert!(!hotspots.due);
    assert_eq!(hotspots.active_lane, None);

    let setup = find_job(alpha, "alpha", "setup")?;
    assert_eq!(setup.status, "never");
    assert_eq!(setup.last_run_at, None);
    assert_eq!(setup.next_run_at, now);
    assert!(setup.due);

    let advisory = find_job(alpha, "alpha", "advisory")?;
    assert_eq!(advisory.status, "running");
    assert!(!advisory.builtin);
    assert!(!advisory.ratchet);
    assert_eq!(advisory.interval_secs, 43_200);
    assert_eq!(advisory.active_lane.as_deref(), Some("drv-alpha-job-advisory"));
    assert!(!advisory.due);
    Ok(())
}

fn assert_alpha_ratchet_jobs(alpha: &[JobStatus]) -> Result<()> {
    let speed_app = find_job(alpha, "alpha", "speed-app")?;
    assert!(speed_app.ratchet);
    assert_eq!(speed_app.status, "ok");
    assert_eq!(speed_app.open_issue, Some(42));
    assert_eq!(speed_app.skip_reason, None);
    assert_eq!(
        speed_app.metrics,
        vec![
            RatchetMetricStatus {
                name: "status-ms".into(),
                value: 32.5,
                prev_value: Some(50.0),
                unit: "ms".into(),
                better: Better::Lower,
                slipped: false,
            },
            RatchetMetricStatus {
                name: "throughput".into(),
                value: 1200.0,
                prev_value: None,
                unit: "req/s".into(),
                better: Better::Higher,
                slipped: true,
            },
        ]
    );
    let serialized: Value = serde_json::to_value(&speed_app.metrics)?;
    assert_eq!(
        serialized,
        json!([
            { "name": "status-ms", "value": 32.5, "prev_value": 50.0, "unit": "ms", "better": "lower", "slipped": false },
            { "name": "throughput", "value": 1200.0, "prev_value": null, "unit": "req/s", "better": "higher", "slipped": true }
        ])
    );

    let shrink = find_job(alpha, "alpha", "shrink")?;
    assert_eq!(shrink.open_issue, None, "merged ratchet issue is not open");
    assert_eq!(shrink.metrics.len(), 1);
    assert_eq!(shrink.metrics.first().map(|m| m.better), Some(Better::Lower));
    assert_eq!(shrink.metrics.first().map(|m| m.unit.as_str()), Some("lines"));

    let speed_build = find_job(alpha, "alpha", "speed-build")?;
    assert_eq!(speed_build.status, "skipped");
    assert_eq!(
        speed_build.skip_reason.as_deref(),
        Some("no recipe for no detected language")
    );
    Ok(())
}

#[test]
fn jobs_status_reports_schedule_lanes_open_issue_skip_and_ratchet_metrics() -> Result<()> {
    let cfg = status_fixture_config();
    let store = Store::open_memory()?;
    let now = 1_800_000_000_i64;
    seed_non_ratchet_events(&store, now)?;
    seed_speed_app_ratchet_events(&store, now)?;
    seed_other_ratchet_events(&store, now)?;

    let live_lanes = vec![LaneInfo {
        name: "drv-alpha-job-advisory".into(),
        repo: Some("alpha".into()),
        issue: Some(0),
        role: Some("advisory".into()),
        state: "working".into(),
        cwd: "/tmp/alpha-advisory".into(),
        ..LaneInfo::default()
    }];
    let mut running_jobs = HashSet::new();
    running_jobs.insert(("alpha".to_string(), "hotspots".to_string()));

    let all = jobs_status_at(&store, &cfg, None, &live_lanes, &running_jobs, now)?;
    assert!(all.iter().any(|j| j.repo == "beta" && j.repo_paused && !j.due));

    let alpha = jobs_status_at(&store, &cfg, Some("alpha"), &live_lanes, &running_jobs, now)?;
    assert!(alpha.iter().all(|j| j.repo == "alpha"));
    assert_alpha_non_ratchet_jobs(&alpha, now)?;
    assert_alpha_ratchet_jobs(&alpha)?;
    Ok(())
}

fn test_service_with_cfg(
    cfg: Config,
    wt: Arc<dyn crate::drive::WorktreeManager>,
) -> Result<(Arc<DroverService>, Arc<FakeLaneRunner>)> {
    let lanes = Arc::new(FakeLaneRunner::new());
    let host = FakeHost::new();
    let svc = Arc::new(DroverService::with_components(
        cfg,
        Store::open_memory()?,
        lanes.clone(),
        wt,
        Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
    ));
    Ok((svc, lanes))
}

fn demo_test_service(
    repo_cfg: RepoConfig,
    wt: Arc<dyn crate::drive::WorktreeManager>,
) -> Result<(Arc<DroverService>, Arc<FakeLaneRunner>)> {
    let mut cfg = Config::default();
    cfg.repo.insert("demo".into(), repo_cfg);
    test_service_with_cfg(cfg, wt)
}

fn single_job_test_service_with_worktree(
    wt: Arc<dyn crate::drive::WorktreeManager>,
) -> Result<(Arc<DroverService>, Arc<FakeLaneRunner>)> {
    let mut jobs = BTreeMap::new();
    for name in ["advisory", "audit"] {
        jobs.insert(
            name.to_string(),
            ScheduledJobConfig {
                kind: "agent".into(),
                prompt: Some(format!("Run {name}")),
                ..ScheduledJobConfig::default()
            },
        );
    }
    demo_test_service(
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            max_job_lanes: 1,
            job: jobs,
            ..RepoConfig::default()
        },
        wt,
    )
}

fn single_job_test_service() -> Result<(Arc<DroverService>, Arc<FakeLaneRunner>)> {
    single_job_test_service_with_worktree(Arc::new(DummyWorktree { checks_ok: true }))
}

#[test]
fn begin_single_job_validates_dedupes_and_runs_only_named_job() -> Result<()> {
    let (svc, lanes) = single_job_test_service()?;

    assert!(matches!(
        svc.begin_single_job("nope", "nightly", true, "http"),
        Err(JobStartError::UnknownRepo(_))
    ));
    assert!(matches!(
        svc.begin_single_job("demo", "does-not-exist", true, "http"),
        Err(JobStartError::UnknownJob { .. })
    ));

    let permit = svc
        .begin_single_job("demo", "advisory", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    assert!(matches!(
        svc.begin_single_job("demo", "advisory", true, "http"),
        Err(JobStartError::AlreadyRunning { lane: None, .. })
    ));
    let during = svc.list_jobs_status(Some("demo"))?;
    assert_eq!(find_job(&during, "demo", "advisory")?.status, "running");
    assert_eq!(find_job(&during, "demo", "audit")?.status, "never");

    assert!(matches!(
        svc.begin_single_job("demo", "audit", true, "http"),
        Err(JobStartError::LaneCapReached { max_job_lanes: 1, .. })
    ));
    let other = svc
        .begin_single_job("demo", "nightly", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    drop(other);

    let report = permit.run()?;
    assert_eq!(
        (report.repo.as_str(), report.job.as_str(), report.status.as_str()),
        ("demo", "advisory", "spawned")
    );
    let spawned: Vec<String> = lanes.with_state(|s| s.spawned.iter().map(|sp| sp.name.clone()).collect())?;
    assert_eq!(spawned, vec!["drv-demo-job-advisory".to_string()]);
    let event_kinds: Vec<String> = svc
        .recent_events(Some("demo"), 20)?
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(event_kinds, vec!["job-advisory".to_string()]);

    assert!(matches!(
        svc.begin_single_job("demo", "advisory", true, "http"),
        Err(JobStartError::AlreadyRunning { lane: Some(ref l), .. }) if l == "drv-demo-job-advisory"
    ));
    let after = svc.list_jobs_status(Some("demo"))?;
    let adv = find_job(&after, "demo", "advisory")?;
    assert_eq!(adv.status, "running");
    assert_eq!(adv.active_lane.as_deref(), Some("drv-demo-job-advisory"));
    Ok(())
}

/// Worktree manager that gates `prepare_job` for a chosen job name and tracks concurrent entries.
struct GatedJobWorktree {
    target_job: String,
    entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    active: std::sync::atomic::AtomicUsize,
    max_concurrent: std::sync::atomic::AtomicUsize,
    calls: std::sync::Mutex<Vec<String>>,
}

impl GatedJobWorktree {
    fn new(target_job: &str) -> (Arc<Self>, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let wt = Arc::new(Self {
            target_job: target_job.to_string(),
            entered: std::sync::Mutex::new(Some(entered_tx)),
            release: std::sync::Mutex::new(release_rx),
            active: std::sync::atomic::AtomicUsize::new(0),
            max_concurrent: std::sync::atomic::AtomicUsize::new(0),
            calls: std::sync::Mutex::new(Vec::new()),
        });
        (wt, entered_rx, release_tx)
    }

    fn calls(&self) -> Result<Vec<String>> {
        self.calls
            .lock()
            .map(|g| g.clone())
            .map_err(|_| anyhow::anyhow!("poisoned"))
    }
}

impl crate::drive::WorktreeManager for GatedJobWorktree {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<std::path::PathBuf> {
        Ok(std::env::temp_dir())
    }
    fn run_checks(&self, _: &std::path::Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, job: &str) -> Result<std::path::PathBuf> {
        self.calls
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned"))?
            .push(job.to_string());
        if job == self.target_job {
            let cur = self.active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(cur, std::sync::atomic::Ordering::SeqCst);
            let entered = self.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))?.take();
            if let Some(tx) = entered {
                tx.send(())?;
                let rx = self.release.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
                rx.recv_timeout(std::time::Duration::from_secs(30))?;
            }
            self.active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(std::env::temp_dir())
    }
}

fn gated_non_ratchet_service(
    wt: Arc<dyn crate::drive::WorktreeManager>,
) -> Result<(Arc<DroverService>, Arc<FakeLaneRunner>)> {
    let mut jobs = BTreeMap::new();
    for name in ["rethink", "hotspots", "setup"] {
        jobs.insert(
            name.to_string(),
            ScheduledJobConfig {
                enabled: false,
                ..ScheduledJobConfig::default()
            },
        );
    }
    jobs.insert(
        "lint".to_string(),
        ScheduledJobConfig {
            kind: "cmd".into(),
            cmd: Some("true".into()),
            ..ScheduledJobConfig::default()
        },
    );
    demo_test_service(
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            local_nightly: true,
            nightly_cmd: Some("true".into()),
            job: jobs,
            ..RepoConfig::default()
        },
        wt,
    )
}

#[test]
fn scheduled_and_manual_non_ratchet_jobs_share_reservation_without_concurrent_worktree_use() -> Result<()> {
    // 1. Scheduled `nightly` blocks manual `begin_single_job` and a second scheduled tick.
    let (wt, entered_rx, release_tx) = GatedJobWorktree::new("nightly");
    let (svc, _) = gated_non_ratchet_service(wt.clone())?;

    let svc_bg = Arc::clone(&svc);
    let scheduled = std::thread::spawn(move || svc_bg.run_due_non_ratchet_jobs(false, Some("demo"), "daemon"));
    entered_rx.recv_timeout(std::time::Duration::from_secs(10))?;

    let status_during = svc.list_jobs_status(Some("demo"))?;
    assert_eq!(find_job(&status_during, "demo", "nightly")?.status, "running");
    assert!(matches!(
        svc.begin_single_job("demo", "nightly", true, "http"),
        Err(JobStartError::AlreadyRunning { lane: None, .. })
    ));
    let concurrent_tick = svc.run_due_non_ratchet_jobs(false, Some("demo"), "daemon-2")?;
    let nightly_deferred = concurrent_tick
        .iter()
        .find(|r| r.job == "nightly")
        .ok_or_else(|| anyhow::anyhow!("expected deferred nightly report in {concurrent_tick:?}"))?;
    assert_eq!(nightly_deferred.status, "deferred");

    release_tx.send(())?;
    let sched_reports = scheduled
        .join()
        .map_err(|_| anyhow::anyhow!("scheduled thread panicked"))??;
    assert!(
        sched_reports.iter().any(|r| r.job == "nightly" && r.status == "pass"),
        "{sched_reports:?}"
    );
    assert_eq!(wt.max_concurrent.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(wt.calls()?.iter().filter(|j| j.as_str() == "nightly").count(), 1);

    // 2. Manual `begin_single_job` on a `cmd` job blocks scheduled `run_due_non_ratchet_jobs` from entering it.
    let (wt2, _, _) = GatedJobWorktree::new("never-gated");
    let (svc2, _) = gated_non_ratchet_service(wt2.clone())?;
    let manual_lint = svc2
        .begin_single_job("demo", "lint", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let tick_while_manual = svc2.run_due_non_ratchet_jobs(false, Some("demo"), "daemon")?;
    let lint_rep = tick_while_manual
        .iter()
        .find(|r| r.job == "lint")
        .ok_or_else(|| anyhow::anyhow!("expected deferred lint report in {tick_while_manual:?}"))?;
    assert_eq!(lint_rep.status, "deferred");
    assert_eq!(
        wt2.calls()?.iter().filter(|j| j.as_str() == "lint").count(),
        0,
        "scheduled run must not touch lint worktree while manual permit is held"
    );

    let manual_rep = manual_lint.run()?;
    assert_eq!(manual_rep.status, "pass");
    assert_eq!(wt2.calls()?.iter().filter(|j| j.as_str() == "lint").count(), 1);
    Ok(())
}

#[test]
fn forced_single_job_respects_max_job_lanes() -> Result<()> {
    let (wt, _entered, _release) = GatedJobWorktree::new("__none__");
    let (svc, lanes) = single_job_test_service_with_worktree(wt)?;
    let first = svc
        .begin_single_job("demo", "advisory", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .run()?;
    assert_eq!(first.status, "spawned");

    let cap_err = svc.begin_single_job("demo", "audit", true, "http").err();
    assert!(
        matches!(
            cap_err,
            Some(JobStartError::LaneCapReached {
                max_job_lanes: 1,
                ref running,
                ..
            }) if running == &vec!["drv-demo-job-advisory".to_string()]
        ),
        "manual POST past max_job_lanes must reject up front with LaneCapReached: {cap_err:?}"
    );
    // Non-agent jobs are not subject to max_job_lanes and still start cleanly.
    let nightly = svc
        .begin_single_job("demo", "nightly", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .run()?;
    assert_eq!(nightly.status, "pass");
    let spawned: Vec<String> = lanes.with_state(|s| s.spawned.iter().map(|sp| sp.name.clone()).collect())?;
    assert_eq!(spawned, vec!["drv-demo-job-advisory".to_string()]);
    Ok(())
}

#[test]
fn concurrent_forced_single_jobs_serialize_on_max_job_lanes() -> Result<()> {
    let (wt, entered_rx, release_tx) = GatedJobWorktree::new("advisory");
    let (svc, lanes) = single_job_test_service_with_worktree(wt)?;

    let p1 = svc
        .begin_single_job("demo", "advisory", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let cap_err = svc.begin_single_job("demo", "audit", true, "http").err();
    assert!(
        matches!(
            cap_err,
            Some(JobStartError::LaneCapReached {
                max_job_lanes: 1,
                ref running,
                ..
            }) if running == &vec!["drv-demo-job-advisory".to_string()]
        ),
        "in-flight manual agent permit must reserve its max_job_lanes slot: {cap_err:?}"
    );

    let t1 = std::thread::spawn(move || p1.run());
    entered_rx.recv_timeout(std::time::Duration::from_secs(10))?;

    // A concurrent scheduled tick must NOT stall behind `p1`'s slow worktree preparation, yet must still see
    // `p1`'s agent slot reservation and defer `audit` instead of stealing the slot.
    let svc_sched = Arc::clone(&svc);
    let (sched_done_tx, sched_done_rx) = std::sync::mpsc::channel();
    let t_sched = std::thread::spawn(move || -> Result<_> {
        let res = svc_sched.run_due_non_ratchet_jobs(false, Some("demo"), "daemon");
        sched_done_tx.send(())?;
        res
    });
    sched_done_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .map_err(|e| anyhow::anyhow!("scheduled tick blocked behind worktree preparation: {e}"))?;
    let sched_reports = t_sched.join().map_err(|_| anyhow::anyhow!("t_sched panicked"))??;
    assert!(
        sched_reports.iter().any(|r| r.job == "audit" && r.status == "deferred"),
        "{sched_reports:?}"
    );
    release_tx.send(())?;

    let r1 = t1.join().map_err(|_| anyhow::anyhow!("t1 panicked"))??;
    assert_eq!(r1.status, "spawned");
    let spawned: Vec<String> = lanes.with_state(|s| s.spawned.iter().map(|sp| sp.name.clone()).collect())?;
    assert_eq!(spawned, vec!["drv-demo-job-advisory".to_string()]);
    Ok(())
}

#[test]
fn external_lane_race_during_manual_run_records_error_instead_of_silently_deferring() -> Result<()> {
    let (svc, lanes) = single_job_test_service()?;
    let permit = svc
        .begin_single_job("demo", "audit", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Simulate an external CLI process spawning a job lane after begin_single_job returned 202.
    lanes.with_state(|s| {
        s.lanes.insert(
            "drv-demo-job-advisory".into(),
            LaneInfo {
                name: "drv-demo-job-advisory".into(),
                repo: Some("demo".into()),
                issue: Some(0),
                role: Some("advisory".into()),
                state: "working".into(),
                cwd: "/tmp/job-advisory".into(),
                ..LaneInfo::default()
            },
        );
    })?;
    let rep = permit.run()?;
    assert_eq!(rep.status, "error", "manual run must not silently defer: {rep:?}");
    let status = svc.list_jobs_status(Some("demo"))?;
    let audit = find_job(&status, "demo", "audit")?;
    assert_eq!(audit.status, "error", "{audit:?}");
    assert!(
        audit.last_summary.as_deref().is_some_and(|s| s.contains("job lane")),
        "{audit:?}"
    );
    Ok(())
}

/// RAII temp directory so `housekeep` tests never touch the host `Config::default().work_dir`.
struct TempWorkDir(std::path::PathBuf);

impl TempWorkDir {
    fn new(label: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("drover-jobs-api-{}-{label}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// Wraps `FakeLaneRunner` and pauses the first `read_lane` call on `target_lane` (after `list_lanes`,
/// right before `close_lane` in `harvest_job_lanes`) to expose stale-harvest races.
struct GatedReadLaneRunner {
    inner: Arc<FakeLaneRunner>,
    target_lane: String,
    entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl GatedReadLaneRunner {
    fn new(
        inner: Arc<FakeLaneRunner>,
        target_lane: &str,
    ) -> (Arc<Self>, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let runner = Arc::new(Self {
            inner,
            target_lane: target_lane.to_string(),
            entered: std::sync::Mutex::new(Some(entered_tx)),
            release: std::sync::Mutex::new(release_rx),
        });
        (runner, entered_rx, release_tx)
    }
}

impl LaneRunner for GatedReadLaneRunner {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        self.inner.list_lanes(repo)
    }

    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        self.inner.spawn_lane(spec)
    }

    fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
        if name == self.target_lane {
            let entered = self.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))?.take();
            if let Some(tx) = entered {
                tx.send(())?;
                let rx = self.release.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
                rx.recv_timeout(std::time::Duration::from_secs(30))?;
            }
        }
        self.inner.read_lane(name, lines)
    }

    fn close_lane(&self, name: &str) -> Result<()> {
        self.inner.close_lane(name)
    }

    fn send_lane(&self, name: &str, text: &str) -> Result<()> {
        self.inner.send_lane(name, text)
    }
}

fn harvest_race_service(label: &str, runner: Arc<dyn LaneRunner>) -> Result<(Arc<DroverService>, TempWorkDir)> {
    let tmp = TempWorkDir::new(label)?;
    let mut jobs = BTreeMap::new();
    for name in ["rethink", "hotspots", "setup"] {
        jobs.insert(
            name.to_string(),
            ScheduledJobConfig {
                enabled: false,
                ..ScheduledJobConfig::default()
            },
        );
    }
    jobs.insert(
        "advisory".to_string(),
        ScheduledJobConfig {
            kind: "agent".into(),
            interval_secs: Some(86_400),
            prompt: Some("Audit advisories".into()),
            ..ScheduledJobConfig::default()
        },
    );
    let mut repos = BTreeMap::new();
    repos.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            max_job_lanes: 1,
            job: jobs,
            ..RepoConfig::default()
        },
    );
    let cfg = Config {
        repo: repos,
        work_dir: tmp.0.clone(),
        derived_data_max_age_hours: 0,
        ..Config::default()
    };
    let host = FakeHost::new();
    let svc = Arc::new(DroverService::with_components(
        cfg,
        Store::open_memory()?,
        runner,
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    ));
    Ok((svc, tmp))
}

#[derive(Clone, Copy)]
enum HarvestEntrypoint {
    RunDueNonRatchet,
    DriveNow,
    Housekeep,
}

impl HarvestEntrypoint {
    fn run(self, svc: &DroverService) -> Result<()> {
        match self {
            Self::RunDueNonRatchet => drop(svc.run_due_non_ratchet_jobs(false, Some("demo"), "daemon")?),
            Self::DriveNow => drop(svc.drive_now(Some("demo"), "daemon")?),
            Self::Housekeep => drop(svc.housekeep("daemon")?),
        }
        Ok(())
    }
}

fn set_lane_state(lanes: &FakeLaneRunner, lane_name: &str, state: &str, exit: Option<i32>, tail: &str) -> Result<()> {
    lanes.with_state(|s| {
        if let Some(lane) = s.lanes.get_mut(lane_name) {
            lane.state = state.into();
            lane.exit = exit;
        }
        s.tails.insert(lane_name.into(), tail.into());
    })
}

fn spawn_advisory_job(svc: &Arc<DroverService>, ctx: &str) -> Result<()> {
    let rep = svc
        .begin_single_job("demo", "advisory", true, "http")
        .map_err(|e| anyhow::anyhow!("{ctx}: {e}"))?
        .run()?;
    assert_eq!(rep.status, "spawned", "{ctx}: {rep:?}");
    Ok(())
}

type PausedHarvest = (
    Arc<DroverService>,
    Arc<FakeLaneRunner>,
    TempWorkDir,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<Result<()>>,
);

fn start_paused_harvest(label: &str, entry: HarvestEntrypoint) -> Result<PausedHarvest> {
    let lane_name = "drv-demo-job-advisory";
    let fake_lanes = Arc::new(FakeLaneRunner::new());
    let (gated_lanes, entered_rx, release_tx) = GatedReadLaneRunner::new(Arc::clone(&fake_lanes), lane_name);
    let (svc, tmp) = harvest_race_service(label, gated_lanes)?;

    // Initial run spawns `drv-demo-job-advisory`, which then finishes so the next harvest wants to close it.
    spawn_advisory_job(&svc, label)?;
    set_lane_state(&fake_lanes, lane_name, "done", Some(0), "first run finished")?;

    let svc_harvest = Arc::clone(&svc);
    let t_harvest = std::thread::spawn(move || entry.run(&svc_harvest));
    entered_rx.recv_timeout(std::time::Duration::from_secs(10))?;
    Ok((svc, fake_lanes, tmp, release_tx, t_harvest))
}

fn assert_stale_harvest_keeps_new_lane(label: &str, entry: HarvestEntrypoint) -> Result<()> {
    let lane_name = "drv-demo-job-advisory";
    let (svc, fake_lanes, _tmp, release_tx, t_harvest) = start_paused_harvest(label, entry)?;

    // While the harvester has listed the finished lane and is paused before closing it, start a manual run.
    let manual_permit = svc
        .begin_single_job("demo", "advisory", true, "http")
        .map_err(|e| anyhow::anyhow!("{label}: {e}"))?;
    let (manual_started_tx, manual_started_rx) = std::sync::mpsc::channel();
    let (manual_done_tx, manual_done_rx) = std::sync::mpsc::channel();
    let t_manual = std::thread::spawn(move || -> Result<_> {
        manual_started_tx.send(())?;
        let res = manual_permit.run();
        manual_done_tx.send(())?;
        res
    });
    manual_started_rx.recv_timeout(std::time::Duration::from_secs(10))?;
    assert!(
        manual_done_rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err(),
        "{label}: manual spawn must serialize behind in-flight harvest"
    );
    assert_eq!(
        fake_lanes.with_state(|s| s.spawned.len())?,
        1,
        "{label}: manual spawn must not replace lane while harvest is in flight"
    );

    release_tx.send(())?;
    t_harvest
        .join()
        .map_err(|_| anyhow::anyhow!("{label}: harvest thread panicked"))??;
    manual_done_rx.recv_timeout(std::time::Duration::from_secs(10))?;
    let manual_rep = t_manual
        .join()
        .map_err(|_| anyhow::anyhow!("{label}: manual thread panicked"))??;
    assert_eq!(manual_rep.status, "spawned", "{label}: {manual_rep:?}");

    let remaining = fake_lanes.list_lanes(Some("demo"))?;
    assert_eq!(
        remaining.len(),
        1,
        "{label}: newly spawned lane must survive concurrent harvest: {remaining:?}"
    );
    assert!(
        remaining.iter().all(|l| l.name == lane_name && l.is_live()),
        "{label}: {remaining:?}"
    );
    assert_eq!(fake_lanes.with_state(|s| s.spawned.len())?, 2, "{label}");
    let ended_count = svc
        .recent_events(Some("demo"), 50)?
        .into_iter()
        .filter(|e| e.kind == "lane-ended")
        .count();
    assert_eq!(ended_count, 1, "{label}: only the old finished lane may be harvested");
    Ok(())
}

#[test]
fn stale_harvest_never_closes_concurrently_spawned_job_lane() -> Result<()> {
    for (label, entry) in [
        ("run-due", HarvestEntrypoint::RunDueNonRatchet),
        ("drive-now", HarvestEntrypoint::DriveNow),
        ("housekeep", HarvestEntrypoint::Housekeep),
    ] {
        assert_stale_harvest_keeps_new_lane(label, entry)?;
    }
    Ok(())
}

fn assert_nonzero_exit_before_and_after_harvest(svc: &Arc<DroverService>, lanes: &FakeLaneRunner) -> Result<()> {
    let lane_name = "drv-demo-job-advisory";
    spawn_advisory_job(svc, "nonzero")?;
    assert_eq!(
        find_job(&svc.list_jobs_status(Some("demo"))?, "demo", "advisory")?.status,
        "running"
    );

    set_lane_state(lanes, lane_name, "exited", Some(1), "cargo audit failed\n")?;
    let pre_harvest = svc.list_jobs_status(Some("demo"))?;
    let adv_pre = find_job(&pre_harvest, "demo", "advisory")?;
    assert_eq!(
        adv_pre.status, "error",
        "unharvested nonzero exit must report error: {adv_pre:?}"
    );
    assert_eq!(adv_pre.active_lane, None);
    assert!(
        adv_pre.last_summary.as_deref().is_some_and(|s| s.contains('1')),
        "{adv_pre:?}"
    );

    let _ = svc.drive_now(Some("demo"), "daemon")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?, Vec::new());
    let post_harvest = svc.list_jobs_status(Some("demo"))?;
    let adv_post = find_job(&post_harvest, "demo", "advisory")?;
    assert_eq!(
        adv_post.status, "error",
        "harvested nonzero exit must report error: {adv_post:?}"
    );
    assert_eq!(adv_post.active_lane, None);
    assert!(
        adv_post
            .last_summary
            .as_deref()
            .is_some_and(|s| s.contains("exit 1") && s.contains("cargo audit failed")),
        "{adv_post:?}"
    );
    Ok(())
}

fn assert_clean_run_recovers_status(svc: &Arc<DroverService>, lanes: &FakeLaneRunner) -> Result<()> {
    spawn_advisory_job(svc, "clean")?;
    assert_eq!(
        find_job(&svc.list_jobs_status(Some("demo"))?, "demo", "advisory")?.status,
        "running"
    );
    set_lane_state(lanes, "drv-demo-job-advisory", "done", Some(0), "no advisories found\n")?;
    let _ = svc.drive_now(Some("demo"), "daemon")?;
    let after_ok = svc.list_jobs_status(Some("demo"))?;
    let adv_ok = find_job(&after_ok, "demo", "advisory")?;
    assert_eq!(adv_ok.status, "ok", "{adv_ok:?}");
    assert!(
        adv_ok
            .last_summary
            .as_deref()
            .is_some_and(|s| s.contains("no advisories found")),
        "{adv_ok:?}"
    );
    Ok(())
}

fn assert_stalled_run_harvested_as_error(svc: &Arc<DroverService>, lanes: &FakeLaneRunner) -> Result<()> {
    let lane_name = "drv-demo-job-advisory";
    spawn_advisory_job(svc, "stalled")?;
    lanes.with_state(|s| {
        s.tails.insert(lane_name.into(), String::new());
    })?;
    svc.with_store_ro(|s| s.lane_watch_backdate(lane_name, 400))??;
    let _ = svc.drive_now(Some("demo"), "daemon")?;
    assert_eq!(
        lanes.list_lanes(Some("demo"))?,
        Vec::new(),
        "stalled lane must be harvested"
    );
    let after_stall = svc.list_jobs_status(Some("demo"))?;
    let adv_stall = find_job(&after_stall, "demo", "advisory")?;
    assert_eq!(
        adv_stall.status, "error",
        "stalled job must report error: {adv_stall:?}"
    );
    assert_eq!(adv_stall.active_lane, None);
    assert!(
        adv_stall.last_summary.as_deref().is_some_and(|s| s.contains("stalled")),
        "{adv_stall:?}"
    );
    Ok(())
}

fn seed_newer_spawn_after_old_failure(store: &Store, now: i64) -> Result<()> {
    let events = [
        (
            now - 300,
            "job-advisory",
            json!({ "kind": "agent", "status": "spawned", "detail": "drv-alpha-job-advisory" }),
        ),
        (
            now - 200,
            "lane-ended",
            json!({ "lane": "drv-alpha-job-advisory", "job": "advisory", "state": "exited", "exit": 1, "tail": "old failure" }),
        ),
        (
            now - 50,
            "job-advisory",
            json!({ "kind": "agent", "status": "spawned", "detail": "drv-alpha-job-advisory" }),
        ),
    ];
    for (ts, kind, payload) in events {
        store.append_event_at(ts, "alpha", None, kind, "daemon", &payload)?;
    }
    Ok(())
}

fn assert_older_failed_lane_ended_does_not_poison_newer_spawn() -> Result<()> {
    let store = Store::open_memory()?;
    let cfg = status_fixture_config();
    let now = 1_800_000_000_i64;
    seed_newer_spawn_after_old_failure(&store, now)?;
    let live = LaneInfo {
        name: "drv-alpha-job-advisory".into(),
        repo: Some("alpha".into()),
        issue: Some(0),
        role: Some("advisory".into()),
        state: "working".into(),
        ..LaneInfo::default()
    };
    let running_adv = find_job(
        &jobs_status_at(
            &store,
            &cfg,
            Some("alpha"),
            std::slice::from_ref(&live),
            &HashSet::new(),
            now,
        )?,
        "alpha",
        "advisory",
    )?
    .clone();
    assert_eq!(running_adv.status, "running", "{running_adv:?}");
    assert_ne!(running_adv.last_summary.as_deref(), Some("exit 1: old failure"));

    let clean_done = LaneInfo {
        state: "done".into(),
        exit: Some(0),
        ..live
    };
    let done_adv = find_job(
        &jobs_status_at(&store, &cfg, Some("alpha"), &[clean_done], &HashSet::new(), now)?,
        "alpha",
        "advisory",
    )?
    .clone();
    assert_eq!(done_adv.status, "ok", "{done_adv:?}");

    // Without a live/finished lane in Shed or a correlated lane-ended event, an unconfirmed spawn must not claim ok.
    let missing_adv = find_job(
        &jobs_status_at(&store, &cfg, Some("alpha"), &[], &HashSet::new(), now)?,
        "alpha",
        "advisory",
    )?
    .clone();
    assert_eq!(missing_adv.status, "error", "{missing_adv:?}");
    assert!(
        missing_adv
            .last_summary
            .as_deref()
            .is_some_and(|s| s.contains("without confirmation")),
        "{missing_adv:?}"
    );
    Ok(())
}

#[test]
fn agent_job_status_reports_nonzero_exit_and_stalled_termination_correlated_with_latest_spawn() -> Result<()> {
    let (svc, lanes) = single_job_test_service()?;
    assert_nonzero_exit_before_and_after_harvest(&svc, &lanes)?;
    assert_clean_run_recovers_status(&svc, &lanes)?;
    assert_stalled_run_harvested_as_error(&svc, &lanes)?;
    assert_older_failed_lane_ended_does_not_poison_newer_spawn()?;
    Ok(())
}

fn demo_config_with_job(name: &str, job: ScheduledJobConfig, local_nightly: bool) -> Config {
    let mut cfg = Config::default();
    let mut jobs = BTreeMap::new();
    jobs.insert(name.to_string(), job);
    cfg.repo.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            local_nightly,
            nightly_cmd: local_nightly.then(|| "true".into()),
            job: jobs,
            ..RepoConfig::default()
        },
    );
    cfg
}

fn assert_config_validate_rejects_reserved_jobs() -> Result<()> {
    let nightly_cfg = demo_config_with_job(
        "nightly",
        ScheduledJobConfig {
            kind: "cmd".into(),
            cmd: Some("echo wrong-custom-nightly".into()),
            ..ScheduledJobConfig::default()
        },
        true,
    );
    let err = nightly_cfg
        .validate()
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected Config::validate to reject [repo.demo.job.nightly]"))?;
    let msg = format!("{err:#}");
    assert!(msg.contains("nightly") && msg.contains("local_nightly"), "{msg}");

    let ratchet_cfg = demo_config_with_job(
        "rethink",
        ScheduledJobConfig {
            ratchet: true,
            ..ScheduledJobConfig::default()
        },
        false,
    );
    let ratchet_err = ratchet_cfg
        .validate()
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected Config::validate to reject ratchet=true on rethink"))?;
    assert!(format!("{ratchet_err:#}").contains("rethink"), "{ratchet_err:#}");
    Ok(())
}

fn unvalidated_nightly_override_repo_config() -> RepoConfig {
    let mut jobs = BTreeMap::new();
    for name in ["rethink", "hotspots", "setup"] {
        jobs.insert(
            name.to_string(),
            ScheduledJobConfig {
                enabled: false,
                ..ScheduledJobConfig::default()
            },
        );
    }
    jobs.insert(
        "nightly".to_string(),
        ScheduledJobConfig {
            kind: "cmd".into(),
            cmd: Some("false".into()),
            ratchet: true,
            ..ScheduledJobConfig::default()
        },
    );
    RepoConfig {
        provider: ProviderKind::Forgejo,
        slug: "example/demo".into(),
        local_nightly: true,
        nightly_cmd: Some("true".into()),
        job: jobs,
        ..RepoConfig::default()
    }
}

fn assert_unvalidated_nightly_stays_unique_across_list_and_dispatch() -> Result<()> {
    let rcfg = unvalidated_nightly_override_repo_config();
    let mut mem_cfg = Config::default();
    mem_cfg.repo.insert("demo".to_string(), rcfg.clone());

    let listed = list_jobs(&mem_cfg, Some("demo"))?;
    let nightly_listed: Vec<_> = listed.iter().filter(|j| j.job == "nightly").collect();
    assert_eq!(nightly_listed.len(), 1, "nightly must not appear twice: {listed:?}");
    let nl = nightly_listed
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing nightly"))?;
    assert!(nl.builtin && !nl.ratchet && nl.kind == "nightly", "{nl:?}");

    let ratchet_names: Vec<String> = crate::ratchet::job::all_ratchet_jobs(&rcfg)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert!(!ratchet_names.iter().any(|n| n == "nightly"), "{ratchet_names:?}");

    let (wt, _, _) = GatedJobWorktree::new("never-gated");
    let (svc, _) = demo_test_service(rcfg, wt)?;
    let statuses = svc.list_jobs_status(Some("demo"))?;
    assert_eq!(
        statuses.iter().filter(|j| j.job == "nightly").count(),
        1,
        "status list must not duplicate nightly: {statuses:?}"
    );

    let sched = svc.run_due_non_ratchet_jobs(false, Some("demo"), "daemon")?;
    let nightly_sched: Vec<_> = sched.iter().filter(|r| r.job == "nightly").collect();
    assert_eq!(
        nightly_sched.len(),
        1,
        "scheduled tick must run nightly once: {sched:?}"
    );
    assert_eq!(nightly_sched.first().map(|r| r.status.as_str()), Some("pass"));

    let manual = svc
        .begin_single_job("demo", "nightly", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .run()?;
    assert_eq!(
        manual.status, "pass",
        "manual POST must run built-in nightly: {manual:?}"
    );
    assert_eq!(manual.detail, "nightly checks green");
    Ok(())
}

#[test]
fn configured_nightly_job_is_rejected_and_unique_across_list_and_dispatch() -> Result<()> {
    assert_config_validate_rejects_reserved_jobs()?;
    assert_unvalidated_nightly_stays_unique_across_list_and_dispatch()?;
    Ok(())
}

/// Wraps `FakeLaneRunner` so tests can fail `list_lanes` or pause right after a `list_lanes` snapshot.
struct HookedListLaneRunner {
    inner: Arc<FakeLaneRunner>,
    fail_list: std::sync::atomic::AtomicBool,
    post_list_gate: std::sync::Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    list_calls: std::sync::atomic::AtomicUsize,
}

impl HookedListLaneRunner {
    fn new(inner: Arc<FakeLaneRunner>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_list: std::sync::atomic::AtomicBool::new(false),
            post_list_gate: std::sync::Mutex::new(None),
            list_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

impl LaneRunner for HookedListLaneRunner {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        self.list_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail_list.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(anyhow::anyhow!("shed socket unavailable"));
        }
        let res = self.inner.list_lanes(repo);
        let gate = self
            .post_list_gate
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned"))?
            .take();
        if let Some((entered_tx, proceed_rx)) = gate {
            entered_tx.send(())?;
            proceed_rx.recv_timeout(std::time::Duration::from_secs(30))?;
        }
        res
    }

    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        self.inner.spawn_lane(spec)
    }

    fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
        self.inner.read_lane(name, lines)
    }

    fn close_lane(&self, name: &str) -> Result<()> {
        self.inner.close_lane(name)
    }

    fn send_lane(&self, name: &str, text: &str) -> Result<()> {
        self.inner.send_lane(name, text)
    }
}

#[test]
fn shed_list_failure_is_surfaced_for_jobs_status_and_begin_single_job() -> Result<()> {
    let fake = Arc::new(FakeLaneRunner::new());
    let runner = HookedListLaneRunner::new(Arc::clone(&fake));
    let (svc, _tmp) = harvest_race_service("shed-fail", runner.clone())?;
    spawn_advisory_job(&svc, "before-shed-fail")?;
    assert_eq!(
        find_job(&svc.list_jobs_status(Some("demo"))?, "demo", "advisory")?.status,
        "running"
    );

    runner.fail_list.store(true, std::sync::atomic::Ordering::SeqCst);

    let list_err = svc.list_jobs_status(Some("demo")).err();
    assert!(
        matches!(list_err, Some(JobsListError::Internal(ref msg)) if msg.contains("shed socket unavailable")),
        "list_jobs_status must surface Shed list failure instead of reporting ok: {list_err:?}"
    );
    let start_err = svc.begin_single_job("demo", "advisory", true, "http").err();
    assert!(
        matches!(start_err, Some(JobStartError::Internal(ref msg)) if msg.contains("shed socket unavailable")),
        "begin_single_job must surface Shed list failure instead of bypassing live-lane conflict: {start_err:?}"
    );
    assert!(matches!(
        svc.list_jobs_status(Some("missing")),
        Err(JobsListError::UnknownRepo(ref r)) if r == "missing"
    ));
    Ok(())
}

fn prepare_nonblocking_service(
    wt: Arc<dyn crate::drive::WorktreeManager>,
) -> Result<(Arc<DroverService>, Arc<FakeLaneRunner>, TempWorkDir)> {
    let tmp = TempWorkDir::new("prepare-nonblocking")?;
    let mut alpha_jobs = BTreeMap::new();
    for name in ["rethink", "hotspots", "setup"] {
        alpha_jobs.insert(
            name.to_string(),
            ScheduledJobConfig {
                enabled: false,
                ..ScheduledJobConfig::default()
            },
        );
    }
    alpha_jobs.insert(
        "advisory".to_string(),
        ScheduledJobConfig {
            kind: "agent".into(),
            prompt: Some("Audit advisories".into()),
            ..ScheduledJobConfig::default()
        },
    );
    let mut repos = BTreeMap::new();
    repos.insert(
        "alpha".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/alpha".into(),
            max_job_lanes: 1,
            job: alpha_jobs,
            ..RepoConfig::default()
        },
    );
    repos.insert(
        "beta".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/beta".into(),
            ..RepoConfig::default()
        },
    );
    let cfg = Config {
        repo: repos,
        work_dir: tmp.0.clone(),
        derived_data_max_age_hours: 0,
        ..Config::default()
    };
    let (svc, lanes) = test_service_with_cfg(cfg, wt)?;
    Ok((svc, lanes, tmp))
}

#[test]
fn agent_worktree_prepare_does_not_block_unrelated_drive_and_revalidates_before_spawn() -> Result<()> {
    let (wt, entered_rx, release_tx) = GatedJobWorktree::new("advisory");
    let (svc, lanes, _tmp) = prepare_nonblocking_service(wt)?;

    let permit = svc
        .begin_single_job("alpha", "advisory", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let t_spawn = std::thread::spawn(move || permit.run());
    entered_rx.recv_timeout(std::time::Duration::from_secs(10))?;

    // Unrelated repo drive and housekeeping must not stall while `alpha/advisory` is stuck in `prepare_job`.
    let svc_drive = Arc::clone(&svc);
    let (drive_done_tx, drive_done_rx) = std::sync::mpsc::channel();
    let t_drive = std::thread::spawn(move || -> Result<()> {
        let _ = svc_drive.drive_now(Some("beta"), "daemon")?;
        let _ = svc_drive.housekeep("daemon")?;
        drive_done_tx.send(())?;
        Ok(())
    });
    drive_done_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .map_err(|e| anyhow::anyhow!("unrelated drive_now/housekeep stalled on agent prepare_job: {e}"))?;
    t_drive.join().map_err(|_| anyhow::anyhow!("t_drive panicked"))??;

    // While `alpha/advisory` is still in `prepare_job`, simulate an external process filling `alpha`'s cap.
    lanes.with_state(|s| {
        s.lanes.insert(
            "drv-alpha-job-external".into(),
            LaneInfo {
                name: "drv-alpha-job-external".into(),
                repo: Some("alpha".into()),
                issue: Some(0),
                role: Some("external".into()),
                state: "working".into(),
                cwd: "/tmp/job-external".into(),
                ..LaneInfo::default()
            },
        );
    })?;
    release_tx.send(())?;

    let rep = t_spawn.join().map_err(|_| anyhow::anyhow!("t_spawn panicked"))??;
    assert_eq!(
        rep.status, "error",
        "pre-spawn revalidation must reject spawn after external lane filled cap: {rep:?}"
    );
    assert!(rep.detail.contains("job lane"), "{rep:?}");
    assert!(
        lanes.with_state(|s| s.spawned.is_empty())?,
        "must not spawn lane past max_job_lanes after revalidation failure"
    );
    let alpha_status = svc.list_jobs_status(Some("alpha"))?;
    let advisory = find_job(&alpha_status, "alpha", "advisory")?;
    assert_eq!(advisory.status, "error", "{advisory:?}");
    Ok(())
}

#[test]
fn list_jobs_status_retries_when_agent_spawn_commits_mid_read() -> Result<()> {
    let fake = Arc::new(FakeLaneRunner::new());
    let runner = HookedListLaneRunner::new(Arc::clone(&fake));
    let (svc, _tmp) = harvest_race_service("get-spawn-race", runner.clone())?;

    let permit = svc
        .begin_single_job("demo", "advisory", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    *runner.post_list_gate.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = Some((entered_tx, proceed_rx));
    runner.list_calls.store(0, std::sync::atomic::Ordering::SeqCst);

    let svc_get = Arc::clone(&svc);
    let t_get = std::thread::spawn(move || svc_get.list_jobs_status(Some("demo")));
    entered_rx.recv_timeout(std::time::Duration::from_secs(10))?;

    // `t_get` now holds a pre-spawn Shed snapshot `[]`. Complete the spawn and drop `permit` (releasing the
    // `running_jobs` reservation and recording `job-advisory` with `status: "spawned"`) before `t_get` resumes.
    let rep = permit.run()?;
    assert_eq!(rep.status, "spawned");
    proceed_tx.send(())?;

    let statuses = t_get
        .join()
        .map_err(|_| anyhow::anyhow!("t_get panicked"))?
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let advisory = find_job(&statuses, "demo", "advisory")?;
    assert_eq!(
        advisory.status, "running",
        "GET must retry on job_lane_gen change instead of reporting live agent as failed: {advisory:?}"
    );
    assert_eq!(advisory.active_lane.as_deref(), Some("drv-demo-job-advisory"));
    assert!(
        runner.list_calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "list_jobs_status must have retried Shed lane listing"
    );
    Ok(())
}

#[test]
fn single_job_permit_notifies_harvest_even_when_new_agent_spawns() -> Result<()> {
    let (svc, lanes) = single_job_test_service()?;
    let first = svc
        .begin_single_job("demo", "advisory", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .run()?;
    assert_eq!(first.status, "spawned");
    set_lane_state(&lanes, "drv-demo-job-advisory", "done", Some(0), "advisory done")?;

    let harvested = std::sync::Mutex::new(Vec::<String>::new());
    let second = svc
        .begin_single_job("demo", "audit", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .run_notifying(|closed| {
            if let Ok(mut g) = harvested.lock() {
                g.extend(closed.iter().cloned());
            }
        })?;
    assert_eq!(second.status, "spawned", "{second:?}");
    let harvested = harvested.into_inner().map_err(|_| anyhow::anyhow!("poisoned"))?;
    assert_eq!(harvested, vec!["drv-demo-job-advisory".to_string()]);

    let statuses = svc.list_jobs_status(Some("demo"))?;
    assert_eq!(find_job(&statuses, "demo", "advisory")?.status, "ok");
    assert_eq!(find_job(&statuses, "demo", "audit")?.status, "running");
    Ok(())
}

fn demo_config_with_jobs(entries: &[(&str, ScheduledJobConfig)]) -> Config {
    let mut cfg = Config::default();
    let mut jobs = BTreeMap::new();
    for (name, jcfg) in entries {
        jobs.insert((*name).to_string(), jcfg.clone());
    }
    cfg.repo.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            job: jobs,
            ..RepoConfig::default()
        },
    );
    cfg
}

fn cmd_job(cmd: &str) -> ScheduledJobConfig {
    ScheduledJobConfig {
        kind: "command".into(),
        cmd: Some(cmd.into()),
        ..ScheduledJobConfig::default()
    }
}

#[test]
fn config_validate_rejects_colliding_job_worktree_dirs() -> Result<()> {
    let dot_vs_underscore = demo_config_with_jobs(&[("lint.fast", cmd_job("true")), ("lint_fast", cmd_job("true"))]);
    let err = dot_vs_underscore
        .validate()
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected Config::validate to reject lint.fast + lint_fast"))?;
    let msg = format!("{err:#}");
    assert!(
        msg.contains("lint.fast") && msg.contains("lint_fast") && msg.contains("job-lint_fast"),
        "{msg}"
    );

    let case_collide = demo_config_with_jobs(&[("Lint", cmd_job("true")), ("lint", cmd_job("true"))]);
    assert!(
        case_collide.validate().is_err(),
        "case-colliding jobs must fail validation"
    );

    let builtin_case_collide = demo_config_with_jobs(&[("RETHINK", cmd_job("true"))]);
    assert!(
        builtin_case_collide.validate().is_err(),
        "custom job colliding with built-in worktree must fail validation"
    );

    let blank = demo_config_with_jobs(&[("   ", cmd_job("true"))]);
    assert!(blank.validate().is_err(), "blank job name must fail validation");

    let distinct = demo_config_with_jobs(&[("lint-fast", cmd_job("true")), ("lint_fast", cmd_job("true"))]);
    distinct.validate()?;
    Ok(())
}

#[test]
fn unvalidated_colliding_jobs_cannot_reserve_concurrently() -> Result<()> {
    let cfg = demo_config_with_jobs(&[("lint.fast", cmd_job("true")), ("lint_fast", cmd_job("true"))]);
    let (svc, _lanes) = test_service_with_cfg(cfg, Arc::new(DummyWorktree { checks_ok: true }))?;

    let _permit = svc
        .begin_single_job("demo", "lint.fast", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let second = svc.begin_single_job("demo", "lint_fast", true, "http");
    let Err(JobStartError::AlreadyRunning { job, .. }) = second else {
        anyhow::bail!("expected AlreadyRunning for colliding worktree job");
    };
    assert_eq!(job, "lint_fast");
    assert!(
        svc.try_reserve_running_job("demo", "lint_fast").is_none(),
        "scheduled reservation must also reject colliding worktree job"
    );
    Ok(())
}

/// Worktree manager that creates and returns `<work_dir>/<repo>/job-<sanitized>` and optionally records
/// whether an eviction-finished flag was set and the stale payload was already removed before `prepare_job` ran.
struct WorkDirJobWorktrees {
    work_dir: std::path::PathBuf,
    eviction_done_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    saw_clean_after_eviction: Arc<std::sync::atomic::AtomicBool>,
}

impl crate::drive::WorktreeManager for WorkDirJobWorktrees {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<std::path::PathBuf> {
        Ok(self.work_dir.clone())
    }
    fn prepare_job(&self, repo: &str, _: &RepoConfig, job: &str) -> Result<std::path::PathBuf> {
        let dir = self.work_dir.join(repo).join(crate::worktree::job_worktree_dir(job));
        if let Some(flag) = &self.eviction_done_flag {
            let clean = flag.load(std::sync::atomic::Ordering::SeqCst) && !dir.join("target/payload.bin").exists();
            self.saw_clean_after_eviction
                .store(clean, std::sync::atomic::Ordering::SeqCst);
        }
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }
    fn run_checks(&self, _: &std::path::Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }
}

struct HousekeepTestHarness {
    svc: Arc<DroverService>,
    tmp: TempWorkDir,
    saw_clean_after_eviction: Arc<std::sync::atomic::AtomicBool>,
}

fn housekeep_job_service(
    label: &str,
    eviction_done_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<HousekeepTestHarness> {
    let tmp = TempWorkDir::new(label)?;
    let mut cfg = demo_config_with_jobs(&[
        ("lint", cmd_job("true")),
        ("idle", cmd_job("true")),
        (
            "advisory",
            ScheduledJobConfig {
                kind: "agent".into(),
                prompt: Some("review".into()),
                ..ScheduledJobConfig::default()
            },
        ),
    ]);
    cfg.work_dir = tmp.0.clone();
    let saw_clean_after_eviction = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wt = Arc::new(WorkDirJobWorktrees {
        work_dir: tmp.0.clone(),
        eviction_done_flag,
        saw_clean_after_eviction: Arc::clone(&saw_clean_after_eviction),
    });
    let (svc, _lanes) = test_service_with_cfg(cfg, wt)?;
    Ok(HousekeepTestHarness {
        svc,
        tmp,
        saw_clean_after_eviction,
    })
}

fn seed_job_worktree_dir(work_dir: &std::path::Path, repo: &str, job: &str) -> Result<std::path::PathBuf> {
    let dir = super::housekeep::managed_worktree(work_dir, repo, &crate::worktree::job_worktree_dir(job))?;
    std::fs::create_dir_all(dir.join("target"))?;
    std::fs::write(dir.join("target/payload.bin"), vec![b'x'; 256])?;
    Ok(dir)
}

#[test]
fn housekeep_protects_active_command_and_ratchet_job_worktrees() -> Result<()> {
    let h = housekeep_job_service("hk-active-jobs", None)?;
    let cmd_wt = seed_job_worktree_dir(&h.tmp.0, "demo", "lint")?;
    let ratchet_wt = seed_job_worktree_dir(&h.tmp.0, "demo", "speed-app")?;
    let idle_wt = seed_job_worktree_dir(&h.tmp.0, "demo", "idle")?;

    let _cmd_permit = h
        .svc
        .begin_single_job("demo", "lint", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let _ratchet_guard = h
        .svc
        .try_reserve_running_job("demo", "speed-app")
        .ok_or_else(|| anyhow::anyhow!("expected ratchet reservation"))?;

    let rep = h
        .svc
        .housekeep_with_budget_for_test("daemon", 1, &mut |_| {}, &mut |_| {})?;
    assert!(
        cmd_wt.exists(),
        "active command job worktree must survive budget eviction"
    );
    assert!(
        ratchet_wt.exists(),
        "active ratchet job worktree must survive budget eviction"
    );
    assert!(
        !idle_wt.exists(),
        "idle job worktree should be evicted under budget pressure"
    );
    assert_eq!(rep.removed_worktrees.len(), 1, "{rep:?}");
    Ok(())
}

#[test]
fn housekeep_skips_eviction_when_job_reserves_after_scan() -> Result<()> {
    let h = housekeep_job_service("hk-post-scan-race", None)?;
    let cmd_wt = seed_job_worktree_dir(&h.tmp.0, "demo", "lint")?;
    let mut held_permit = None;

    let rep = h.svc.housekeep_with_budget_for_test(
        "daemon",
        1,
        &mut |wt| {
            if wt == cmd_wt && held_permit.is_none() {
                held_permit = h.svc.begin_single_job("demo", "lint", true, "http").ok();
            }
        },
        &mut |_| {},
    )?;

    assert!(
        held_permit.is_some(),
        "expected job reservation to succeed before eviction"
    );
    assert!(
        cmd_wt.exists(),
        "worktree reserved between scan and eviction must not be removed"
    );
    assert!(rep.removed_worktrees.is_empty(), "{rep:?}");
    Ok(())
}

#[test]
fn prepare_job_worktree_waits_for_inflight_eviction() -> Result<()> {
    let eviction_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let h = housekeep_job_service("hk-mid-evict-wait", Some(Arc::clone(&eviction_done)))?;
    let cmd_wt = seed_job_worktree_dir(&h.tmp.0, "demo", "lint")?;

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let svc_hk = Arc::clone(&h.svc);
    let done_hk = Arc::clone(&eviction_done);
    let wt_hk = cmd_wt.clone();
    let t_hk = std::thread::spawn(move || {
        svc_hk.housekeep_with_budget_for_test("daemon", 1, &mut |_| {}, &mut |wt| {
            if wt == wt_hk && entered_tx.send(()).is_ok() && release_rx.recv().is_ok() {
                done_hk.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        })
    });

    entered_rx.recv_timeout(std::time::Duration::from_secs(10))?;
    let permit = h
        .svc
        .begin_single_job("demo", "lint", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let (job_started_tx, job_started_rx) = std::sync::mpsc::channel();
    let t_job = std::thread::spawn(move || -> Result<crate::ops::JobRunReport> {
        job_started_tx.send(())?;
        permit.run()
    });
    job_started_rx.recv_timeout(std::time::Duration::from_secs(10))?;
    release_tx.send(())?;

    let hk_rep = t_hk.join().map_err(|_| anyhow::anyhow!("t_hk panicked"))??;
    let job_rep = t_job.join().map_err(|_| anyhow::anyhow!("t_job panicked"))??;
    assert_eq!(hk_rep.removed_worktrees.len(), 1);
    assert_eq!(job_rep.status, "pass");
    assert!(
        h.saw_clean_after_eviction.load(std::sync::atomic::Ordering::SeqCst),
        "prepare_job_worktree must wait until in-flight eviction finishes deleting the old dir"
    );
    assert!(
        cmd_wt.exists(),
        "job should have recreated and used its worktree cleanly"
    );
    Ok(())
}

#[test]
fn housekeep_skips_eviction_when_agent_lane_spawns_after_list() -> Result<()> {
    let h = housekeep_job_service("hk-agent-spawn-race", None)?;
    let agent_wt = seed_job_worktree_dir(&h.tmp.0, "demo", "advisory")?;
    let mut spawned = false;

    let rep = h.svc.housekeep_with_budget_for_test(
        "daemon",
        1,
        &mut |wt| {
            if wt == agent_wt && !spawned {
                spawned = true;
                if let Ok(permit) = h.svc.begin_single_job("demo", "advisory", true, "http") {
                    drop(permit.run());
                }
            }
        },
        &mut |_| {},
    )?;

    assert!(spawned);
    assert!(
        agent_wt.exists(),
        "worktree of agent lane spawned after housekeep listed lanes must not be evicted"
    );
    assert!(rep.removed_worktrees.is_empty(), "{rep:?}");
    Ok(())
}

#[test]
fn config_validate_rejects_reserved_event_job_names() -> Result<()> {
    for reserved in ["skipped", "ratchet", "harvest-failed"] {
        let cfg = demo_config_with_jobs(&[(reserved, cmd_job("true"))]);
        let err = cfg
            .validate()
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected Config::validate to reject job `{reserved}`"))?;
        let msg = format!("{err:#}");
        assert!(msg.contains(reserved) && msg.contains("internal"), "{msg}");
    }
    Ok(())
}

#[test]
fn ratchet_job_skipped_events_do_not_corrupt_custom_job_history() -> Result<()> {
    let tmp = TempWorkDir::new("ratchet-skip-collision")?;
    let mut cfg = demo_config_with_jobs(&[("skipped", cmd_job("true"))]);
    cfg.work_dir = tmp.0.clone();
    for name in ["rethink", "hotspots", "setup"] {
        if let Some(rcfg) = cfg.repo.get_mut("demo") {
            rcfg.job.insert(
                name.to_string(),
                ScheduledJobConfig {
                    enabled: false,
                    ..ScheduledJobConfig::default()
                },
            );
        }
    }
    let store = Store::open_memory()?;
    let now = 1_800_000_000_i64;
    store.append_event_at(
        now - 60,
        "demo",
        None,
        rstore::JOB_SKIPPED,
        "scheduler",
        &json!({ "job": "speed-build", "why": "no recipe" }),
    )?;
    assert_eq!(store.last_job_run_ts("demo", "job-skipped")?, None);
    assert_eq!(store.job_history("demo", "job-skipped")?.last_completed_ts, None);

    let statuses = jobs_status_at(&store, &cfg, Some("demo"), &[], &HashSet::new(), now)?;
    let custom = find_job(&statuses, "demo", "skipped")?;
    assert_eq!(custom.status, "never", "{custom:?}");
    assert_eq!(custom.last_run_at, None, "{custom:?}");
    assert!(custom.due, "ratchet job-skipped must not suppress custom skipped job");

    let wt = Arc::new(WorkDirJobWorktrees {
        work_dir: tmp.0.clone(),
        eviction_done_flag: None,
        saw_clean_after_eviction: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let host = FakeHost::new();
    let svc = DroverService::with_components(
        cfg,
        store,
        Arc::new(FakeLaneRunner::new()),
        wt,
        Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
    );
    let reports = svc.run_due_non_ratchet_jobs(false, Some("demo"), "daemon")?;
    assert_eq!(
        reports
            .iter()
            .map(|r| (r.job.as_str(), r.status.as_str()))
            .collect::<Vec<_>>(),
        vec![("skipped", "pass")]
    );
    let after = svc.list_jobs_status(Some("demo"))?;
    assert_eq!(find_job(&after, "demo", "skipped")?.status, "ok");
    assert_eq!(
        find_job(&after, "demo", "speed-build")?.skip_reason.as_deref(),
        Some("no recipe")
    );
    Ok(())
}

fn disable_builtin_jobs(cfg: &mut Config, repo: &str) {
    if let Some(rcfg) = cfg.repo.get_mut(repo) {
        for name in ["nightly", "rethink", "hotspots", "setup"] {
            rcfg.job.insert(
                name.to_string(),
                ScheduledJobConfig {
                    enabled: false,
                    ..ScheduledJobConfig::default()
                },
            );
        }
    }
}

fn service_with_shared_db(
    cfg: &Config,
    work_dir: &std::path::Path,
    db_path: &std::path::Path,
) -> Result<Arc<DroverService>> {
    let wt = Arc::new(WorkDirJobWorktrees {
        work_dir: work_dir.to_path_buf(),
        eviction_done_flag: None,
        saw_clean_after_eviction: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let host = FakeHost::new();
    Ok(Arc::new(DroverService::with_components(
        cfg.clone(),
        Store::open(db_path)?,
        Arc::new(FakeLaneRunner::new()),
        wt,
        Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
    )))
}

fn find_job_report<'a>(
    reports: &'a [crate::ops::JobRunReport],
    repo: &str,
    job: &str,
) -> Result<&'a crate::ops::JobRunReport> {
    reports
        .iter()
        .find(|r| r.repo == repo && r.job == job)
        .ok_or_else(|| anyhow::anyhow!("expected {repo}/{job} report in {reports:?}"))
}

#[test]
fn independent_services_share_cross_process_job_reservations_and_housekeep_protection() -> Result<()> {
    let tmp = TempWorkDir::new("cross-proc-job-locks")?;
    let db_tmp = TempWorkDir::new("cross-proc-job-db")?;
    let db_path = db_tmp.0.join("state.db");

    let mut cfg = demo_config_with_jobs(&[("lint", cmd_job("true")), ("idle", cmd_job("true"))]);
    cfg.work_dir = tmp.0.clone();
    disable_builtin_jobs(&mut cfg, "demo");

    let lint_wt = seed_job_worktree_dir(&tmp.0, "demo", "lint")?;
    let idle_wt = seed_job_worktree_dir(&tmp.0, "demo", "idle")?;
    let svc_server = service_with_shared_db(&cfg, &tmp.0, &db_path)?;
    let svc_cli = service_with_shared_db(&cfg, &tmp.0, &db_path)?;

    // Server holds the reservation for `lint`; an independent CLI service instance sharing `work_dir`
    // must see it as running, refuse concurrent runs, and protect its worktree during housekeeping.
    let server_permit = svc_server
        .begin_single_job("demo", "lint", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    assert!(matches!(
        svc_cli.begin_single_job("demo", "lint", true, "cli"),
        Err(JobStartError::AlreadyRunning { ref repo, ref job, lane: None }) if repo == "demo" && job == "lint"
    ));

    let cli_reports = svc_cli.run_due_non_ratchet_jobs(true, Some("demo"), "cli")?;
    let cli_lint = find_job_report(&cli_reports, "demo", "lint")?;
    assert_eq!(cli_lint.status, "deferred", "{cli_lint:?}");
    assert!(cli_lint.detail.contains("already running"), "{cli_lint:?}");
    assert_eq!(
        find_job(&svc_cli.list_jobs_status(Some("demo"))?, "demo", "lint")?.status,
        "running"
    );

    let hk_rep = svc_cli.housekeep_with_budget_for_test("cli", 1, &mut |_| {}, &mut |_| {})?;
    assert!(
        lint_wt.exists(),
        "CLI housekeep must not evict worktree reserved by another service instance"
    );
    assert!(!idle_wt.exists(), "idle worktree should still be evicted");
    assert_eq!(hk_rep.removed_worktrees.len(), 1, "{hk_rep:?}");

    // Once the server releases its permit, the CLI instance can run `lint` and later evict its worktree.
    drop(server_permit);
    assert_ne!(
        find_job(&svc_cli.list_jobs_status(Some("demo"))?, "demo", "lint")?.status,
        "running"
    );

    let cli_reports_after = svc_cli.run_due_non_ratchet_jobs(true, Some("demo"), "cli")?;
    assert_eq!(find_job_report(&cli_reports_after, "demo", "lint")?.status, "pass");

    let hk_after = svc_cli.housekeep_with_budget_for_test("cli", 1, &mut |_| {}, &mut |_| {})?;
    assert!(!lint_wt.exists(), "released job worktree should now be evictable");
    assert!(
        hk_after.removed_worktrees.iter().any(|p| p.ends_with("job-lint")),
        "{hk_after:?}"
    );
    Ok(())
}

#[test]
fn independent_services_wait_for_cross_process_inflight_eviction() -> Result<()> {
    let tmp = TempWorkDir::new("cross-proc-mid-evict")?;
    let mut cfg = demo_config_with_jobs(&[("lint", cmd_job("true"))]);
    cfg.work_dir = tmp.0.clone();
    disable_builtin_jobs(&mut cfg, "demo");

    let lint_wt = seed_job_worktree_dir(&tmp.0, "demo", "lint")?;
    let eviction_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_clean = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let server_wt = Arc::new(WorkDirJobWorktrees {
        work_dir: tmp.0.clone(),
        eviction_done_flag: Some(Arc::clone(&eviction_done)),
        saw_clean_after_eviction: Arc::clone(&saw_clean),
    });
    let cli_wt = Arc::new(WorkDirJobWorktrees {
        work_dir: tmp.0.clone(),
        eviction_done_flag: None,
        saw_clean_after_eviction: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let (svc_server, _) = test_service_with_cfg(cfg.clone(), server_wt)?;
    let (svc_cli, _) = test_service_with_cfg(cfg, cli_wt)?;

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let done_cli = Arc::clone(&eviction_done);
    let wt_cli = lint_wt.clone();
    let t_cli = std::thread::spawn(move || {
        svc_cli.housekeep_with_budget_for_test("cli", 1, &mut |_| {}, &mut |wt| {
            if wt == wt_cli && entered_tx.send(()).is_ok() && release_rx.recv().is_ok() {
                done_cli.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        })
    });

    entered_rx.recv_timeout(std::time::Duration::from_secs(10))?;
    let permit = svc_server
        .begin_single_job("demo", "lint", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let (job_started_tx, job_started_rx) = std::sync::mpsc::channel();
    let t_server = std::thread::spawn(move || -> Result<crate::ops::JobRunReport> {
        job_started_tx.send(())?;
        permit.run()
    });
    job_started_rx.recv_timeout(std::time::Duration::from_secs(10))?;
    release_tx.send(())?;

    let hk_rep = t_cli.join().map_err(|_| anyhow::anyhow!("t_cli panicked"))??;
    let job_rep = t_server.join().map_err(|_| anyhow::anyhow!("t_server panicked"))??;
    assert_eq!(hk_rep.removed_worktrees.len(), 1);
    assert_eq!(job_rep.status, "pass");
    assert!(
        saw_clean.load(std::sync::atomic::Ordering::SeqCst),
        "prepare_job_worktree must wait for cross-process eviction to finish deleting the directory"
    );
    assert!(
        lint_wt.exists(),
        "server job should have recreated its worktree cleanly"
    );
    Ok(())
}

#[test]
fn config_validate_rejects_cross_repo_job_lane_collisions() -> Result<()> {
    let make_repo = |name: &str, jobs: &[(&str, ScheduledJobConfig)]| {
        let mut r = RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: format!("example/{name}"),
            ..RepoConfig::default()
        };
        for (jname, spec) in jobs {
            r.job.insert((*jname).to_string(), spec.clone());
        }
        r
    };

    // Custom/custom collision: (a, b-job-c) and (a-job-b, c) both map to `drv-a-job-b-job-c`.
    let mut cfg = Config::default();
    cfg.repo
        .insert("a".into(), make_repo("a", &[("b-job-c", cmd_job("true"))]));
    cfg.repo
        .insert("a-job-b".into(), make_repo("a-job-b", &[("c", cmd_job("true"))]));
    let err = cfg
        .validate()
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected cross-repo custom job lane collision to fail validation"))?;
    let msg = format!("{err:#}");
    assert!(
        msg.contains("drv-a-job-b-job-c") && msg.contains("b-job-c") && msg.contains("a-job-b"),
        "{msg}"
    );

    // Custom/built-in collision: (a, b-job-nightly) collides with repo `a-job-b`'s built-in `nightly`.
    let mut builtin_cfg = Config::default();
    builtin_cfg
        .repo
        .insert("a".into(), make_repo("a", &[("b-job-nightly", cmd_job("true"))]));
    builtin_cfg.repo.insert("a-job-b".into(), make_repo("a-job-b", &[]));
    let err = builtin_cfg
        .validate()
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected custom/built-in cross-repo lane collision to fail validation"))?;
    let msg = format!("{err:#}");
    assert!(
        msg.contains("drv-a-job-b-job-nightly") && msg.contains("nightly"),
        "{msg}"
    );

    // Distinct non-colliding repos with the same job name remain valid.
    let mut ok_cfg = Config::default();
    ok_cfg
        .repo
        .insert("alpha".into(), make_repo("alpha", &[("lint", cmd_job("true"))]));
    ok_cfg
        .repo
        .insert("beta".into(), make_repo("beta", &[("lint", cmd_job("true"))]));
    ok_cfg.validate()?;
    Ok(())
}

fn cross_repo_colliding_lane_config(work_dir: std::path::PathBuf) -> Config {
    let mut cfg = Config {
        work_dir,
        ..Config::default()
    };
    let mut repo_a = RepoConfig {
        provider: ProviderKind::Forgejo,
        slug: "example/a".into(),
        ..RepoConfig::default()
    };
    repo_a.job.insert("b-job-c".into(), cmd_job("true"));
    let mut repo_ajb = RepoConfig {
        provider: ProviderKind::Forgejo,
        slug: "example/a-job-b".into(),
        ..RepoConfig::default()
    };
    repo_ajb.job.insert(
        "c".into(),
        ScheduledJobConfig {
            kind: "agent".into(),
            prompt: Some("review".into()),
            ..ScheduledJobConfig::default()
        },
    );
    cfg.repo.insert("a".into(), repo_a);
    cfg.repo.insert("a-job-b".into(), repo_ajb);
    cfg
}

#[test]
fn lane_matches_job_distinguishes_cross_repo_colliding_lane_names() -> Result<()> {
    let tmp = TempWorkDir::new("cross-repo-lane-match")?;
    let cfg = cross_repo_colliding_lane_config(tmp.0.clone());
    let wt = Arc::new(WorkDirJobWorktrees {
        work_dir: tmp.0.clone(),
        eviction_done_flag: None,
        saw_clean_after_eviction: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let (svc, lanes) = test_service_with_cfg(cfg, wt)?;

    // Seed a live lane for `(a-job-b, c)` whose lane name `drv-a-job-b-job-c` matches `(a, b-job-c)`.
    lanes.with_state(|s| {
        s.lanes.insert(
            "drv-a-job-b-job-c".into(),
            LaneInfo {
                name: "drv-a-job-b-job-c".into(),
                state: "running".into(),
                cwd: tmp.0.join("a-job-b").join("job-c").display().to_string(),
                repo: Some("a-job-b".into()),
                issue: Some(0),
                role: Some("c".into()),
                ..LaneInfo::default()
            },
        );
    })?;

    let statuses = svc.list_jobs_status(None)?;
    let job_ajb = find_job(&statuses, "a-job-b", "c")?;
    assert_eq!(job_ajb.status, "running", "{job_ajb:?}");
    assert_eq!(job_ajb.active_lane.as_deref(), Some("drv-a-job-b-job-c"));

    let job_a = find_job(&statuses, "a", "b-job-c")?;
    assert_eq!(job_a.status, "never", "{job_a:?}");
    assert_eq!(job_a.active_lane, None, "{job_a:?}");

    assert!(matches!(
        svc.begin_single_job("a-job-b", "c", true, "http"),
        Err(JobStartError::AlreadyRunning {
            ref repo,
            ref job,
            lane: Some(ref l),
        }) if repo == "a-job-b" && job == "c" && l == "drv-a-job-b-job-c"
    ));

    // `(a, b-job-c)` must NOT get a spurious AlreadyRunning conflict from `(a-job-b, c)`'s lane.
    let permit = svc
        .begin_single_job("a", "b-job-c", true, "http")
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let rep = permit.run()?;
    assert_eq!(rep.status, "pass", "{rep:?}");
    Ok(())
}
