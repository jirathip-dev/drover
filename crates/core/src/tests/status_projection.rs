use super::DummyWorktree;
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{IssueStage, QueueEntry, SharedSlice, StatusSnapshot, WorkflowState};
use crate::rethink::FOLLOW_THROUGH_PENDING;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn make_config(repo_names: &[&str]) -> Config {
    let mut repos = BTreeMap::new();
    for name in repo_names {
        repos.insert(
            (*name).to_string(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: format!("example/{name}"),
                check_cmd: Some("true".into()),
                ..RepoConfig::default()
            },
        );
    }
    Config {
        repo: repos,
        ..Config::default()
    }
}

fn make_entry(repo: &str, issue: u64, stage: IssueStage) -> QueueEntry {
    QueueEntry {
        repo: repo.to_string(),
        issue,
        position: i64::try_from(issue).unwrap_or(0),
        stage,
        round: 0,
        blocked_by: vec![],
        lane: None,
        pr_number: None,
        pr_url: None,
        pr_draft: false,
        issue_url: None,
        title: Some(format!("Issue {repo}#{issue}")),
        head_sha: None,
        failed_heads: vec![],
        last_verdict: None,
        waiting: None,
        updated_at: 1_700_000_000,
        workflow: WorkflowState::default(),
    }
}

fn unique_temp_db(label: &str) -> std::path::PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("drover-test-{label}-{}-{n}.db", std::process::id()))
}

fn projection_service(cfg: Config, store: Store) -> DroverService {
    let host = FakeHost::new();
    DroverService::with_components(
        cfg,
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    )
}

#[test]
fn status_projection_shares_slices_and_invalidates_on_db_writes() -> Result<()> {
    let cfg = make_config(&["alpha", "beta"]);
    let store = Store::open_memory()?;
    store.queue_upsert(&make_entry("alpha", 1, IssueStage::Queued))?;
    store.queue_upsert(&make_entry("beta", 2, IssueStage::Impl))?;

    let svc = projection_service(cfg, store);

    let s1 = svc.status()?;
    let s2 = svc.status()?;
    assert_eq!(s1.queue_items.len(), 2);
    assert_eq!(s1.queue_items.as_ptr(), s2.queue_items.as_ptr());
    assert_eq!(s1.repos.as_ptr(), s2.repos.as_ptr());
    assert_eq!(s1.recent_events.as_ptr(), s2.recent_events.as_ptr());

    svc.with_store(|s| s.queue_upsert(&make_entry("alpha", 3, IssueStage::Queued)))?;
    let s3 = svc.status()?;
    assert_eq!(s3.queue_items.len(), 3);
    assert_ne!(s1.queue_items.as_ptr(), s3.queue_items.as_ptr());

    let ask = svc.with_store(|s| {
        s.create_ask(
            "alpha",
            Some(1),
            "owner",
            "Ship it?",
            &["Yes".into(), "No".into()],
            "bot",
        )
    })?;
    let s4 = svc.status()?;
    assert_eq!(s4.open_asks.len(), 1);
    assert_eq!(
        s4.repos.iter().find(|r| r.name == "alpha").map(|r| r.open_asks),
        Some(1)
    );

    svc.with_store(|s| s.answer_ask(&ask.id, "Yes", "owner"))?;
    let s5 = svc.status()?;
    assert!(s5.open_asks.is_empty());

    svc.append_event("beta", Some(2), "note", "owner", &serde_json::json!({"ok": true}))?;
    let s6 = svc.status()?;
    assert!(s6.recent_events.iter().any(|e| e.kind == "note" && e.repo == "beta"));

    svc.with_store(|s| s.set_active_account("claude", "work-acct"))?;
    let s7 = svc.status()?;
    let claude = s7
        .accounts
        .iter()
        .find(|a| a.provider == "claude")
        .ok_or_else(|| anyhow!("missing claude account summary"))?;
    assert_eq!(claude.active.as_deref(), Some("work-acct"));

    Ok(())
}

