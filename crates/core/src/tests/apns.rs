use super::*;
use crate::db::Store;
use crate::model::AskRecord;
use crate::push::apns::tests::{token, FakeRelay, Request};
use crate::push::apns::{ApnsEnv, TokenFilter, TokenKind};
use crate::records::apns::Warning;
use crate::shed::FakeLaneRunner;
use anyhow::anyhow;
use serde_json::{json, Value};

const PRIVATE: &str = "Globex";

struct Fleet {
    svc: DroverService,
    relay: FakeRelay,
    lanes: Arc<FakeLaneRunner>,
    host: FakeHost,
    root: crate::scratch::ScratchDir,
}

impl Fleet {
    fn new(name: &str) -> Result<Self> {
        let relay = FakeRelay::start(name)?;
        let root = crate::scratch::ScratchDir::new(name)?;
        let (svc, host, lanes) = demo_service(RepoConfig {
            private_names: vec![PRIVATE.into()],
            ..RepoConfig::default()
        })?;
        let mut cfg = svc.config_snapshot()?;
        cfg.push.apns = relay.config();
        cfg.min_free_disk_gb = Some(0);
        cfg.work_dir = root.join("work");
        let shared = host.clone();
        let svc = DroverService::with_components(
            cfg,
            Store::open_memory()?,
            lanes.clone(),
            Arc::new(DummyWorktree { checks_ok: true }),
            Arc::new(move |_| Ok(Box::new(shared.clone()))),
        )
        .with_inline_push(Arc::new(crate::push::tests::FakeTransport::default()));
        Ok(Self {
            svc,
            relay,
            lanes,
            host,
            root,
        })
    }

    fn register(&self, kind: TokenKind, fill: &str) -> Result<()> {
        self.svc.apns_register(token(kind, fill, "phone"), "test")
    }

    fn ask(&self) -> Result<AskRecord> {
        self.svc.create_ask(
            "demo",
            Some(3),
            "owner",
            "Ship the Globex widget?",
            &["Ship Globex".into()],
            "test",
        )
    }

    fn age_sends(&self) -> Result<()> {
        self.svc.with_store(|s| {
            for row in s.apns_tokens()? {
                s.apns_claim(&row, row.sent.as_deref(), row.sent_at - 100)?;
            }
            Ok(())
        })
    }

    fn tokens(&self) -> Result<Vec<String>> {
        let rows = self.svc.with_store(Store::apns_tokens)?;
        Ok(rows
            .into_iter()
            .map(|r| r.token.token.chars().take(2).collect())
            .collect())
    }

    fn last_event(&self, kind: &str) -> Result<Value> {
        let events = self.svc.with_store(|s| s.list_events(None, None, &[kind.into()], 1))?;
        Ok(events.first().map_or_default(|e| e.data.clone()))
    }
}

fn events(seen: &[Request]) -> Vec<&str> {
    seen.iter().map(Request::event).collect()
}

fn kinds(seen: &[Request]) -> Vec<&str> {
    seen.iter().map(|r| r.text("/payload/kind")).collect()
}

fn counter(r: &Request, name: &str) -> Option<u64> {
    r.body
        .pointer(&format!("/payload/aps/content-state/{name}"))
        .and_then(Value::as_u64)
}

#[test]
fn ask_alerts_reach_each_environment_without_private_text() -> Result<()> {
    let fleet = Fleet::new("apns-ask")?;
    fleet.register(TokenKind::Alert, "aa")?;
    let mut debug = token(TokenKind::Alert, "bb", "phone");
    debug.env = ApnsEnv::Sandbox;
    fleet.svc.apns_register(debug, "test")?;
    fleet.register(TokenKind::Start, "cc")?;
    assert!(fleet.svc.apns_ready()?);
    assert!(fleet.relay.take().is_empty(), "a quiet fleet sends nothing");

    let ask = fleet.ask()?;
    let seen = fleet.relay.take();
    let routes: Vec<_> = seen
        .iter()
        .map(|r| {
            (
                r.text("/token").chars().take(2).collect::<String>(),
                r.text("/env").to_string(),
                r.text("/topic").to_string(),
            )
        })
        .collect();
    let route = |t: &str, env: &str, topic: &str| (t.to_string(), env.to_string(), topic.to_string());
    assert_eq!(
        routes,
        vec![
            route("aa", "production", "com.example.drover"),
            route("bb", "sandbox", "com.example.drover"),
            route("cc", "production", "com.example.drover.push-type.liveactivity"),
        ]
    );
    for alert in seen.iter().take(2) {
        assert_eq!(alert.text("/payload/url"), format!("drover://asks/{}", ask.id));
        assert_eq!(alert.text("/payload/ask_id"), ask.id);
    }
    for request in &seen {
        for secret in [PRIVATE, "Ship", "widget", "demo", "example/demo", "#3"] {
            assert!(!request.raw.contains(secret), "{secret} leaked in {}", request.raw);
        }
    }
    let state = seen
        .last()
        .and_then(|r| r.body.pointer("/payload/aps/content-state"))
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("no counters"))?;
    assert!(state.values().all(Value::is_u64), "{state:?}");
    let sent = fleet.last_event("apns-sent")?;
    assert_eq!(sent, json!({ "kind": "ask", "sent": 2, "pruned": 0, "errors": [] }));
    let logged = fleet.svc.with_store(|s| s.list_events(None, None, &[], 100))?;
    assert!(logged.iter().all(|e| !e.data.to_string().contains(&"aa".repeat(8))));
    Ok(())
}

