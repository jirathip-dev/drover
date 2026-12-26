use super::{acted, demo_service, finish, DummyWorktree};
use crate::config::{Config, ProviderKind, RepoConfig, ScheduledJobConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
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
        prompt: Some("Triage the backlog.".into()),
        ..ScheduledJobConfig::default()
    }
}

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
fn a_paused_repo_keeps_the_review_verdict_and_waits_to_merge_until_resume() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Add widget", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    host.create_pr("Add widget", "Fixes #1", "drover/issue-1", "staging")?;
    svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    svc.set_repo_paused("demo", true, "test")?;
    assert_eq!(lanes.list_lanes(None)?.len(), 1);
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    lanes.with_state(|s| s.fail_read = true)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(None)?.len(), 1);
    lanes.with_state(|s| s.fail_read = false)?;
    svc.drive_now(None, "test")?;
    assert_eq!(lanes.list_lanes(None)?, Vec::new());
    let queue = svc.queue_list(Some("demo"), false)?;
    assert_eq!(queue.first().and_then(|q| q.last_verdict.as_deref()), Some("PASS"));
    assert!(queue.iter().all(|q| q.lane.is_none()));
    assert!(host.with_state(|h| h.merged_prs.is_empty())?);
    svc.set_repo_paused("demo", false, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "merged PR"));
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 1);
    Ok(())
}

