//! Lane telemetry enrichment, lane stop/kill guards + events, and `recent_done` filtering (#96).

use super::DummyWorktree;
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{IssueStage, LaneInfo, QueueEntry, SpikeState, WorkflowState, DEFAULT_DONE_HOURS};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

fn test_service(lanes: Arc<FakeLaneRunner>) -> Result<(DroverService, FakeHost)> {
    let host = FakeHost::new();
    let mut repos = BTreeMap::new();
    for (name, slug) in [("demo", "example/demo"), ("other", "example/other")] {
        repos.insert(
            name.to_string(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: slug.into(),
                ..RepoConfig::default()
            },
        );
    }
    let host_clone = host.clone();
    let svc = DroverService::with_components(
        Config {
            repo: repos,
            ..Config::default()
        },
        Store::open_memory()?,
        lanes,
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
    );
    Ok((svc, host))
}

fn queue_entry(repo: &str, issue: u64, position: i64, stage: IssueStage) -> QueueEntry {
    QueueEntry {
        repo: repo.into(),
        issue,
        position,
        stage,
        round: 0,
        blocked_by: vec![],
        lane: None,
        pr_number: None,
        pr_url: None,
        pr_draft: false,
        issue_url: None,
        title: None,
        head_sha: None,
        failed_heads: vec![],
        last_verdict: None,
        waiting: None,
        updated_at: 0,
        workflow: WorkflowState::default(),
    }
}

fn seed_enrichment_queue(svc: &DroverService) -> Result<()> {
    svc.with_store(|s| {
        let mut rev = queue_entry("demo", 12, 0, IssueStage::Review);
        rev.lane = Some("drv-demo-12-review".into());
        rev.pr_number = Some(55);
        s.queue_upsert(&rev)?;
        s.append_event_at(
            1_700_000_500,
            "demo",
            Some(12),
            "spawn-review",
            "drover",
            &json!({"lane": "drv-demo-12-review", "pr": 55, "branch": "drover/issue-12"}),
        )?;
        let mut spike = queue_entry("demo", 19, 1, IssueStage::Spike);
        spike.lane = Some("drv-demo-19-spike".into());
        spike.workflow.spike = Some(SpikeState {
            branch: "wip/spike-19".into(),
            timebox_secs: 900,
            started_at: Some(1_700_000_800),
            ..SpikeState::default()
        });
        s.queue_upsert(&spike)
    })
}

fn seed_enrichment_lanes(lanes: &FakeLaneRunner) -> Result<()> {
    lanes.with_state(|s| {
        s.lanes.insert(
            "drv-demo-12-review".into(),
            LaneInfo {
                name: "drv-demo-12-review".into(),
                repo: Some("demo".into()),
                issue: Some(12),
                role: Some("review".into()),
                state: "working".into(),
                cwd: "/tmp/demo-12".into(),
                model: Some("gpt-5.4".into()),
                effort: Some("high".into()),
                tok_s: Some(38),
                rss_bytes: Some(512 * 1024 * 1024),
                cpu_pct: Some(25),
                ..LaneInfo::default()
            },
        );
        s.lanes.insert(
            "drv-demo-19-spike".into(),
            LaneInfo {
                name: "drv-demo-19-spike".into(),
                repo: Some("demo".into()),
                issue: Some(19),
                role: Some("spike".into()),
                state: "running".into(),
                cwd: "/tmp/demo-19".into(),
                ..LaneInfo::default()
            },
        );
        s.lanes.insert(
            "drv-demo-0-job".into(),
            LaneInfo {
                name: "drv-demo-0-job".into(),
                repo: Some("demo".into()),
                issue: Some(0),
                role: Some("job".into()),
                state: "running".into(),
                cwd: "/tmp/demo-job".into(),
                since: Some(1_700_000_999),
                ..LaneInfo::default()
            },
        );
    })
}

