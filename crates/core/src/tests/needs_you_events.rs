use super::webhook::{Received, Receiver};
use super::{sample_entry, service_on, DummyWorktree};
use crate::config::{Config, ProviderKind, RepoConfig, WebhookConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::model::{IssueStage, LaneInfo, QueueEntry};
use crate::needs_you::NeedItem;
use crate::scratch::ScratchDir;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use crate::webhook::hmac_sha256_hex;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

const LANE: &str = "drv-demo-1-impl";
const HOUR: i64 = 3600;
const REMOTE: &str = "https://git.example.com/acme/demo.git";
const MIRROR: &str = "mirror:demo:main:git.example.com/acme/demo";

struct Bench {
    dir: ScratchDir,
    lanes: Arc<FakeLaneRunner>,
    receiver: Receiver,
    cfg: Config,
}

impl Bench {
    fn new(name: &str) -> Result<Self> {
        let receiver = Receiver::start()?;
        let hook = WebhookConfig {
            url: receiver.url.clone(),
            events: vec!["needs_you.opened".into(), "needs_you.cleared".into()],
            ..WebhookConfig::default()
        };
        let repo = RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "demo".into(),
            mirror: serde_json::from_value(json!([{ "remote_url": REMOTE, "branch": "main" }]))?,
            ..RepoConfig::default()
        };
        Ok(Self {
            dir: ScratchDir::new(name)?,
            lanes: Arc::new(FakeLaneRunner::new()),
            receiver,
            cfg: Config {
                webhook: vec![hook],
                repo: BTreeMap::from([("demo".to_string(), repo)]),
                ..Config::default()
            },
        })
    }

    fn start(&self) -> Result<DroverService> {
        let store = Store::open(&self.dir.join("drover.db"))?;
        let worktrees = Arc::new(DummyWorktree { checks_ok: true });
        Ok(service_on(
            self.cfg.clone(),
            store,
            self.lanes.clone(),
            worktrees,
            &FakeHost::new(),
        ))
    }

    fn bodies(&self, svc: &DroverService) -> Result<Vec<Value>> {
        self.receiver.all(svc).iter().map(Received::json).collect()
    }

    fn sent(&self, svc: &DroverService) -> Result<Vec<String>> {
        let text = |body: &Value, key: &str| body.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let bodies = self.bodies(svc)?;
        let mut sent: Vec<String> = bodies
            .iter()
            .map(|b| format!("{} {}", text(b, "event"), text(b, "id")))
            .collect();
        sent.sort();
        Ok(sent)
    }

    fn quiet_lane(&self, svc: &DroverService, since: i64) -> Result<()> {
        svc.queue_upsert(&QueueEntry {
            lane: Some(LANE.into()),
            ..sample_entry(1, IssueStage::Impl)
        })?;
        let lane = LaneInfo {
            name: LANE.into(),
            repo: Some("demo".into()),
            issue: Some(1),
            state: "running".into(),
            since: Some(since),
            ..LaneInfo::default()
        };
        self.lanes.with_state(|s| {
            s.tails.insert(LANE.into(), "started".into());
            s.lanes.insert(LANE.into(), lane.clone())
        })?;
        svc.note_progress_at(&svc.config_snapshot()?, Some(&[lane]), since)
    }
}

fn mirror_event(svc: &DroverService, kind: &str) -> Result<()> {
    let data = json!({ "remote_url": REMOTE, "branch": "main", "sha": "a", "error": "no route" });
    svc.append_event("demo", None, kind, "daemon", &data).map(drop)
}

const NOTHING: [String; 0] = [];

#[test]
fn each_item_sends_one_event_when_it_opens_and_one_when_it_clears_across_restarts() -> Result<()> {
    let bench = Bench::new("needs-events")?;
    let now = Store::now_ts();
    let svc = bench.start()?;
    let ask = svc.create_ask("demo", Some(7), "owner", "Globex pays?", &["Yes".into()], "test")?;
    let ask_id = format!("ask:{}", ask.id);
    assert_eq!(bench.sent(&svc)?, [format!("needs_you.opened {ask_id}")]);
    bench.quiet_lane(&svc, now - 9 * HOUR)?;
    for _ in 0..3 {
        mirror_event(&svc, "mirror-failed")?;
    }
    svc.announce_needs_you();
    let stuck = format!("stuck-lane:{LANE}");
    assert_eq!(
        bench.sent(&svc)?,
        [
            format!("needs_you.opened {MIRROR}"),
            format!("needs_you.opened {stuck}")
        ]
    );
    svc.announce_needs_you();
    assert_eq!(bench.sent(&svc)?, NOTHING);
    drop(svc);

    let svc = bench.start()?;
    svc.announce_needs_you();
    assert_eq!(bench.sent(&svc)?, NOTHING, "a restart sent old items again");
    mirror_event(&svc, "mirror-pushed")?;
    drop(svc);

    let svc = bench.start()?;
    bench.lanes.with_state(|s| s.lanes.clear())?;
    svc.answer_ask(&ask.id, "Yes", "owner")?;
    svc.announce_needs_you();
    assert_eq!(
        bench.sent(&svc)?,
        [
            format!("needs_you.cleared {ask_id}"),
            format!("needs_you.cleared {MIRROR}"),
            format!("needs_you.cleared {stuck}")
        ]
    );
    drop(svc);

    let svc = bench.start()?;
    svc.announce_needs_you();
    assert_eq!(bench.sent(&svc)?, NOTHING);
    Ok(())
}