#[test]
fn due_agent_jobs_take_turns_one_lane_per_repo() -> Result<()> {
    let (svc, _host, lanes) = demo_service(three_jobs(1))?;

    let first = svc.run_due_jobs(false, Some("demo"), "test")?;
    assert_eq!(status(&first, "audit").as_deref(), Some("spawned"), "{first:?}");
    assert_eq!(status(&first, "docs").as_deref(), Some("deferred"), "{first:?}");
    assert_eq!(status(&first, "triage").as_deref(), Some("deferred"), "{first:?}");
    assert_eq!(lanes.list_lanes(Some("demo"))?.len(), 1);

    let busy = svc.run_due_jobs(false, Some("demo"), "test")?;
    assert_eq!(status(&busy, "audit"), None, "{busy:?}");
    assert_eq!(status(&busy, "docs").as_deref(), Some("deferred"));
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 1);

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
fn the_triage_job_is_told_to_bundle_only_with_auto_bundle_on() -> Result<()> {
    for on in [true, false] {
        let mut cfg = three_jobs(3);
        cfg.bundle.auto_bundle = on;
        cfg.job.retain(|name, _| name == "triage");
        let (svc, _host, lanes) = demo_service(cfg)?;
        svc.run_due_jobs(false, Some("demo"), "test")?;
        let told = lanes.with_state(|s| s.spawned.iter().any(|l| l.prompt.contains("drover triage bundle demo")))?;
        assert_eq!(told, on);
    }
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
    super::housekeep::managed_worktree(&tmp, "demo", "issue-0")?;
    std::fs::create_dir_all(&live_wt)?;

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

fn backdate_job(svc: &DroverService, lane: &str, secs: i64) -> Result<()> {
    svc.with_store_ro(|s| s.lane_watch_backdate(lane, secs))?
}

#[test]
fn backdating_a_job_lane_waits_for_the_spawn_that_records_its_watch() -> Result<()> {
    let (svc, _, _) = demo_service(three_jobs(1))?;
    let lane = "drv-demo-job-audit";
    let svc = &svc;
    std::thread::scope(|scope| -> Result<()> {
        let spawning = svc.lock_job_lanes();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let backdate = scope.spawn(move || -> Result<()> {
            svc.backdate_lane_watch_for_test(lane, 400)?;
            Ok(done_tx.send(())?)
        });
        assert_eq!(
            done_rx.recv_timeout(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        );
        svc.with_store(|s| s.lane_watch_observe_job(lane, "spawned", 1000))?;
        drop(spawning);
        backdate
            .join()
            .map_err(|_| anyhow::anyhow!("backdate thread panicked"))?
    })?;
    let watch = svc.with_store(|s| s.lane_watch_observe_job(lane, "spawned", 1000))?;
    assert_eq!(watch.changed_at, 600);
    Ok(())
}

fn assert_no_lane_ended(svc: &DroverService) -> Result<()> {
    assert_eq!(lane_ended_events(svc)?, Vec::<serde_json::Value>::new());
    Ok(())
}

#[test]
fn a_paused_job_waits_for_the_turn_to_finish_even_past_the_stall_timeout() -> Result<()> {
    let (svc, _, lanes) = demo_service(three_jobs(1))?;
    svc.run_due_jobs(false, Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let name = "drv-demo-job-audit";
    backdate_job(&svc, name, 2000)?;
    svc.set_repo_paused("demo", true, "test")?;
    svc.drive_now(None, "test")?;
    let mut stale = lanes
        .list_lanes(None)?
        .pop()
        .ok_or_else(|| anyhow::anyhow!("removed active job"))?;
    stale.state = "done".into();
    assert!(crate::shed::close_paused_lane(lanes.as_ref(), "demo", &stale)?.is_none());
    finish(&lanes, name, "finished audit")?;
    svc.set_repo_paused("demo", true, "test")?;
    assert_eq!(lanes.list_lanes(None)?, Vec::new());
    let ended = lane_ended_events(&svc)?;
    assert_eq!(ended.len(), 1);
    assert_eq!(
        ended.first().and_then(|e| e.get("tail")?.as_str()),
        Some("finished audit")
    );
    Ok(())
}

#[test]
fn stalled_empty_log_running_job_lane_is_reaped_and_unblocks_next_job() -> Result<()> {
    let (svc, _host, lanes) = demo_service(three_jobs(1))?;
    let first = svc.run_due_jobs(false, Some("demo"), "test")?;
    assert_eq!(status(&first, "audit").as_deref(), Some("spawned"));
    assert_eq!(status(&first, "docs").as_deref(), Some("deferred"));

    let _ = svc.drive_now(Some("demo"), "test")?;
    backdate_job(&svc, "drv-demo-job-audit", 250)?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?.len(), 1, "under 300s empty-log timeout");
    assert_no_lane_ended(&svc)?;

    backdate_job(&svc, "drv-demo-job-audit", 100)?;
    let next = svc.run_due_jobs(false, Some("demo"), "test")?;
    assert_eq!(status(&next, "docs").as_deref(), Some("spawned"), "{next:?}");
    let live: Vec<String> = lanes.list_lanes(Some("demo"))?.into_iter().map(|l| l.name).collect();
    assert_eq!(live, vec!["drv-demo-job-docs".to_string()]);

    let ended = lane_ended_events(&svc)?;
    assert_eq!(ended.len(), 1, "{ended:?}");
    let ev = ended.first().ok_or_else(|| anyhow::anyhow!("missing lane-ended"))?;
    assert_eq!(ev.get("lane").and_then(|v| v.as_str()), Some("drv-demo-job-audit"));
    assert_eq!(ev.get("job").and_then(|v| v.as_str()), Some("audit"));
    assert_eq!(ev.get("reason").and_then(|v| v.as_str()), Some("stalled"));
    assert_eq!(ev.get("empty_log").and_then(serde_json::Value::as_bool), Some(true));
    assert!(ev
        .get("silent_secs")
        .and_then(serde_json::Value::as_i64)
        .is_some_and(|s| s >= 300));
    Ok(())
}

#[test]
fn stalled_unchanged_output_job_lane_is_reaped_after_stall_timeout_and_scrubbed() -> Result<()> {
    let (svc, _host, lanes) = demo_service(RepoConfig {
        private_names: vec!["Acme Corp".into()],
        ..three_jobs(1)
    })?;
    let _ = svc.run_due_jobs(false, Some("demo"), "test")?;
    lanes.with_state(|s| {
        s.tails
            .insert("drv-demo-job-audit".into(), "Scanning Acme Corp repo...".into());
    })?;
    let _ = svc.drive_now(Some("demo"), "test")?;

    backdate_job(&svc, "drv-demo-job-audit", 400)?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?.len(), 1);
    assert_no_lane_ended(&svc)?;

    backdate_job(&svc, "drv-demo-job-audit", 900)?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?, Vec::new(), "stalled job lane closed");

    let ended = lane_ended_events(&svc)?;
    assert_eq!(ended.len(), 1, "{ended:?}");
    let ev = ended.first().ok_or_else(|| anyhow::anyhow!("missing lane-ended"))?;
    assert_eq!(ev.get("reason").and_then(|v| v.as_str()), Some("stalled"));
    assert_eq!(ev.get("empty_log").and_then(serde_json::Value::as_bool), Some(false));
    let tail = ev.get("tail").and_then(|v| v.as_str()).unwrap_or_default();
    assert!(tail.contains("Scanning *** repo..."), "{tail}");
    assert!(!tail.to_lowercase().contains("acme"), "{tail}");
    Ok(())
}