#[test]
fn lane_info_deserializes_legacy_json_and_omits_absent_optional_fields() -> Result<()> {
    let legacy = json!({
        "name": "drv-demo-7-impl",
        "repo": "demo",
        "issue": 7,
        "role": "impl",
        "state": "working",
        "cwd": "/tmp/demo"
    });
    let parsed: LaneInfo = serde_json::from_value(legacy)?;
    assert_eq!(parsed.name, "drv-demo-7-impl");
    assert_eq!(parsed.model, None);
    assert_eq!(parsed.effort, None);
    assert_eq!(parsed.since, None);
    assert_eq!(parsed.tok_s, None);
    assert_eq!(parsed.rss_bytes, None);
    assert_eq!(parsed.cpu_pct, None);
    assert_eq!(parsed.branch, None);
    assert_eq!(parsed.pr_number, None);

    let reserialized = serde_json::to_value(&parsed)?;
    let obj = reserialized
        .as_object()
        .ok_or_else(|| anyhow!("expected JSON object"))?;
    for key in [
        "model",
        "effort",
        "since",
        "tok_s",
        "rss_bytes",
        "cpu_pct",
        "branch",
        "pr_number",
    ] {
        assert!(!obj.contains_key(key), "absent `{key}` must be omitted: {obj:?}");
    }
    Ok(())
}

