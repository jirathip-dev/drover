use crate::db::outbound::Delivery;
use crate::db::{is_round_grant_answer, Store};
use crate::model::{AskRecord, EventRecord, IssueStage, QueueEntry, WorkflowState, DEFAULT_DONE_HOURS};
use crate::records::apns::{ApnsEnv, ApnsToken, TokenKind, Warning};
use crate::test_support::queue_entry;
use anyhow::{anyhow, Result};
use serde_json::json;

const SHA: &str = "123456789abcdef0123456789abcdef012345678";
const OTHER: &str = "0000000000000000000000000000000000000001";

fn sample_entry(issue: u64, stage: IssueStage) -> QueueEntry {
    QueueEntry {
        title: Some(format!("Issue {issue}")),
        ..queue_entry("demo", issue, i64::try_from(issue).unwrap_or(0), stage)
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

fn token(kind: TokenKind, fill: &str, device: &str) -> ApnsToken {
    ApnsToken {
        token: fill.repeat(32),
        env: ApnsEnv::Production,
        kind,
        device_id: Some(device.to_string()),
        activity_id: (kind == TokenKind::Update).then(|| format!("activity-{fill}")),
        pinned: false,
    }
}

fn waiting_ask(store: &Store, issue: u64) -> Result<AskRecord> {
    store.queue_add("demo", issue, Some("t"), None, "test")?;
    let mut entry = store
        .queue_get("demo", issue)?
        .ok_or_else(|| anyhow!("queue row missing"))?;
    entry.stage = IssueStage::WaitingAsk;
    store.queue_upsert(&entry)?;
    store.create_ask(
        "demo",
        Some(issue),
        "recovery",
        "Stuck: retry or park?",
        &["Retry".into(), "Park issue".into()],
        "drover",
    )
}

#[test]
fn park_answer_parks_issue_and_other_answers_requeue() -> Result<()> {
    let store = Store::open_memory()?;
    let parked = waiting_ask(&store, 7)?;
    store.answer_ask(&parked.id, "park ISSUE", "owner")?;
    let entry = store.queue_get("demo", 7)?;
    assert_eq!(entry.as_ref().map(|e| e.stage), Some(IssueStage::Parked));
    assert!(entry.and_then(|e| e.waiting).is_some_and(|w| w.contains(&parked.id)));

    let by_number = waiting_ask(&store, 6)?;
    store.answer_ask(&by_number.id, "2", "owner")?;
    assert_eq!(store.queue_get("demo", 6)?.map(|e| e.stage), Some(IssueStage::Parked));

    let retried = waiting_ask(&store, 8)?;
    store.answer_ask(&retried.id, "Retry", "owner")?;
    assert_eq!(store.queue_get("demo", 8)?.map(|e| e.stage), Some(IssueStage::Queued));

    let free_text = waiting_ask(&store, 5)?;
    store.answer_ask(&free_text.id, "Parking lot is fine, use B", "owner")?;
    assert_eq!(store.queue_get("demo", 5)?.map(|e| e.stage), Some(IssueStage::Queued));
    Ok(())
}

#[test]
fn only_round_grant_options_credit_a_round() -> Result<()> {
    let store = Store::open_memory()?;
    let cases: [(u64, &[&str], &str, u32); 7] = [
        (
            20,
            &["Give one more fix round", "Park issue for owner inspection"],
            " give ONE more fix round ",
            2,
        ),
        (21, &["Rebase in another fix round", "Park issue"], "1", 2),
        (
            22,
            &["Give one more fix round", "Park issue for owner inspection"],
            "let me look first",
            3,
        ),
        (
            23,
            &["Give one more fix round", "Park issue for owner inspection"],
            "Parkk",
            3,
        ),
        (24, &["Retry impl lane", "Park issue"], "1", 3),
        (25, &["Retry impl lane", "Park issue"], "2", 3),
        (
            26,
            &["Give one more fix round", "Park issue for owner inspection"],
            "2",
            3,
        ),
    ];
    for (issue, options, answer, want_round) in cases {
        let mut entry = sample_entry(issue, IssueStage::WaitingAsk);
        entry.round = 3;
        store.queue_upsert(&entry)?;
        let options: Vec<String> = options.iter().map(|o| (*o).to_string()).collect();
        let ask = store.open_or_reuse_ask("demo", Some(issue), "escalate", "Spent", &options, "drover")?;
        store.answer_ask(&ask.id, answer, "owner")?;
        assert_eq!(
            store.queue_get("demo", issue)?.map(|e| e.round),
            Some(want_round),
            "answer {answer:?} to {options:?}"
        );
    }
    Ok(())
}

#[test]
fn park_answer_leaves_an_issue_outside_waiting_ask_alone() -> Result<()> {
    let store = Store::open_memory()?;
    let ask = waiting_ask(&store, 4)?;
    let mut entry = store
        .queue_get("demo", 4)?
        .ok_or_else(|| anyhow!("queue row missing"))?;
    entry.stage = IssueStage::Impl;
    store.queue_upsert(&entry)?;
    store.answer_ask(&ask.id, "Park issue", "owner")?;
    assert_eq!(store.queue_get("demo", 4)?.map(|e| e.stage), Some(IssueStage::Impl));
    Ok(())
}

#[test]
fn explicit_asks_are_never_merged_into_an_open_ask() -> Result<()> {
    let store = Store::open_memory()?;
    let first = waiting_ask(&store, 3)?;
    let second = store.create_ask("demo", Some(3), "recovery", "A different question", &[], "owner")?;
    assert_ne!(second.id, first.id);
    assert_eq!(second.question, "A different question");
    assert_eq!(store.list_asks(Some("demo"), true)?.len(), 2);
    store.answer_ask(&first.id, "Retry", "owner")?;
    let open = store.list_asks(Some("demo"), true)?;
    assert_eq!(
        open.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
        vec![second.id.as_str()]
    );
    Ok(())
}

#[test]
fn drive_never_takes_over_an_ask_opened_by_hand() -> Result<()> {
    let store = Store::open_memory()?;
    let manual = store.create_ask("demo", Some(5), "escalate", "Should we split this issue?", &[], "cli")?;
    let drive = store.open_or_reuse_ask("demo", Some(5), "escalate", "Failed review — proceed?", &[], "drover")?;
    assert_ne!(drive.id, manual.id, "drive must not reuse a hand-made ask");
    assert_eq!(drive.question, "Failed review — proceed?");
    let again = store.open_or_reuse_ask("demo", Some(5), "escalate", "Failed review again?", &[], "drover")?;
    assert_eq!(again.id, drive.id);
    assert_eq!(store.list_asks(Some("demo"), true)?.len(), 2);
    Ok(())
}

#[test]
fn drive_owned_column_is_added_to_an_old_asks_table() -> Result<()> {
    let path = std::env::temp_dir().join(format!("drover-asks-migrate-{}.db", std::process::id()));
    drop(std::fs::remove_file(&path));
    {
        let conn = rusqlite::Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE asks (id TEXT PRIMARY KEY, repo TEXT NOT NULL, issue INTEGER, kind TEXT NOT NULL,
             question TEXT NOT NULL, options TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'open', answer TEXT,
             answered_by TEXT, created_at INTEGER NOT NULL, answered_at INTEGER);
             INSERT INTO asks (id, repo, issue, kind, question, options, created_at)
             VALUES ('q1', 'demo', 2, 'escalate', 'Old card', '[]', 0);",
        )?;
    }
    let store = Store::open(&path)?;
    let drive = store.open_or_reuse_ask("demo", Some(2), "escalate", "New card", &[], "drover")?;
    assert_ne!(drive.id, "q1");
    drop(store);
    drop(std::fs::remove_file(&path));
    Ok(())
}

#[test]
fn a_corrupt_queue_json_column_is_an_error_not_a_reset() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("drover-corrupt-row-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let db = dir.join("drover.db");
    let store = Store::open(&db)?;
    let mut entry = sample_entry(9, IssueStage::Design);
    entry.workflow.done.push("design".into());
    store.queue_upsert(&entry)?;

    for (column, bad) in [
        ("workflow", "{not json"),
        ("blocked_by", "[1,"),
        ("failed_heads", "oops"),
    ] {
        let raw = rusqlite::Connection::open(&db)?;
        raw.execute(&format!("UPDATE queue_items SET {column} = ?1 WHERE issue = 9"), [bad])?;
        let err = store
            .queue_get("demo", 9)
            .err()
            .ok_or_else(|| anyhow!("corrupt {column} parsed as a default"))?;
        assert!(format!("{err:#}").contains("Conversion error"), "{column}: {err:#}");
        assert!(store.queue_list(Some("demo"), true).is_err(), "{column}");
        store.queue_upsert(&entry)?;
    }
    let back = store.queue_get("demo", 9)?.ok_or_else(|| anyhow!("row gone"))?;
    assert_eq!(back.workflow.done, vec!["design".to_string()]);
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn fleet_wide_asks_and_agent_keys_work() -> Result<()> {
    let store = Store::open_memory()?;
    let ask = store.create_ask(
        "demo",
        None,
        "deploy",
        "Promote staging to main?",
        &["Yes".into(), "Hold".into()],
        "drover",
    )?;
    assert_eq!(ask.issue, None);
    assert_eq!(store.list_asks(None, true)?.len(), 1);

    let answered = store.answer_ask(&ask.id, "Yes", "t3-code")?;
    assert_eq!(answered.status, "answered");
    assert_eq!(answered.answered_by.as_deref(), Some("t3-code"));
    assert_eq!(store.list_asks(None, true)?.len(), 0);

    let tok = store.create_agent_key("t3-code", false)?;
    let access = |tok: &str| -> Result<_> { Ok(store.verify_agent_key(tok)?.map(|k| (k.name, k.read_only))) };
    assert_eq!(access(&tok)?, Some(("t3-code".into(), false)));
    let watcher = store.create_agent_key("watcher", true)?;
    assert_eq!(access(&watcher)?, Some(("watcher".into(), true)));
    assert!(store.revoke_agent_key("t3-code")?);
    assert_eq!(access(&tok)?, None);
    Ok(())
}

#[test]
fn followup_line_that_leaves_the_digest_and_returns_counts_as_new() -> Result<()> {
    let store = Store::open_memory()?;
    let lines = strings(&["a", "b"]);
    assert_eq!(store.followup_first_seen("demo", &lines, 100)?, vec![100, 100]);
    assert_eq!(store.followup_first_seen("demo", &strings(&["b"]), 200)?, vec![100]);
    assert_eq!(store.followup_first_seen("demo", &lines, 300)?, vec![300, 100]);
    Ok(())
}

#[test]
fn workflow_column_is_added_to_existing_queue_db() -> Result<()> {
    let path = std::env::temp_dir().join(format!("drover-migrate-test-{}.db", std::process::id()));
    drop(std::fs::remove_file(&path));
    {
        let conn = rusqlite::Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE queue_items (
                repo TEXT NOT NULL, issue INTEGER NOT NULL, position INTEGER NOT NULL,
                stage TEXT NOT NULL DEFAULT 'queued', round INTEGER NOT NULL DEFAULT 0,
                blocked_by TEXT NOT NULL DEFAULT '[]', lane TEXT, pr_number INTEGER, pr_url TEXT,
                issue_url TEXT, title TEXT, head_sha TEXT, failed_heads TEXT NOT NULL DEFAULT '[]',
                last_verdict TEXT, waiting TEXT, updated_at INTEGER NOT NULL,
                PRIMARY KEY (repo, issue)
            );
            INSERT INTO queue_items (repo, issue, position, updated_at) VALUES ('demo', 3, 1, 0);",
        )?;
    }
    let store = Store::open(&path)?;
    let mut entry = store.queue_get("demo", 3)?.ok_or_else(|| anyhow!("old row missing"))?;
    assert_eq!(entry.workflow, WorkflowState::default());
    entry.workflow.done.push("design".into());
    store.queue_upsert(&entry)?;
    assert_eq!(
        store.queue_get("demo", 3)?.map(|e| e.workflow.done),
        Some(strings(&["design"]))
    );
    drop(store);
    drop(std::fs::remove_file(&path));
    Ok(())
}

#[test]
fn v1_sqlite_db_migrates_to_add_claim_columns() -> Result<()> {
    let path = std::env::temp_dir().join(format!("drover-claim-migrate-test-{}.db", std::process::id()));
    drop(std::fs::remove_file(&path));
    {
        let conn = rusqlite::Connection::open(&path)?;
        conn.execute_batch(
            "PRAGMA user_version = 1;
            CREATE TABLE queue_items (
                repo TEXT NOT NULL, issue INTEGER NOT NULL, position INTEGER NOT NULL,
                stage TEXT NOT NULL DEFAULT 'queued', round INTEGER NOT NULL DEFAULT 0,
                blocked_by TEXT NOT NULL DEFAULT '[]', lane TEXT, pr_number INTEGER, pr_url TEXT,
                pr_draft INTEGER NOT NULL DEFAULT 0, issue_url TEXT, title TEXT, head_sha TEXT,
                failed_heads TEXT NOT NULL DEFAULT '[]', last_verdict TEXT, waiting TEXT,
                updated_at INTEGER NOT NULL, workflow TEXT NOT NULL DEFAULT '{}',
                PRIMARY KEY (repo, issue)
            );
            INSERT INTO queue_items (repo, issue, position, updated_at) VALUES ('demo', 7, 10, 0);
            CREATE TABLE agent_keys (
                name TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL, revoked_at INTEGER
            );
            INSERT INTO agent_keys (name, token_hash, created_at) VALUES ('old', 'x', 0);",
        )?;
    }
    let store = Store::open(&path)?;
    let loaded = store.queue_get("demo", 7)?.ok_or_else(|| anyhow!("v1 row missing"))?;
    assert_eq!(loaded.claimed_by, None);
    assert_eq!(loaded.claimed_until, None);
    assert!(store.list_agent_keys()?.iter().all(|k| k.name == "old" && !k.read_only));
    assert_eq!(store.list_agent_keys()?.len(), 1);

    let (claimed, _) = store.queue_claim_with_event("demo", 7, None, None, "t3-code", Some(600), false, None, "cli")?;
    assert_eq!(claimed.claimed_by.as_deref(), Some("t3-code"));
    assert!(claimed.claimed_until.is_some());
    drop(store);
    drop(std::fs::remove_file(&path));
    Ok(())
}

#[test]
fn hand_made_retry_impl_ask_does_not_reset_impl_attempts() -> Result<()> {
    let store = Store::open_memory()?;
    let mut e = sample_entry(10, IssueStage::WaitingAsk);
    e.workflow.impl_attempts = 3;
    store.queue_upsert(&e)?;
    let opts = vec!["Retry impl lane".into(), "Park issue".into()];
    let manual = store.create_ask("demo", Some(10), "owner", "Manual", &opts, "owner")?;
    store.answer_ask(&manual.id, "Retry impl lane", "owner")?;
    let after = store.queue_get("demo", 10)?.ok_or_else(|| anyhow!("missing entry"))?;
    assert_eq!(after.workflow.impl_attempts, 3);
    Ok(())
}

#[test]
fn extra_round_options_grant_a_round_however_worded() -> Result<()> {
    let opts = |o: &[&str]| o.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    assert!(is_round_grant_answer("Give one more fix round", &[]));
    assert!(is_round_grant_answer("Rebase in another fix round", &[]));
    let v1 = opts(&["Give one more fix round (round 4 of 3)", "Park"]);
    assert!(is_round_grant_answer("give one more fix round (round 4 of 3)", &v1));
    let other = opts(&["Try another fix round with a rebase", "Park issue"]);
    assert!(is_round_grant_answer("Try another fix round with a rebase", &other));
    assert!(!is_round_grant_answer("sure, one more fix round I guess", &v1));
    assert!(!is_round_grant_answer("Park", &v1));
    assert!(!is_round_grant_answer("Retry impl lane", &opts(&["Retry impl lane"])));

    let store = Store::open_memory()?;
    let mut entry = sample_entry(30, IssueStage::WaitingAsk);
    entry.round = 3;
    store.queue_upsert(&entry)?;
    let ask = store.open_or_reuse_ask("demo", Some(30), "escalate", "Spent", &v1, "drover")?;
    store.answer_ask(&ask.id, "1", "owner")?;
    let after = store
        .queue_get("demo", 30)?
        .ok_or_else(|| anyhow!("queue row missing"))?;
    assert_eq!((after.stage, after.round), (IssueStage::Queued, 2));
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

fn seqs(events: &[EventRecord]) -> Vec<i64> {
    events.iter().map(|e| e.seq).collect()
}

#[test]
fn before_seq_pages_back_through_every_event_newest_first() -> Result<()> {
    let store = Store::open_memory()?;
    let mut all = Vec::new();
    for i in 0..7 {
        all.push(store.append_event("demo", Some(i), "tick", "test", &json!({}))?.seq);
    }
    store.append_event("other", None, "tick", "test", &json!({}))?;
    all.reverse();

    let first = store.list_events(Some("demo"), None, &[], 3)?;
    assert_eq!(seqs(&first), all.get(..3).unwrap_or_default());
    let mut cursor = first.last().map(|e| e.seq);
    let mut paged = seqs(&first);
    while let Some(before) = cursor {
        let page = store.list_events(Some("demo"), Some(before), &[], 3)?;
        assert!(page.iter().all(|e| e.seq < before && e.repo == "demo"));
        paged.extend(seqs(&page));
        cursor = page.last().map(|e| e.seq);
    }
    assert_eq!(paged, all);

    let fleet = store.list_events(None, all.first().copied(), &[], 500)?;
    assert_eq!(seqs(&fleet), all.get(1..).unwrap_or_default());
    Ok(())
}

#[test]
fn kind_filter_keeps_any_of_several_kinds_and_combines_with_the_cursor() -> Result<()> {
    let store = Store::open_memory()?;
    let mut kept = Vec::new();
    for kind in [
        "merged",
        "review-verdict",
        "lane-ended",
        "verify-verdict",
        "review-verdict",
        "merged",
    ] {
        let ev = store.append_event("demo", Some(1), kind, "test", &json!({}))?;
        if kind == "review-verdict" || kind == "verify-verdict" {
            kept.push(ev.seq);
        }
    }
    kept.reverse();
    let kinds = vec!["review-verdict".to_string(), "verify-verdict".to_string()];

    let verdicts = store.list_events(Some("demo"), None, &kinds, 100)?;
    assert_eq!(seqs(&verdicts), kept);

    let older = store.list_events(Some("demo"), kept.first().copied(), &kinds, 100)?;
    assert_eq!(seqs(&older), kept.get(1..).unwrap_or_default());

    let merged = store.list_events(None, None, &["merged".to_string()], 1)?;
    assert_eq!(merged.len(), 1);
    assert!(merged.iter().all(|e| e.kind == "merged"));

    let none = store.list_events(Some("demo"), None, &["nope".to_string()], 100)?;
    assert_eq!(seqs(&none), Vec::<i64>::new());
    Ok(())
}

fn linux_delivery(sha: &str) -> Delivery {
    Delivery {
        repo: "demo".into(),
        destination: "project:pilot.yml".into(),
        sha: sha.into(),
        check: None,
    }
}

#[test]
fn reserved_runs_survive_restart_and_duplicate_workers_cannot_enter() -> Result<()> {
    let path = std::env::temp_dir().join(format!("drover-outbound-{}-{}.db", std::process::id(), Store::now_ts()));
    let d = linux_delivery(SHA);
    {
        let db = Store::open(&path)?;
        let peer = Store::open(&path)?;
        assert!(db.reserve_delivery(&d, 800, 2)?);
        assert!(!peer.reserve_delivery(&d, 801, 2)?);
        assert!(!peer.reserve_delivery(&linux_delivery(OTHER), 802, 2)?);
    }
    {
        let reopened = Store::open(&path)?;
        assert_eq!(reopened.active_linux("demo")?, Some((d.clone(), None)));
        assert!(!reopened.reserve_delivery(&d, 86400, 2)?);
        reopened.acknowledge_delivery(&d, 12, None)?;
        assert!(reopened.finish_linux(&d, 13, true, "other").is_err());
        reopened.finish_linux(&d, 12, false, "url")?;
        assert!(!reopened.reserve_delivery(&d, 86401, 2)?);
    }
    std::fs::remove_file(path)?;
    Ok(())
}

#[test]
fn utc_budget_counts_attempts_across_workflow_changes() -> Result<()> {
    let db = Store::open_memory()?;
    let d = linux_delivery(SHA);
    assert!(db.reserve_delivery(&d, 86399, 1)?);
    db.acknowledge_delivery(&d, 2, None)?;
    db.finish_linux(&d, 2, true, "url")?;
    let mut next = linux_delivery(OTHER);
    next.destination = "other".into();
    assert!(!db.reserve_delivery(&next, 86399, 1)?);
    assert!(db.reserve_delivery(&next, 86400, 1)?);
    assert!(!db.reserve_delivery(&linux_delivery(OTHER), 86401, 4)?);
    Ok(())
}

#[test]
fn a_warning_that_outlasts_the_quiet_window_alerts_once_for_all_repos() -> Result<()> {
    let store = Store::open_memory()?;
    let raise = |scope: &str, now: i64| store.apns_set_warning(Warning::Recovery, scope, true, now);
    assert!(raise("a", 1_000)?);
    assert!(!raise("b", 1_100)?);
    assert!(!raise("c", 1_200)?);
    assert!(!raise("b", 1_899)?);
    assert!(raise("b", 1_900)?, "still active when the quiet window ends");
    assert!(!raise("c", 1_901)?);
    assert!(!raise("c", 5_000)?, "the shared alert already spoke for it");
    assert!(!raise("b", 5_000)?);
    Ok(())
}

#[test]
fn a_push_is_claimed_once_and_never_against_a_changed_token() -> Result<()> {
    let store = Store::open_memory()?;
    let mut activity = token(TokenKind::Update, "dd", "phone");
    let read = || -> Result<_> { store.apns_tokens()?.pop().ok_or_else(|| anyhow!("no token")) };
    store.apns_register(&activity, 10)?;
    let planned = read()?;
    assert!(store.apns_claim(&planned, Some("x"), 20)?);
    assert!(!store.apns_claim(&planned, Some("x"), 20)?, "a second process loses");

    let planned = read()?;
    activity.pinned = true;
    store.apns_register(&activity, 10)?;
    assert!(
        !store.apns_claim(&planned, Some("end"), 30)?,
        "pinned after the end was planned"
    );
    assert!(!store.apns_prune(&planned)?);

    let planned = read()?;
    store.apns_register(&activity, 11)?;
    assert!(!store.apns_prune(&planned)?, "registered again since it was read");
    assert!(store.apns_prune(&read()?)?);
    Ok(())
}