#[test]
fn status_projection_invalidates_across_connections_on_file_backed_db() -> Result<()> {
    let db_path = unique_temp_db("status-proj-wal");
    let cfg = make_config(&["alpha"]);
    let store = Store::open(&db_path)?;
    store.queue_upsert(&make_entry("alpha", 1, IssueStage::Queued))?;

    let svc = projection_service(cfg, store);

    let s1 = svc.status()?;
    let s2 = svc.status()?;
    assert_eq!(s1.queue_items.len(), 1);
    assert_eq!(s1.queue_items.as_ptr(), s2.queue_items.as_ptr());

    svc.with_store(|s| s.queue_upsert(&make_entry("alpha", 2, IssueStage::Impl)))?;
    let s3 = svc.status()?;
    assert_eq!(s3.queue_items.len(), 2);

    let external = Store::open(&db_path)?;
    external.queue_upsert(&make_entry("alpha", 3, IssueStage::Review))?;
    drop(external);
    let s4 = svc.status()?;
    assert_eq!(s4.queue_items.len(), 3);

    drop(svc);
    drop(std::fs::remove_file(&db_path));
    drop(std::fs::remove_file(db_path.with_extension("db-wal")));
    drop(std::fs::remove_file(db_path.with_extension("db-shm")));
    Ok(())
}

#[test]
fn status_projection_invalidates_on_config_open_prs_and_done_hours() -> Result<()> {
    let host = FakeHost::new();
    let host_for_factory = host.clone();
    let cfg = make_config(&["alpha"]);
    let store = Store::open_memory()?;
    let mut merged = make_entry("alpha", 7, IssueStage::Merged);
    merged.pr_number = Some(70);
    store.queue_upsert(&merged)?;
    store.append_event("alpha", Some(7), "merged", "bot", &serde_json::json!({"pr": 70}))?;

    let svc = DroverService::with_components(
        cfg,
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_for_factory.clone()))),
    );

    let with_24h = svc.status_with_done_hours(24)?;
    assert_eq!(with_24h.recent_done.len(), 1);
    let with_0h = svc.status_with_done_hours(0)?;
    assert!(with_0h.recent_done.is_empty());

    let updated = svc.set_repo_paused("alpha", true, "owner")?;
    assert!(updated.paused);
    let after_pause = svc.status()?;
    assert_eq!(after_pause.repos.first().map(|r| r.paused), Some(true));

    svc.replace_config(make_config(&["alpha", "gamma"]))?;
    let after_replace = svc.status()?;
    let names: Vec<&str> = after_replace.repos.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "gamma"]);

    let svc_no_cache = DroverService::with_components(
        make_config(&["alpha"]),
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new({
            let h = host.clone();
            move |_| Ok(Box::new(h.clone()))
        }),
    )
    .with_open_prs_cache_ttl_for_test(Duration::ZERO);
    let before = svc_no_cache.status()?;
    assert!(before.repos.first().is_some_and(|r| r.external_prs.is_empty()));
    let _ = host.create_pr("External PR", "", "feat/ext", "staging")?;
    let after = svc_no_cache.status()?;
    assert_eq!(after.repos.first().map(|r| r.external_prs.len()), Some(1));

    Ok(())
}

#[test]
fn shared_slice_json_round_trip_matches_vec() -> Result<()> {
    let vec_vals = vec![1_u64, 2, 3, 4];
    let shared: SharedSlice<u64> = SharedSlice::from(vec_vals.clone());
    let vec_json = serde_json::to_string(&vec_vals)?;
    let shared_json = serde_json::to_string(&shared)?;
    assert_eq!(vec_json, shared_json);
    let decoded: SharedSlice<u64> = serde_json::from_str(&shared_json)?;
    assert_eq!(decoded, shared);

    let host = FakeHost::new();
    let svc = DroverService::with_components(
        make_config(&["alpha"]),
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );
    let snap = svc.status()?;
    let encoded = serde_json::to_string(&snap)?;
    let decoded_snap: StatusSnapshot = serde_json::from_str(&encoded)?;
    assert_eq!(decoded_snap.repos.len(), snap.repos.len());
    assert_eq!(decoded_snap.queue_items.len(), snap.queue_items.len());
    Ok(())
}