#[test]
fn status_and_list_lanes_enrich_branch_pr_number_and_fallback_since() -> Result<()> {
    let lanes = Arc::new(FakeLaneRunner::new());
    let (svc, _host) = test_service(lanes.clone())?;
    seed_enrichment_queue(&svc)?;
    seed_enrichment_lanes(&lanes)?;

    for listed in [svc.status()?.active_lanes, svc.list_lanes(Some("demo"))?] {
        let rev = listed
            .iter()
            .find(|l| l.name == "drv-demo-12-review")
            .ok_or_else(|| anyhow!("missing review lane"))?;
        assert_eq!(rev.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(rev.effort.as_deref(), Some("high"));
        assert_eq!(rev.tok_s, Some(38));
        assert_eq!(rev.rss_bytes, Some(512 * 1024 * 1024));
        assert_eq!(rev.cpu_pct, Some(25));
        assert_eq!(rev.branch.as_deref(), Some("drover/issue-12"));
        assert_eq!(rev.pr_number, Some(55));
        assert_eq!(rev.since, Some(1_700_000_500));

        let spike = listed
            .iter()
            .find(|l| l.name == "drv-demo-19-spike")
            .ok_or_else(|| anyhow!("missing spike lane"))?;
        assert_eq!(spike.branch.as_deref(), Some("wip/spike-19"));
        assert_eq!(spike.since, Some(1_700_000_800));
        assert_eq!(spike.pr_number, None);

        let job = listed
            .iter()
            .find(|l| l.name == "drv-demo-0-job")
            .ok_or_else(|| anyhow!("missing job lane"))?;
        assert_eq!(job.branch, None);
        assert_eq!(job.pr_number, None);
        assert_eq!(job.since, Some(1_700_000_999));
    }
    Ok(())
}

fn seed_merged_events(store: &Store, now: i64) -> Result<()> {
    let hour = 3600_i64;
    let mut q1 = queue_entry("demo", 10, 0, IssueStage::Merged);
    q1.title = Some("Legacy merged title".into());
    q1.pr_number = Some(101);
    q1.head_sha = Some("aaaa1111".into());
    store.queue_upsert(&q1)?;
    store.append_event_at(
        now - 5 * hour,
        "demo",
        Some(10),
        "merged",
        "drover",
        &json!({"pr": 101}),
    )?;
    store.append_event_at(
        now - 2 * hour,
        "demo",
        Some(10),
        "merged",
        "drover",
        &json!({"pr": 101, "head_sha": "bbbb2222", "title": "Updated title"}),
    )?;
    store.append_event_at(
        now - hour,
        "other",
        Some(20),
        "merged",
        "drover",
        &json!({"pr": 202, "merge_sha": "cccc3333", "title": "Other repo fix"}),
    )?;
    store.append_event_at(
        now - 36 * hour,
        "demo",
        Some(30),
        "merged",
        "drover",
        &json!({"pr": 303, "head_sha": "dddd4444", "title": "Older merge"}),
    )?;
    store.append_event_at(now - 60, "demo", Some(40), "spawn-impl", "drover", &json!({}))?;
    Ok(())
}

#[test]
fn recent_done_filters_window_orders_newest_first_and_dedupes() -> Result<()> {
    let store = Store::open_memory()?;
    let now = 1_800_000_000_i64;
    seed_merged_events(&store, now)?;

    let day = store.recent_done_at(None, DEFAULT_DONE_HOURS, now)?;
    assert_eq!(day.len(), 2, "{day:?}");
    let first = day.first().ok_or_else(|| anyhow!("missing first recent_done"))?;
    assert_eq!(first.repo, "other");
    assert_eq!(first.issue, 20);
    assert_eq!(first.title.as_deref(), Some("Other repo fix"));
    assert_eq!(first.pr_number, Some(202));
    assert_eq!(first.merge_sha.as_deref(), Some("cccc3333"));
    assert_eq!(first.merged_at, now - 3600);

    let second = day.get(1).ok_or_else(|| anyhow!("missing second recent_done"))?;
    assert_eq!(second.repo, "demo");
    assert_eq!(second.issue, 10);
    assert_eq!(second.title.as_deref(), Some("Updated title"));
    assert_eq!(second.merge_sha.as_deref(), Some("bbbb2222"));

    let demo_72: Vec<u64> = store
        .recent_done_at(Some("demo"), 72, now)?
        .into_iter()
        .map(|i| i.issue)
        .collect();
    assert_eq!(demo_72, vec![10, 30]);
    assert_eq!(store.recent_done_at(None, 0, now)?, Vec::new());
    Ok(())
}

#[test]
fn recent_done_falls_back_to_queue_row_for_historical_merged_events() -> Result<()> {
    let store = Store::open_memory()?;
    let now = 1_800_000_000_i64;
    let mut q = queue_entry("demo", 10, 0, IssueStage::Merged);
    q.title = Some("Legacy merged title".into());
    q.pr_number = Some(101);
    q.head_sha = Some("aaaa1111".into());
    store.queue_upsert(&q)?;
    store.append_event_at(now - 60, "demo", Some(10), "merged", "drover", &json!({}))?;

    let rows = store.recent_done_at(Some("demo"), 24, now)?;
    let item = rows.first().ok_or_else(|| anyhow!("missing fallback item"))?;
    assert_eq!(item.title.as_deref(), Some("Legacy merged title"));
    assert_eq!(item.pr_number, Some(101));
    assert_eq!(item.merge_sha.as_deref(), Some("aaaa1111"));
    Ok(())
}

#[test]
fn stop_and_kill_lane_enforce_drv_prefix_emit_events_and_clear_queue_link() -> Result<()> {
    let lanes = Arc::new(FakeLaneRunner::new());
    let (svc, host) = test_service(lanes.clone())?;
    let issue = host.create_issue("Telemetry test", "body", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;

    let lane_name = format!("drv-demo-{}-impl", issue.number);

    assert!(svc.stop_lane("user-shell", "owner").is_err());
    assert!(svc.kill_lane("user-shell", "owner").is_err());
    assert!(lanes.with_state(|s| s.stopped.is_empty() && s.killed.is_empty())?);

    svc.stop_lane(&lane_name, "owner")?;
    assert_eq!(lanes.with_state(|s| s.stopped.clone())?, vec![lane_name.clone()]);
    let after_stop = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .find(|q| q.issue == issue.number)
        .ok_or_else(|| anyhow!("missing queue entry"))?;
    assert_eq!(after_stop.stage, IssueStage::Parked);
    assert_eq!(after_stop.lane, None);
    assert_eq!(after_stop.round, 0);
    let evs = svc.recent_events(Some("demo"), 10)?;
    assert!(evs.iter().any(|e| {
        e.kind == "lane-stopped"
            && e.issue == Some(issue.number)
            && e.actor == "owner"
            && e.data.get("parked") == Some(&json!(true))
    }));

    svc.kill_lane(&lane_name, "owner")?;
    assert_eq!(lanes.with_state(|s| s.killed.clone())?, vec![lane_name.clone()]);
    assert!(lanes.with_state(|s| !s.lanes.contains_key(&lane_name))?);
    let evs = svc.recent_events(Some("demo"), 10)?;
    assert!(evs
        .iter()
        .any(|e| e.kind == "lane-killed" && e.issue == Some(issue.number) && e.actor == "owner"));
    Ok(())
}

#[test]
fn stop_lane_parks_issue_across_drive_tick_without_burning_round_and_resumes_on_unpark() -> Result<()> {
    let lanes = Arc::new(FakeLaneRunner::new());
    let (svc, host) = test_service(lanes.clone())?;
    let issue = host.create_issue("Stop stays stopped", "body", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;

    let lane_name = format!("drv-demo-{}-impl", issue.number);
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 1);

    svc.stop_lane(&lane_name, "owner")?;
    svc.drive_now(Some("demo"), "test")?;

    let entry = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .find(|q| q.issue == issue.number)
        .ok_or_else(|| anyhow!("missing queue entry after stop + drive"))?;
    assert_eq!(entry.stage, IssueStage::Parked);
    assert_eq!(entry.lane, None);
    assert_eq!(entry.round, 0, "stop must not burn an impl round");
    assert_eq!(
        lanes.with_state(|s| s.spawned.len())?,
        1,
        "drive must not respawn stopped lane"
    );
    assert_eq!(svc.list_asks(Some("demo"), true)?, Vec::new());

    // Unparking resumes cleanly without having spent a round.
    assert!(svc.queue_set_parked("demo", issue.number, false, "owner")?);
    svc.drive_now(Some("demo"), "test")?;
    let resumed = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .find(|q| q.issue == issue.number)
        .ok_or_else(|| anyhow!("missing queue entry after unpark"))?;
    assert_eq!(resumed.stage, IssueStage::Impl);
    assert_eq!(resumed.lane.as_deref(), Some(lane_name.as_str()));
    assert_eq!(resumed.round, 0);
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 2);
    Ok(())
}

#[test]
fn stop_lane_on_review_keeps_pr_stopped_without_failed_verdict_or_round_burn() -> Result<()> {
    let lanes = Arc::new(FakeLaneRunner::new());
    let (svc, host) = test_service(lanes.clone())?;
    let issue = host.create_issue("Review stop test", "body", &[])?;
    let pr = host.create_pr(
        "Review PR",
        &format!("Fixes #{}", issue.number),
        &format!("drover/issue-{}", issue.number),
        "staging",
    )?;
    host.post_commit_status(&pr.head_sha, "success", "drover/checks", "ok")?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;

    let lane_name = format!("drv-demo-{}-review", issue.number);
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 1);

    svc.stop_lane(&lane_name, "owner")?;
    svc.drive_now(Some("demo"), "test")?;

    let entry = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .find(|q| q.issue == issue.number)
        .ok_or_else(|| anyhow!("missing review entry"))?;
    assert_eq!(entry.stage, IssueStage::Parked);
    assert_eq!(entry.lane, None);
    assert_eq!(entry.round, 0);
    assert_eq!(entry.pr_number, Some(pr.number));
    assert_eq!(entry.last_verdict, None);
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 1);
    Ok(())
}