#[test]
fn actively_producing_job_lane_is_preserved_past_stall_timeout() -> Result<()> {
    let (svc, _host, lanes) = demo_service(three_jobs(1))?;
    let _ = svc.run_due_jobs(false, Some("demo"), "test")?;
    lanes.with_state(|s| s.tails.insert("drv-demo-job-audit".into(), "step 1".into()))?;
    let _ = svc.drive_now(Some("demo"), "test")?;

    backdate_job(&svc, "drv-demo-job-audit", 1300)?;
    lanes.with_state(|s| s.tails.insert("drv-demo-job-audit".into(), "step 1\nstep 2".into()))?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?.len(), 1);
    assert_no_lane_ended(&svc)?;

    backdate_job(&svc, "drv-demo-job-audit", 600)?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?.len(), 1);
    assert_no_lane_ended(&svc)?;
    Ok(())
}

#[test]
fn stall_timeout_zero_and_read_error_preserve_running_job_lane() -> Result<()> {
    let (svc, _host, lanes) = demo_service(RepoConfig {
        stall_timeout_secs: 0,
        ..three_jobs(1)
    })?;
    let _ = svc.run_due_jobs(false, Some("demo"), "test")?;
    backdate_job(&svc, "drv-demo-job-audit", 100_000)?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?.len(), 1, "0 disables stall reaping");
    assert_no_lane_ended(&svc)?;

    let (svc2, _host2, lanes2) = demo_service(three_jobs(1))?;
    let _ = svc2.run_due_jobs(false, Some("demo"), "test")?;
    backdate_job(&svc2, "drv-demo-job-audit", 2000)?;
    lanes2.with_state(|s| s.fail_read = true)?;
    let _ = svc2.drive_now(Some("demo"), "test")?;
    assert_eq!(
        lanes2.list_lanes(Some("demo"))?.len(),
        1,
        "read failure must not reap a job lane"
    );
    assert_no_lane_ended(&svc2)?;
    Ok(())
}

fn sendmeter_job_service() -> Result<(DroverService, Arc<FakeLaneRunner>)> {
    let host = FakeHost::new();
    let lanes = Arc::new(FakeLaneRunner::new());
    let jobs = BTreeMap::from([
        (
            "advisory".to_string(),
            ScheduledJobConfig {
                kind: "advisory".into(),
                ..ScheduledJobConfig::default()
            },
        ),
        (
            "deps".to_string(),
            ScheduledJobConfig {
                kind: "deps".into(),
                agent: Some("claude".into()),
                ..ScheduledJobConfig::default()
            },
        ),
    ]);
    let repos = BTreeMap::from([(
        "sendmeter".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/sendmeter".into(),
            agent: "antigravity-acp".into(),
            model: Some("gemini-4-neon".into()),
            effort: Some("high".into()),
            max_job_lanes: 2,
            job: jobs,
            ..RepoConfig::default()
        },
    )]);
    let cfg = Config {
        repo: repos,
        default_account: Some("alice".into()),
        ..Config::default()
    };
    let store = Store::open_memory()?;
    store.set_active_account("antigravity-acp", "work-syn")?;
    let svc = DroverService::with_components(
        cfg,
        store,
        lanes.clone(),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );
    Ok((svc, lanes))
}