#[test]
fn drive_candidates_and_lazy_done_issues_preserve_semantics() -> Result<()> {
    let store = Store::open_memory()?;
    store.queue_upsert(&make_entry("alpha", 1, IssueStage::Merged))?;
    store.queue_upsert(&make_entry("alpha", 2, IssueStage::Closed))?;
    let mut follow = make_entry("alpha", 3, IssueStage::Merged);
    follow.waiting = Some(FOLLOW_THROUGH_PENDING.to_string());
    store.queue_upsert(&follow)?;
    let mut orphan = make_entry("alpha", 4, IssueStage::Merged);
    orphan.lane = Some("drv-alpha-4".to_string());
    store.queue_upsert(&orphan)?;
    let mut blocked = make_entry("alpha", 5, IssueStage::Queued);
    blocked.blocked_by = vec![1];
    store.queue_upsert(&blocked)?;

    let candidates = store.queue_list_drive_candidates("alpha", FOLLOW_THROUGH_PENDING)?;
    let ids: Vec<u64> = candidates.iter().map(|e| e.issue).collect();
    assert_eq!(ids, vec![3, 4, 5]);

    let done = store.queue_done_issue_numbers("alpha", FOLLOW_THROUGH_PENDING)?;
    assert!(done.contains(&1));
    assert!(done.contains(&2));
    assert!(!done.contains(&3));
    assert!(done.contains(&4));
    assert!(!done.contains(&5));
    Ok(())
}

#[test]
fn push_escalation_swap_elides_noop_writes_and_persists_transitions() -> Result<()> {
    let store = Store::open_memory()?;
    let v0 = store.state_version()?;

    let (before, now) = store.push_escalation_swap("alpha", Some(false), false)?;
    assert_eq!((before, now), ((false, false), (false, false)));
    assert_eq!(store.state_version()?, v0);

    let (before, now) = store.push_escalation_swap("alpha", Some(true), false)?;
    assert_eq!((before, now), ((false, false), (true, false)));
    let v1 = store.state_version()?;
    assert_ne!(v1, v0);

    let (before, now) = store.push_escalation_swap("alpha", Some(true), false)?;
    assert_eq!((before, now), ((true, false), (true, false)));
    assert_eq!(store.state_version()?, v1);

    let (before, now) = store.push_escalation_swap("alpha", Some(false), false)?;
    assert_eq!((before, now), ((true, false), (false, false)));
    let v2 = store.state_version()?;
    assert_ne!(v2, v1);

    let (before, now) = store.push_escalation_swap("alpha", Some(false), false)?;
    assert_eq!((before, now), ((false, false), (false, false)));
    assert_eq!(store.state_version()?, v2);
    Ok(())
}

#[test]
fn drive_unblocks_sole_blocked_issue_when_blocker_is_merged() -> Result<()> {
    let host = FakeHost::new();
    let i1 = host.create_issue("Blocker", "body", &[])?;
    let i2 = host.create_issue("Dependent", "body", &[])?;
    let host_for_factory = host.clone();

    let store = Store::open_memory()?;
    store.queue_upsert(&make_entry("alpha", i1.number, IssueStage::Merged))?;
    let mut dep = make_entry("alpha", i2.number, IssueStage::Queued);
    dep.blocked_by = vec![i1.number];
    store.queue_upsert(&dep)?;

    let svc = DroverService::with_components(
        make_config(&["alpha"]),
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_for_factory.clone()))),
    );

    let reports = svc.drive_now(Some("alpha"), "bot")?;
    assert_eq!(reports.len(), 1);
    let updated = svc
        .queue_list(Some("alpha"), false)?
        .into_iter()
        .find(|e| e.issue == i2.number)
        .ok_or_else(|| anyhow!("dependent issue missing from queue"))?;
    assert_eq!(updated.stage, IssueStage::Impl);
    assert!(updated.lane.is_some());
    Ok(())
}