#[test]
fn a_mirror_intake_ask_alerts_at_once_without_the_issue_text() -> Result<()> {
    let fleet = Fleet::new("apns-intake")?;
    fleet.register(TokenKind::Alert, "aa")?;
    let ask = fleet.svc.create_ask_with_state(
        "demo",
        crate::model::events::INTAKE_ASK_KIND,
        "Copy the outside report?",
        &["Copy".into(), "Skip".into()],
        "test",
        "intake-test",
        |id| json!({ "ask": id }),
    )?;
    let seen = fleet.relay.take();
    assert_eq!(seen.len(), 1);
    for request in &seen {
        assert_eq!(request.text("/payload/ask_id"), ask.id);
        assert!(!request.raw.contains("outside report"), "{}", request.raw);
    }
    Ok(())
}

#[test]
fn dead_tokens_are_pruned_and_other_refusals_are_kept() -> Result<()> {
    let fleet = Fleet::new("apns-prune")?;
    for (fill, device) in [("aa", "a"), ("bb", "b"), ("cc", "c"), ("dd", "d")] {
        fleet.svc.apns_register(token(TokenKind::Alert, fill, device), "test")?;
    }
    fleet.register(TokenKind::Start, "ee")?;
    fleet
        .relay
        .answer(&"aa".repeat(32), 410, r#"{"reason":"Unregistered"}"#);
    fleet
        .relay
        .answer(&"bb".repeat(32), 400, r#"{"reason":"BadDeviceToken"}"#);
    fleet.relay.answer(&"cc".repeat(32), 400, r#"{"reason":"BadTopic"}"#);
    fleet.relay.answer(&"ee".repeat(32), 410, "");
    fleet.ask()?;
    assert_eq!(fleet.tokens()?, vec!["cc", "dd"]);
    assert_eq!(
        fleet.last_event("apns-sent")?,
        json!({ "kind": "ask", "sent": 1, "pruned": 2, "errors": ["HTTP 400 BadTopic"] })
    );
    assert_eq!(fleet.last_event("apns-activity")?.get("pruned"), Some(&json!(1)));
    Ok(())
}

#[test]
fn an_ask_starts_one_activity_that_ends_when_the_fleet_is_clear() -> Result<()> {
    let fleet = Fleet::new("apns-activity")?;
    fleet.register(TokenKind::Start, "cc")?;
    let first = fleet.ask()?;
    assert_eq!(events(&fleet.relay.take()), vec!["start"]);

    fleet.register(TokenKind::Update, "dd")?;
    fleet.register(TokenKind::Start, "ce")?;
    let second = fleet.ask()?;
    let seen = fleet.relay.take();
    assert_eq!(events(&seen), vec!["update"], "the second ask waits out the debounce");
    assert_eq!(seen.first().and_then(|r| counter(r, "open_asks")), Some(1));

    fleet.age_sends()?;
    fleet.svc.answer_ask(&first.id, "Ship Globex", "owner")?;
    assert!(fleet.relay.take().is_empty(), "back to one open ask, already shown");
    fleet.svc.answer_ask(&second.id, "Ship Globex", "owner")?;
    let seen = fleet.relay.take();
    assert_eq!(events(&seen), vec!["end"]);
    assert_eq!(seen.first().and_then(|r| counter(r, "open_asks")), Some(0));
    assert_eq!(fleet.tokens()?, vec!["ce"], "the ended activity's token is gone");

    fleet.age_sends()?;
    fleet.ask()?;
    assert_eq!(events(&fleet.relay.take()), vec!["start"], "a new episode starts again");
    Ok(())
}

#[test]
fn a_pinned_activity_is_updated_but_never_ended() -> Result<()> {
    let fleet = Fleet::new("apns-pinned")?;
    fleet.register(TokenKind::Start, "cc")?;
    let mut pinned = token(TokenKind::Update, "dd", "phone");
    pinned.pinned = true;
    fleet.svc.apns_register(pinned.clone(), "test")?;
    assert_eq!(events(&fleet.relay.take()), vec!["update"]);

    fleet.age_sends()?;
    let ask = fleet.ask()?;
    assert_eq!(events(&fleet.relay.take()), vec!["update"], "no second activity starts");
    fleet.age_sends()?;
    fleet.svc.answer_ask(&ask.id, "Ship Globex", "owner")?;
    let seen = fleet.relay.take();
    assert_eq!(events(&seen), vec!["update"]);
    assert_eq!(seen.first().and_then(|r| counter(r, "open_asks")), Some(0));
    assert_eq!(fleet.tokens()?, vec!["cc", "dd"]);

    pinned.pinned = false;
    fleet.svc.apns_register(pinned, "test")?;
    assert_eq!(events(&fleet.relay.take()), vec!["end"], "unpinned while clear");
    Ok(())
}

#[test]
fn fleet_warnings_alert_once_and_hold_the_activity_open() -> Result<()> {
    let fleet = Fleet::new("apns-warn")?;
    fleet.register(TokenKind::Alert, "aa")?;
    fleet.register(TokenKind::Start, "cc")?;
    add_rate_limited_lane(&fleet.lanes)?;
    fleet.svc.drive_now(Some("demo"), "test")?;
    fleet.svc.drive_now(Some("demo"), "test")?;
    let seen = fleet.relay.take();
    assert_eq!(kinds(&seen), vec!["rate-limit", ""]);
    assert_eq!(seen.first().map(|r| r.text("/payload/url")), Some("drover://status"));
    assert_eq!(seen.last().and_then(|r| counter(r, "alerts")), Some(1));
    assert_eq!(seen.last().and_then(|r| counter(r, "active_lanes")), Some(1));

    fleet.register(TokenKind::Update, "dd")?;
    fleet.age_sends()?;
    fleet.relay.take();
    fleet.lanes.with_state(|s| s.lanes.clear())?;
    fleet.svc.drive_now(Some("demo"), "test")?;
    assert_eq!(events(&fleet.relay.take()), vec!["end"]);

    for kind in [Warning::Disk, Warning::DriveError, Warning::Recovery] {
        fleet.svc.apns_warn(kind, "demo", true);
        assert_eq!(kinds(&fleet.relay.take()).first(), Some(&kind.as_str()));
        fleet.svc.apns_warn(kind, "demo", false);
        fleet.svc.apns_warn(kind, "demo", true);
        assert!(
            !kinds(&fleet.relay.take()).contains(&kind.as_str()),
            "a flapping warning stays quiet"
        );
    }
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
fn a_dead_pinned_activity_gives_way_to_a_new_start() -> Result<()> {
    let fleet = Fleet::new("apns-uncover")?;
    let mut pinned = token(TokenKind::Update, "dd", "phone");
    pinned.pinned = true;
    fleet.register(TokenKind::Start, "cc")?;
    fleet.svc.apns_register(pinned, "test")?;
    fleet.age_sends()?;
    fleet.relay.take();
    fleet.relay.answer(&"dd".repeat(32), 410, "");
    fleet.ask()?;
    assert_eq!(events(&fleet.relay.take()), vec!["update", "start"]);
    assert_eq!(fleet.tokens()?, vec!["cc"]);
    Ok(())
}

#[test]
fn an_unregistered_pinned_activity_gives_way_to_a_new_start() -> Result<()> {
    let fleet = Fleet::new("apns-unpin")?;
    fleet.register(TokenKind::Start, "cc")?;
    for fill in ["dd", "de"] {
        let mut pinned = token(TokenKind::Update, fill, "phone");
        pinned.pinned = true;
        fleet.svc.apns_register(pinned, "test")?;
    }
    fleet.age_sends()?;
    fleet.ask()?;
    assert_eq!(events(&fleet.relay.take()), vec!["update"; 4]);

    let mut filter = TokenFilter {
        kinds: vec![TokenKind::Start, TokenKind::Update],
        activity_id: Some("activity-dd".into()),
        ..TokenFilter::default()
    };
    assert_eq!(fleet.svc.apns_unregister(filter.clone(), "test")?, 1);
    assert!(fleet.relay.take().is_empty(), "the other activity still shows");
    filter.activity_id = Some("activity-de".into());
    assert_eq!(fleet.svc.apns_unregister(filter, "test")?, 1);
    assert_eq!(
        events(&fleet.relay.take()),
        vec!["start"],
        "without waiting for a drive"
    );

    fleet.age_sends()?;
    fleet.ask()?;
    fleet.svc.drive_now(None, "test")?;
    assert!(fleet.relay.take().is_empty(), "started once");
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

#[test]
fn asks_opened_directly_in_the_store_alert_once_on_the_next_drive() -> Result<()> {
    let fleet = Fleet::new("apns-store-ask")?;
    fleet.register(TokenKind::Alert, "aa")?;
    let ask = fleet
        .svc
        .with_store(|s| s.create_ask("demo", None, "public-finding", "Globex?", &[], "drive"))?;
    fleet.svc.drive_now(None, "test")?;
    fleet.svc.drive_now(None, "test")?;
    let seen = fleet.relay.take();
    assert_eq!(kinds(&seen), vec!["ask"]);
    assert_eq!(seen.first().map(|r| r.text("/payload/ask_id")), Some(ask.id.as_str()));
    let late = Store::now_ts() + 7_200;
    fleet
        .svc
        .with_store(|s| s.create_ask("demo", None, "owner", "Old?", &[], "drive"))?;
    assert_eq!(
        fleet.svc.with_store(|s| s.apns_new_asks(late))?,
        vec![],
        "old asks stay quiet"
    );
    Ok(())
}

#[test]
fn a_failed_drive_and_a_low_disk_raise_and_clear_their_warnings() -> Result<()> {
    let Fleet {
        svc, relay, host, root, ..
    } = Fleet::new("apns-hooks")?;
    let mut cfg = svc.config_snapshot()?;
    cfg.min_free_disk_gb = Some(u64::MAX >> 30);
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail = Arc::clone(&failing);
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| {
            anyhow::ensure!(!fail.load(std::sync::atomic::Ordering::SeqCst), "Globex host is down");
            Ok(Box::new(host.clone()))
        }),
    )
    .with_inline_push(Arc::new(crate::push::tests::FakeTransport::default()))
    .with_drive_lock_for_test(root.join("drive.lock"));
    svc.apns_register(token(TokenKind::Alert, "aa", "phone"), "test")?;
    svc.drive_now(None, "test")?;
    let seen = relay.take();
    assert_eq!(kinds(&seen), vec!["drive-error", "disk"]);
    assert!(seen.iter().all(|r| !r.raw.contains(PRIVATE) && !r.raw.contains("demo")));
    let active = |svc: &DroverService| svc.with_store(Store::apns_warnings);
    assert_eq!(active(&svc)?.len(), 2);

    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    svc.drive_now(None, "test")?;
    assert_eq!(active(&svc)?, vec![("disk".to_string(), "reserve".to_string())]);
    Ok(())
}

#[test]
fn an_unreachable_relay_is_reported_once_and_retried() -> Result<()> {
    let fleet = Fleet::new("apns-down")?;
    let mut cfg = fleet.svc.config_snapshot()?;
    let unused = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let live = cfg.push.apns.relay_url.replace(format!("http://{unused}/push"));
    let host = fleet.host.clone();
    let build = |cfg: Config, store: Store| {
        let host = host.clone();
        DroverService::with_components(
            cfg,
            store,
            Arc::new(FakeLaneRunner::new()),
            Arc::new(DummyWorktree { checks_ok: true }),
            Arc::new(move |_| Ok(Box::new(host.clone()))),
        )
        .with_inline_push(Arc::new(crate::push::tests::FakeTransport::default()))
    };
    let db = fleet.root.join("drover.db");
    let svc = build(cfg.clone(), Store::open(&db)?);
    svc.apns_register(token(TokenKind::Alert, "aa", "phone"), "test")?;
    svc.apns_register(token(TokenKind::Start, "cc", "phone"), "test")?;
    svc.create_ask("demo", None, "owner", "Ship it?", &[], "test")?;
    let age = |svc: &DroverService| {
        svc.with_store(|s| {
            for row in s.apns_tokens()? {
                assert_eq!(row.sent, None, "a failed start is not counted as shown");
                s.apns_claim(&row, None, row.sent_at - 100)?;
            }
            Ok(())
        })
    };
    age(&svc)?;
    svc.drive_now(None, "test")?;
    age(&svc)?;
    let failures = svc.with_store(|s| s.list_events(None, None, &["apns-activity".into()], 10))?;
    assert_eq!(failures.len(), 1, "{failures:?}");
    drop(svc);

    cfg.push.apns.relay_url = live;
    let svc = build(cfg, Store::open(&db)?);
    svc.drive_now(None, "test")?;
    assert_eq!(events(&fleet.relay.take()), vec!["start"]);
    Ok(())
}

#[test]
fn registration_replaces_a_devices_token_and_removal_is_scoped() -> Result<()> {
    let fleet = Fleet::new("apns-register")?;
    fleet.register(TokenKind::Alert, "aa")?;
    fleet.register(TokenKind::Alert, "ab")?;
    fleet.register(TokenKind::Start, "cc")?;
    let mut debug = token(TokenKind::Alert, "ab", "phone");
    debug.env = ApnsEnv::Sandbox;
    fleet.svc.apns_register(debug, "test")?;
    assert_eq!(
        fleet.tokens()?,
        vec!["ab", "ab", "cc"],
        "one per device and environment"
    );

    let mut filter = TokenFilter {
        kinds: vec![TokenKind::Alert],
        device_id: Some("phone".into()),
        env: Some(ApnsEnv::Sandbox),
        ..TokenFilter::default()
    };
    assert_eq!(fleet.svc.apns_unregister(filter.clone(), "test")?, 1);
    filter.env = None;
    assert_eq!(fleet.svc.apns_unregister(filter.clone(), "test")?, 1);
    assert_eq!(fleet.svc.apns_unregister(filter, "test")?, 0);
    assert_eq!(fleet.tokens()?, vec!["cc"]);
    Ok(())
}

#[test]
fn nothing_is_sent_or_tracked_until_apns_is_enabled() -> Result<()> {
    let (svc, _, _) = demo_service(RepoConfig::default())?;
    let svc = svc.with_inline_push(Arc::new(crate::push::tests::FakeTransport::default()));
    svc.apns_register(token(TokenKind::Alert, "aa", "phone"), "test")?;
    assert!(!svc.apns_ready()?);
    svc.apns_warn(Warning::Disk, "reserve", true);
    svc.create_ask("demo", None, "owner", "Ship it?", &[], "test")?;
    assert_eq!(svc.with_store(Store::apns_warnings)?, vec![]);
    let sent = svc.with_store(|s| s.list_events(None, None, &["apns-sent".into(), "apns-activity".into()], 5))?;
    assert_eq!(sent, vec![]);
    Ok(())
}

#[test]
fn draining_finishes_the_background_workers_queue() -> Result<()> {
    let relay = FakeRelay::start("apns-worker")?;
    let (svc, _, _) = demo_service(RepoConfig::default())?;
    let mut cfg = svc.config_snapshot()?;
    cfg.push.apns = relay.config();
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(|_| Err(anyhow!("no host"))),
    );
    svc.apns_register(token(TokenKind::Alert, "aa", "phone"), "test")?;
    let mut pinned = token(TokenKind::Update, "dd", "phone");
    pinned.pinned = true;
    svc.apns_register(pinned, "test")?;
    svc.create_ask("demo", None, "owner", "Ship it?", &[], "test")?;
    svc.drain_apns();
    assert_eq!(
        relay.take().iter().filter(|r| r.text("/payload/kind") == "ask").count(),
        1
    );
    Ok(())
}

#[test]
fn the_config_table_is_optional_and_checked() -> Result<()> {
    let parse = |apns: &str| -> Result<Config> {
        let cfg: Config = toml::from_str(apns)?;
        cfg.validate()?;
        Ok(cfg)
    };
    assert!(!parse("")?.push.apns.enabled);
    assert!(!toml::to_string(&parse("")?)?.contains("apns"));
    let full = "[push.apns]\nenabled = true\nrelay_url = \"http://127.0.0.1:7790/push\"\nbundle_id = \"com.example.app\"\napp_identity_key_file = \"/tmp/key.pem\"\n";
    assert!(parse(full)?.push.apns.enabled);
    assert!(parse(&full.replace("127.0.0.1", "10.0.0.5")).is_err());
    assert!(parse(&full.replace("com.example.app", "com.example.app\\r\\nX: y")).is_err());
    assert!(parse("[push.apns]\nenabled = true\n").is_err());
    Ok(())
}