#[test]
fn scheduled_job_lanes_respect_repo_agent_job_override_and_active_account() -> Result<()> {
    let (svc, lanes) = sendmeter_job_service()?;
    let reports = svc.run_due_jobs(false, Some("sendmeter"), "test")?;
    assert_eq!(status(&reports, "advisory").as_deref(), Some("spawned"), "{reports:?}");
    assert_eq!(status(&reports, "deps").as_deref(), Some("spawned"), "{reports:?}");

    let spawned = lanes.with_state(|s| s.spawned.clone())?;
    let advisory = spawned
        .iter()
        .find(|sp| sp.role == "advisory")
        .ok_or_else(|| anyhow::anyhow!("advisory spawn missing"))?;
    assert_eq!(advisory.agent, "antigravity-acp");
    assert_eq!(advisory.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(advisory.effort.as_deref(), Some("high"));
    assert_eq!(
        advisory.account.as_deref(),
        Some("work-syn"),
        "must pick provider's rotated active account over default_account"
    );

    let deps = spawned
        .iter()
        .find(|sp| sp.role == "deps")
        .ok_or_else(|| anyhow::anyhow!("deps spawn missing"))?;
    assert_eq!(deps.agent, "claude");
    assert_eq!(
        deps.model, None,
        "overriding agent must not carry over the repo's incompatible model"
    );
    assert_eq!(deps.effort.as_deref(), Some("high"));
    assert_eq!(deps.account.as_deref(), Some("alice"));
    Ok(())
}

#[test]
fn bug_153_paused_repo_harvests_finished_lanes_without_spawning_or_merging() -> Result<()> {
    for verdict in ["PASS", "FAIL"] {
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        let issue = host.create_issue("Paused harvest", "AC", &[])?;
        svc.queue_add("demo", issue.number, "test")?;
        host.create_pr("Paused harvest", "Fixes #1", "drover/issue-1", "staging")?;
        let check_reports = svc.drive_now(Some("demo"), "test")?;
        assert_eq!(check_reports.first().map(|r| r.repo.as_str()), Some("demo"));
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));

        svc.set_repo_paused("demo", true, "test")?;
        finish(&lanes, "drv-demo-1-review", &format!("VERDICT: {verdict}"))?;

        lanes.with_state(|s| s.fail_read = true)?;
        svc.drive_now(Some("demo"), "test")?;
        assert_eq!(lanes.list_lanes(None)?.len(), 1);

        lanes.with_state(|s| s.fail_read = false)?;
        svc.drive_now(Some("demo"), "test")?;
        assert_eq!(lanes.list_lanes(None)?.len(), 0);
        assert_eq!(lanes.with_state(|s| s.spawned.len())?, 1);
        assert!(host.with_state(|h| h.merged_prs.is_empty())?);
        let q = svc.queue_list(Some("demo"), false)?;
        assert_eq!(q.first().and_then(|e| e.last_verdict.as_deref()), Some(verdict));
        assert!(q.iter().all(|e| e.lane.is_none()));

        svc.set_repo_paused("demo", false, "test")?;
        let resumed = svc.drive_now(Some("demo"), "test")?;
        if verdict == "PASS" {
            assert!(acted(&resumed, "merged PR"), "{resumed:?}");
            assert_eq!(lanes.with_state(|s| s.spawned.len())?, 1);
        } else {
            assert!(acted(&resumed, "spawned fix round 1"), "{resumed:?}");
            assert_eq!(lanes.with_state(|s| s.spawned.len())?, 2);
        }
    }
    Ok(())
}