#[test]
fn drive_idle_fast_path_reports_cap_and_populates_open_prs_cache() -> Result<()> {
    let host = FakeHost::new();
    let _ = host.create_pr("External PR", "", "feat/ext", "staging")?;
    let host_for_factory = host.clone();

    let store = Store::open_memory()?;
    store.queue_upsert(&make_entry("alpha", 1, IssueStage::Merged))?;

    let mut cfg = make_config(&["alpha"]);
    if let Some(rcfg) = cfg.repo.get_mut("alpha") {
        rcfg.max_in_flight = 3;
    }
    let svc = DroverService::with_components(
        cfg,
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_for_factory.clone()))),
    );

    let reports = svc.drive_now(Some("alpha"), "bot")?;
    let rep = reports.first().ok_or_else(|| anyhow!("missing drive report"))?;
    assert_eq!(rep.effective_cap, 3);
    assert_eq!(rep.actions, Vec::<String>::new());

    let snap = svc.status()?;
    assert_eq!(snap.repos.first().map(|r| r.external_prs.len()), Some(1));
    Ok(())
}

fn assert_snapshot_projection_parity(projected: &StatusSnapshot, fresh: &StatusSnapshot) {
    assert_eq!(projected.repos, fresh.repos, "repos mismatch");
    assert_eq!(projected.queue_items, fresh.queue_items, "queue_items mismatch");
    assert_eq!(projected.open_asks, fresh.open_asks, "open_asks mismatch");
    assert_eq!(projected.recent_events, fresh.recent_events, "recent_events mismatch");
    assert_eq!(projected.recent_done, fresh.recent_done, "recent_done mismatch");
}

#[test]
fn write_through_queue_mutations_avoid_rebuilds_and_match_fresh() -> Result<()> {
    let host = FakeHost::new();
    let i1 = host.create_issue("First", "body", &[])?;
    let i2 = host.create_issue("Second", "body", &[])?;
    let i3 = host.create_issue("Spike", "body", &[])?;
    let host_for_factory = host.clone();

    let svc = DroverService::with_components(
        make_config(&["alpha", "beta"]),
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_for_factory.clone()))),
    );

    assert!(svc.status()?.queue_items.is_empty());
    assert_eq!(svc.status_projection_rebuilds(), 1);
    let gen0 = svc.status_projection_gen();

    let _ = svc.queue_add("alpha", i1.number, "owner")?;
    let _ = svc.queue_add("alpha", i2.number, "owner")?;
    let _ = svc.queue_add_spike("beta", i3.number, None, "owner")?;
    svc.queue_set_blockers("alpha", i2.number, &[i1.number], "owner")?;
    assert!(svc.queue_set_parked("alpha", i2.number, true, "owner")?);
    assert_eq!(
        svc.status()?
            .queue_items
            .iter()
            .find(|e| e.issue == i2.number)
            .map(|e| e.stage),
        Some(IssueStage::Parked)
    );
    assert!(svc.queue_set_parked("alpha", i2.number, false, "owner")?);
    assert!(svc.queue_remove("beta", i3.number, "owner")?);

    let projected = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 1);
    assert_ne!(svc.status_projection_gen(), gen0);
    assert_eq!(projected.queue_items.len(), 2);

    svc.clear_status_projection_for_test();
    let fresh = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 2);
    assert_snapshot_projection_parity(&projected, &fresh);
    Ok(())
}

#[test]
fn write_through_ask_and_event_mutations_avoid_rebuilds_and_match_fresh() -> Result<()> {
    let host = FakeHost::new();
    let i1 = host.create_issue("First", "body", &[])?;
    let host_for_factory = host.clone();

    let svc = DroverService::with_components(
        make_config(&["alpha", "beta"]),
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_for_factory.clone()))),
    );

    let _ = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 1);

    svc.append_event("alpha", None, "note", "owner", &serde_json::json!({"step": 1}))?;
    let standalone = svc.create_ask("beta", None, "owner", "Proceed?", &["Yes".into(), "No".into()], "bot")?;
    assert_eq!(svc.status()?.open_asks.len(), 1);
    let _ = svc.answer_ask(&standalone.id, "Yes", "owner")?;

    let mut waiting = svc.queue_add("alpha", i1.number, "owner")?;
    waiting.stage = IssueStage::WaitingAsk;
    waiting.waiting = Some("needs owner".into());
    svc.queue_upsert(&waiting)?;
    let issue_ask = svc.create_ask(
        "alpha",
        Some(i1.number),
        "owner",
        "Approve?",
        &["Approve".into()],
        "bot",
    )?;
    let _ = svc.answer_ask(&issue_ask.id, "Approve", "owner")?;

    let projected = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 1);
    assert!(projected.open_asks.is_empty());
    assert_eq!(
        projected
            .queue_items
            .iter()
            .find(|e| e.issue == i1.number)
            .map(|e| e.stage),
        Some(IssueStage::Queued)
    );

    svc.clear_status_projection_for_test();
    let fresh = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 2);
    assert_snapshot_projection_parity(&projected, &fresh);
    Ok(())
}