#[test]
fn overlapping_mirror_entries_send_one_event_and_hold_back_no_other() -> Result<()> {
    let mut bench = Bench::new("needs-events-overlap")?;
    let entries = json!([
        { "remote_url": REMOTE, "branch": "*" },
        { "remote_url": REMOTE, "branch": "main" }
    ]);
    if let Some(repo) = bench.cfg.repo.get_mut("demo") {
        repo.mirror = serde_json::from_value(entries)?;
    }
    let svc = bench.start()?;
    for _ in 0..3 {
        mirror_event(&svc, "mirror-failed")?;
    }
    let ask = svc.create_ask("demo", None, "owner", "Go?", &[], "test")?;
    assert_eq!(
        bench.sent(&svc)?,
        [
            format!("needs_you.opened ask:{}", ask.id),
            format!("needs_you.opened {MIRROR}")
        ]
    );
    mirror_event(&svc, "mirror-pushed")?;
    svc.announce_needs_you();
    assert_eq!(bench.sent(&svc)?, [format!("needs_you.cleared {MIRROR}")]);
    Ok(())
}

#[test]
fn a_drive_and_a_mirror_pass_send_what_they_find() -> Result<()> {
    let mut bench = Bench::new("needs-events-passes")?;
    if let Some(repo) = bench.cfg.repo.get_mut("demo") {
        repo.mirror.clear();
    }
    let svc = bench.start()?;
    let open = |question: &str| svc.with_store(|s| s.create_ask("demo", None, "owner", question, &[], "test"));
    let first = open("One?")?;
    svc.drive_now(None, "test")?;
    assert_eq!(bench.sent(&svc)?, [format!("needs_you.opened ask:{}", first.id)]);
    let second = open("Two?")?;
    svc.sync_mirrors(None, "test")?;
    assert_eq!(bench.sent(&svc)?, [format!("needs_you.opened ask:{}", second.id)]);
    Ok(())
}

#[test]
fn an_item_is_not_cleared_while_its_source_cannot_be_read() -> Result<()> {
    let bench = Bench::new("needs-events-unreadable")?;
    let svc = bench.start()?;
    bench.quiet_lane(&svc, Store::now_ts() - 9 * HOUR)?;
    svc.announce_needs_you();
    assert_eq!(bench.sent(&svc)?, [format!("needs_you.opened stuck-lane:{LANE}")]);
    for (list, read) in [(true, false), (false, true)] {
        bench.lanes.with_state(|s| {
            s.fail_list = list;
            s.fail_read = read;
        })?;
        svc.announce_needs_you();
        assert_eq!(bench.sent(&svc)?, NOTHING, "list {list} read {read}");
    }
    bench.lanes.with_state(|s| {
        s.fail_read = false;
        s.lanes.clear();
    })?;
    svc.announce_needs_you();
    assert_eq!(bench.sent(&svc)?, [format!("needs_you.cleared stuck-lane:{LANE}")]);
    Ok(())
}

#[test]
fn a_pass_with_an_outdated_answer_changes_nothing() -> Result<()> {
    let bench = Bench::new("needs-events-race")?;
    let svc = bench.start()?;
    svc.create_ask("demo", None, "owner", "Go?", &[], "test")?;
    let items: Vec<NeedItem> = svc.needs_you()?.items;
    svc.with_store(|s| {
        assert!(!s.needs_you_tell(&[], &items, &[])?, "told twice");
        assert!(!s.needs_you_tell(&[], &[], &items)?, "cleared from an old answer");
        assert_eq!(s.needs_you_told()?, items);
        Ok(())
    })
}

#[test]
fn the_event_is_signed_and_holds_the_title_only_with_full_data() -> Result<()> {
    for full_data in [false, true] {
        let mut bench = Bench::new(&format!("needs-events-body-{full_data}"))?;
        for hook in &mut bench.cfg.webhook {
            hook.full_data = full_data;
            hook.secret = "s3cret".into();
        }
        let svc = bench.start()?;
        let ask = svc.create_ask("demo", Some(7), "owner", "Globex pays?", &["Yes".into()], "test")?;
        let item = svc.needs_you()?.items.pop().context("no item")?;
        let mut got = bench.receiver.all(&svc);
        svc.answer_ask(&ask.id, "Yes", "owner")?;
        got.extend(bench.receiver.all(&svc));
        assert_eq!(got.len(), 2);
        for (sent, event) in got.iter().zip(["needs_you.opened", "needs_you.cleared"]) {
            let mut want = json!({ "event": event, "repo": "demo", "issue": 7, "id": item.id, "kind": "ask" });
            if let (true, Some(map)) = (full_data, want.as_object_mut()) {
                map.insert("data".into(), json!(item));
            }
            assert_eq!(sent.json()?, want);
            assert_eq!(sent.body.contains("Globex"), full_data);
            assert_eq!(sent.header("x-drover-event"), Some(event));
            let signature = format!("sha256={}", hmac_sha256_hex(b"s3cret", sent.body.as_bytes()));
            assert_eq!(sent.header("x-drover-signature-256"), Some(signature.as_str()));
        }
    }
    Ok(())
}

#[test]
fn nothing_is_recorded_until_a_webhook_wants_the_events() -> Result<()> {
    let mut bench = Bench::new("needs-events-filter")?;
    let wanted = bench.cfg.webhook.clone();
    for hook in &mut bench.cfg.webhook {
        hook.events = vec!["pr.merged".into()];
    }
    let svc = bench.start()?;
    let ask = svc.create_ask("demo", None, "owner", "Go?", &[], "test")?;
    assert_eq!(bench.sent(&svc)?, NOTHING);
    assert_eq!(svc.with_store(Store::needs_you_told)?.len(), 0);
    drop(svc);
    bench.cfg.webhook = wanted;
    let svc = bench.start()?;
    svc.announce_needs_you();
    assert_eq!(bench.sent(&svc)?, [format!("needs_you.opened ask:{}", ask.id)]);
    Ok(())
}
