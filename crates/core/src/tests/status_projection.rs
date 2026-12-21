//! Correctness tests for the CQRS materialized `StatusProjection`, `SharedSlice`, zero-hydration idle drive, and
//! `push_escalation_swap` no-op write elision (#137 / #174).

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

#[test]
fn status_projection_shares_slices_and_invalidates_on_db_writes() -> Result<()> {
    let host = FakeHost::new();
    let cfg = make_config(&["alpha", "beta"]);
    let store = Store::open_memory()?;
    store.queue_upsert(&make_entry("alpha", 1, IssueStage::Queued))?;
    store.queue_upsert(&make_entry("beta", 2, IssueStage::Impl))?;

    let svc = DroverService::with_components(
        cfg,
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );

    // First poll builds and caches projection; second poll hits cache with O(1) SharedSlice pointer reuse.
    let s1 = svc.status()?;
    let s2 = svc.status()?;
    assert_eq!(s1.queue_items.len(), 2);
    assert_eq!(s1.queue_items.as_ptr(), s2.queue_items.as_ptr());
    assert_eq!(s1.repos.as_ptr(), s2.repos.as_ptr());
    assert_eq!(s1.recent_events.as_ptr(), s2.recent_events.as_ptr());

    // Queue write invalidates projection immediately.
    svc.with_store(|s| s.queue_upsert(&make_entry("alpha", 3, IssueStage::Queued)))?;
    let s3 = svc.status()?;
    assert_eq!(s3.queue_items.len(), 3);
    assert_ne!(s1.queue_items.as_ptr(), s3.queue_items.as_ptr());

    // Ask write invalidates projection immediately.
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

    // Answering the ask invalidates projection immediately.
    svc.with_store(|s| s.answer_ask(&ask.id, "Yes", "owner"))?;
    let s5 = svc.status()?;
    assert!(s5.open_asks.is_empty());

    // Event append invalidates projection immediately.
    svc.append_event("beta", Some(2), "note", "owner", &serde_json::json!({"ok": true}))?;
    let s6 = svc.status()?;
    assert!(s6.recent_events.iter().any(|e| e.kind == "note" && e.repo == "beta"));

    // Active account update invalidates projection immediately.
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
    let host = FakeHost::new();
    let cfg = make_config(&["alpha"]);
    let store = Store::open(&db_path)?;
    store.queue_upsert(&make_entry("alpha", 1, IssueStage::Queued))?;

    let svc = DroverService::with_components(
        cfg,
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );

    let s1 = svc.status()?;
    let s2 = svc.status()?;
    assert_eq!(s1.queue_items.len(), 1);
    assert_eq!(s1.queue_items.as_ptr(), s2.queue_items.as_ptr());

    // Write via the service's writer connection; the separate read_store connection must see PRAGMA data_version bump.
    svc.with_store(|s| s.queue_upsert(&make_entry("alpha", 2, IssueStage::Impl)))?;
    let s3 = svc.status()?;
    assert_eq!(s3.queue_items.len(), 2);

    // Write via an independent external connection (simulating another process writing to state_db).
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

    // Different done_hours queries must not cross-contaminate the cached projection.
    let with_24h = svc.status_with_done_hours(24)?;
    assert_eq!(with_24h.recent_done.len(), 1);
    let with_0h = svc.status_with_done_hours(0)?;
    assert!(with_0h.recent_done.is_empty());

    // Pausing a repo updates config_gen and immediately invalidates the projection.
    let updated = svc.set_repo_paused("alpha", true, "owner")?;
    assert!(updated.paused);
    let after_pause = svc.status()?;
    assert_eq!(after_pause.repos.first().map(|r| r.paused), Some(true));

    // Replacing config updates config_gen and configured providers immediately.
    svc.replace_config(make_config(&["alpha", "gamma"]))?;
    let after_replace = svc.status()?;
    let names: Vec<&str> = after_replace.repos.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "gamma"]);

    // With TTL = 0, every status poll fetches fresh open PRs and never serves a stale projection.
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

    // Full StatusSnapshot JSON round-trip with SharedSlice fields.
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
    // Plain merged & closed rows: excluded from drive candidates.
    store.queue_upsert(&make_entry("alpha", 1, IssueStage::Merged))?;
    store.queue_upsert(&make_entry("alpha", 2, IssueStage::Closed))?;
    // Merged row with pending rethink follow-through: MUST be included.
    let mut follow = make_entry("alpha", 3, IssueStage::Merged);
    follow.waiting = Some(FOLLOW_THROUGH_PENDING.to_string());
    store.queue_upsert(&follow)?;
    // Merged row still holding an orphan lane: MUST be included.
    let mut orphan = make_entry("alpha", 4, IssueStage::Merged);
    orphan.lane = Some("drv-alpha-4".to_string());
    store.queue_upsert(&orphan)?;
    // Active queued row blocked on merged issue #1: MUST be included.
    let mut blocked = make_entry("alpha", 5, IssueStage::Queued);
    blocked.blocked_by = vec![1];
    store.queue_upsert(&blocked)?;

    let candidates = store.queue_list_drive_candidates("alpha", FOLLOW_THROUGH_PENDING)?;
    let ids: Vec<u64> = candidates.iter().map(|e| e.issue).collect();
    assert_eq!(ids, vec![3, 4, 5]);

    // Lazy done_issues lookup finds completed merged/closed issues while excluding pending follow-through (#3).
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

    // Initial (false, false) on missing row is a no-op write.
    let (before, now) = store.push_escalation_swap("alpha", Some(false), false)?;
    assert_eq!((before, now), ((false, false), (false, false)));
    assert_eq!(store.state_version()?, v0);

    // Entering rate-limit persists and bumps state_version.
    let (before, now) = store.push_escalation_swap("alpha", Some(true), false)?;
    assert_eq!((before, now), ((false, false), (true, false)));
    let v1 = store.state_version()?;
    assert_ne!(v1, v0);

    // Staying in rate-limit elides write and preserves previous state.
    let (before, now) = store.push_escalation_swap("alpha", Some(true), false)?;
    assert_eq!((before, now), ((true, false), (true, false)));
    assert_eq!(store.state_version()?, v1);

    // Leaving rate-limit persists and bumps state_version.
    let (before, now) = store.push_escalation_swap("alpha", Some(false), false)?;
    assert_eq!((before, now), ((true, false), (false, false)));
    let v2 = store.state_version()?;
    assert_ne!(v2, v1);

    // Remaining clear elides write.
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

    // Open PRs snapshot recorded during idle fast-path is immediately visible via status().
    let snap = svc.status()?;
    assert_eq!(snap.repos.first().map(|r| r.external_prs.len()), Some(1));
    Ok(())
}