#[test]
fn file_backed_write_through_and_external_writer_soundness() -> Result<()> {
    let db_path = unique_temp_db("write-through-wal");
    let host = FakeHost::new();
    let i1 = host.create_issue("First", "body", &[])?;
    let host_for_factory = host.clone();

    let svc = DroverService::with_components(
        make_config(&["alpha"]),
        Store::open(&db_path)?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_for_factory.clone()))),
    );

    let _ = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 1);

    let _ = svc.queue_add("alpha", i1.number, "owner")?;
    svc.append_event(
        "alpha",
        Some(i1.number),
        "note",
        "owner",
        &serde_json::json!({"ok": true}),
    )?;
    let ask = svc.create_ask("alpha", Some(i1.number), "owner", "Go?", &["Yes".into()], "bot")?;
    let _ = svc.answer_ask(&ask.id, "Yes", "owner")?;
    let after_local = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 1);
    assert_eq!(after_local.queue_items.len(), 1);
    assert!(after_local.open_asks.is_empty());

    let external = Store::open(&db_path)?;
    external.queue_upsert(&make_entry("alpha", 99, IssueStage::Review))?;
    drop(external);
    let after_external = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 2);
    assert_eq!(after_external.queue_items.len(), 2);
    assert!(after_external.queue_items.iter().any(|e| e.issue == 99));

    svc.append_event("alpha", Some(99), "note", "owner", &serde_json::json!({"after": "ext"}))?;
    let after_resume = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 2);
    assert!(after_resume.recent_events.iter().any(|e| e.issue == Some(99)));

    drop(svc);
    drop(std::fs::remove_file(&db_path));
    drop(std::fs::remove_file(db_path.with_extension("db-wal")));
    drop(std::fs::remove_file(db_path.with_extension("db-shm")));
    Ok(())
}

#[test]
fn merged_event_falls_back_to_rebuild_and_updates_recent_done() -> Result<()> {
    let host = FakeHost::new();
    let store = Store::open_memory()?;
    let mut entry = make_entry("alpha", 7, IssueStage::Merged);
    entry.pr_number = Some(70);
    store.queue_upsert(&entry)?;

    let svc = DroverService::with_components(
        make_config(&["alpha"]),
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );

    let before = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 1);
    assert!(before.recent_done.is_empty());

    svc.append_event("alpha", Some(7), "merged", "bot", &serde_json::json!({"pr": 70}))?;
    let after = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 2);
    assert_eq!(after.recent_done.len(), 1);
    assert_eq!(after.recent_done.first().map(|d| d.issue), Some(7));
    Ok(())
}