#[test]
fn stop_lane_rolls_back_queue_row_when_shed_stop_fails() -> Result<()> {
    let lanes = Arc::new(FakeLaneRunner::new());
    let (svc, _host) = test_service(lanes)?;
    let lane_name = "drv-demo-77-impl";
    svc.with_store(|s| {
        let mut entry = queue_entry("demo", 77, 0, IssueStage::Impl);
        entry.lane = Some(lane_name.into());
        s.queue_upsert(&entry)
    })?;

    assert!(svc.stop_lane(lane_name, "owner").is_err());

    let entry = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .find(|q| q.issue == 77)
        .ok_or_else(|| anyhow!("missing queue entry after failed stop"))?;
    assert_eq!(entry.stage, IssueStage::Impl);
    assert_eq!(entry.lane.as_deref(), Some(lane_name));
    assert_eq!(entry.waiting, None);
    assert!(svc
        .recent_events(Some("demo"), 10)?
        .iter()
        .all(|e| e.kind != "lane-stopped"));
    Ok(())
}

#[test]
fn kill_lane_clears_link_and_lets_next_drive_tick_respawn_without_burning_round() -> Result<()> {
    let lanes = Arc::new(FakeLaneRunner::new());
    let (svc, host) = test_service(lanes.clone())?;
    let issue = host.create_issue("Kill respawns", "body", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;

    let lane_name = format!("drv-demo-{}-impl", issue.number);
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 1);

    svc.kill_lane(&lane_name, "owner")?;
    let after_kill = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .find(|q| q.issue == issue.number)
        .ok_or_else(|| anyhow!("missing queue entry after kill"))?;
    assert_eq!(after_kill.stage, IssueStage::Impl);
    assert_eq!(after_kill.lane, None);
    assert_eq!(after_kill.round, 0);
    assert!(lanes.with_state(|s| !s.lanes.contains_key(&lane_name))?);

    // Next drive tick respawns the killed lane cleanly without spending a round.
    svc.drive_now(Some("demo"), "test")?;
    let after_drive = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .find(|q| q.issue == issue.number)
        .ok_or_else(|| anyhow!("missing queue entry after drive"))?;
    assert_eq!(after_drive.stage, IssueStage::Impl);
    assert_eq!(after_drive.lane.as_deref(), Some(lane_name.as_str()));
    assert_eq!(after_drive.round, 0);
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 2);
    assert!(lanes.with_state(|s| s.lanes.get(&lane_name).is_some_and(LaneInfo::is_live))?);
    Ok(())
}