#[test]
fn status_json_reuses_bytes_splices_now_and_invalidates_on_mutation() -> Result<()> {
    let host = FakeHost::new();
    let i1 = host.create_issue("JSON cached", "body", &[])?;
    let host_for_factory = host.clone();

    let svc = DroverService::with_components(
        make_config(&["alpha"]),
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_for_factory.clone()))),
    );

    let b1 = svc.status_json()?;
    let b2 = svc.status_json()?;
    let decoded1: StatusSnapshot = serde_json::from_slice(&b1)?;
    let decoded2: StatusSnapshot = serde_json::from_slice(&b2)?;
    if decoded1.now == decoded2.now {
        assert!(Arc::ptr_eq(&b1, &b2), "same-second status_json should reuse Arc<[u8]>");
    }
    assert!(decoded1.queue_items.is_empty());

    let _ = svc.queue_add("alpha", i1.number, "owner")?;
    let b3 = svc.status_json()?;
    assert!(!Arc::ptr_eq(&b2, &b3));
    let decoded3: StatusSnapshot = serde_json::from_slice(&b3)?;
    assert_eq!(decoded3.queue_items.len(), 1);
    assert_eq!(decoded3.queue_items.first().map(|e| e.issue), Some(i1.number));

    let mut snap = svc.status()?;
    snap.now = 999;
    let encoded_short = serde_json::to_vec(&snap)?;
    let offset = crate::service::json_tail_offset(&encoded_short, 999)
        .ok_or_else(|| anyhow!("expected json_tail_offset to match leading now field"))?;
    let tail = encoded_short
        .get(offset..)
        .ok_or_else(|| anyhow!("tail slice out of bounds"))?;
    let spliced = format!("{{\"now\":{}{}", 1_700_000_000_i64, std::str::from_utf8(tail)?);
    let reparsed: StatusSnapshot = serde_json::from_str(&spliced)?;
    assert_eq!(reparsed.now, 1_700_000_000);
    assert_eq!(reparsed.queue_items, snap.queue_items);
    assert_eq!(reparsed.repos, snap.repos);
    Ok(())
}

#[test]
fn noop_open_prs_cache_refresh_preserves_projection() -> Result<()> {
    let host = FakeHost::new();
    let _ = host.create_pr("External PR", "", "feat/ext", "staging")?;
    let host_for_factory = host.clone();

    let store = Store::open_memory()?;
    store.queue_upsert(&make_entry("alpha", 1, IssueStage::Merged))?;

    let svc = DroverService::with_components(
        make_config(&["alpha"]),
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_for_factory.clone()))),
    );

    let s1 = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 1);
    assert_eq!(s1.repos.first().map(|r| r.external_prs.len()), Some(1));

    let _ = svc.drive_now(Some("alpha"), "bot")?;
    let s2 = svc.status()?;
    assert_eq!(svc.status_projection_rebuilds(), 1);
    assert_eq!(s1.repos.as_ptr(), s2.repos.as_ptr());
    Ok(())
}

#[test]
fn status_json_reflects_heavy_check_held_by_another_process() -> Result<()> {
    let db_path = unique_temp_db("status-json-ci");
    let host = FakeHost::new();
    let mut cfg = make_config(&["alpha"]);
    cfg.max_heavy_in_flight = Some(2);
    if let Some(r) = cfg.repo.get_mut("alpha") {
        r.heavy = true;
    }
    let svc = DroverService::with_components(
        cfg,
        Store::open(&db_path)?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );

    let idle: StatusSnapshot = serde_json::from_slice(&svc.status_json()?)?;
    assert_eq!((idle.heavy.active, idle.heavy_in_flight), (0, 0));

    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(db_path.with_extension("ci.lock"))?;
    lock.lock()?;
    serde_json::to_writer(
        &lock,
        &serde_json::json!({
            "repo": "alpha", "issue": 4, "pr": 40, "branch": "drover/issue-4", "head": "abc",
            "heavy": true, "overflow": false,
        }),
    )?;
    let busy: StatusSnapshot = serde_json::from_slice(&svc.status_json()?)?;
    assert_eq!((busy.heavy.active, busy.heavy_in_flight), (1, 1));
    assert_eq!(busy.heavy.holders.first().map(|h| h.role.as_str()), Some("check"));

    lock.unlock()?;
    drop(lock);
    let released: StatusSnapshot = serde_json::from_slice(&svc.status_json()?)?;
    assert_eq!((released.heavy.active, released.heavy_in_flight), (0, 0));

    drop(svc);
    for ext in ["ci.lock", "db-wal", "db-shm"] {
        drop(std::fs::remove_file(db_path.with_extension(ext)));
    }
    drop(std::fs::remove_file(&db_path));
    Ok(())
}
