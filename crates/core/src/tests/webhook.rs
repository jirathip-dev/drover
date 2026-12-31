use super::{acted, finish, service_on, DummyWorktree};
use crate::config::{Config, ProviderKind, RepoConfig, WebhookConfig};
use crate::db::Store;
use crate::drive::DriveReport;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use crate::webhook::{curl, curl_input, hmac_sha256_hex};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const SECRET: &str = "s3cret-signing-key";
const TOKEN: &str = "t0ken-in-address";

pub(super) struct Received {
    head: String,
    pub(super) body: String,
}

impl Received {
    pub(super) fn json(&self) -> Result<Value> {
        Ok(serde_json::from_str(&self.body)?)
    }

    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (key, value) = line.split_once(": ")?;
            key.eq_ignore_ascii_case(name).then_some(value)
        })
    }
}

pub(super) struct Receiver {
    pub(super) url: String,
    got: mpsc::Receiver<Received>,
}

impl Receiver {
    pub(super) fn start() -> Result<Self> {
        Self::answering(&[])
    }

    fn answering(first: &'static [u16]) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/{TOKEN}", listener.local_addr()?);
        let (tx, got) = mpsc::channel();
        std::thread::spawn(move || {
            let mut codes = first.iter().copied().chain(std::iter::repeat(204));
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Ok(received) = receive(&stream) else { continue };
                if tx.send(received).is_err() {
                    return;
                }
                let code = codes.next().unwrap_or(204);
                drop(write!(stream, "HTTP/1.1 {code} Said\r\nConnection: close\r\n\r\n"));
            }
        });
        Ok(Self { url, got })
    }

    pub(super) fn all(&self, svc: &DroverService) -> Vec<Received> {
        svc.drain_webhooks();
        self.got.try_iter().collect()
    }

    fn only(&self, svc: &DroverService) -> Result<Received> {
        let mut all = self.all(svc);
        let one = all.pop().ok_or_else(|| anyhow!("nothing was sent"))?;
        ensure!(all.is_empty(), "sent more than once: {}", one.body);
        Ok(one)
    }
}

fn receive(stream: &TcpStream) -> Result<Received> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let (mut head, mut line) = (String::new(), String::new());
    while reader.read_line(&mut line)? > 0 && line != "\r\n" {
        head.push_str(&line);
        line.clear();
    }
    let mut received = Received {
        head,
        body: String::new(),
    };
    let len = received.header("content-length").context("no length")?.parse()?;
    reader.take(len).read_to_string(&mut received.body)?;
    Ok(received)
}

struct Files(crate::scratch::ScratchDir);

impl Files {
    fn new(name: &str) -> Result<Self> {
        let dir = crate::scratch::ScratchDir::new(&format!("webhook-{name}"))?;
        Ok(Self(dir))
    }

    fn write(&self, name: &str, text: &str) -> Result<PathBuf> {
        let path = self.0.join(name);
        std::fs::write(&path, text)?;
        Ok(path)
    }
}

fn ask_events() -> Vec<String> {
    vec!["ask.opened".into(), "ask.answered".into()]
}

type Demo = (DroverService, FakeHost, Arc<FakeLaneRunner>);

fn demo(hook: WebhookConfig, repo: RepoConfig) -> Result<Demo> {
    let (host, lanes) = (FakeHost::new(), Arc::new(FakeLaneRunner::new()));
    let cfg = Config {
        webhook: vec![hook],
        repo: BTreeMap::from([("demo".to_string(), repo)]),
        ..Config::default()
    };
    let worktrees = Arc::new(DummyWorktree { checks_ok: true });
    let svc = service_on(cfg, Store::open_memory()?, lanes.clone(), worktrees, &host);
    Ok((svc, host, lanes))
}

fn one_round() -> RepoConfig {
    RepoConfig {
        provider: ProviderKind::Forgejo,
        slug: "example/demo".into(),
        check_cmd: Some("cargo test".into()),
        roles: vec!["impl".into(), "rev".into(), "design".into()],
        max_rounds: 1,
        ..RepoConfig::default()
    }
}

fn drive_to_ask((svc, host, lanes): &Demo) -> Result<(u64, Vec<DriveReport>)> {
    let issue = host.create_issue("Add gadget", "AC: gadget works", &["design".into()])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));
    finish(lanes, "drv-demo-1-design", "")?;
    Ok((issue.number, svc.drive_now(Some("demo"), "test")?))
}

fn recorded(svc: &DroverService, kind: &str) -> Result<Vec<String>> {
    let events = svc.with_store(|s| s.list_events(None, None, &[kind.into()], 10))?;
    Ok(events.iter().map(|e| e.data.to_string()).collect())
}

#[test]
fn a_failed_delivery_is_recorded_and_tried_again_a_few_times() -> Result<()> {
    for (codes, failed, delivered) in [(&[500, 302][..], 2, 1), (&[503; 9], 4, 0)] {
        let receiver = Receiver::answering(codes)?;
        let hook = WebhookConfig {
            url: receiver.url.clone(),
            events: ask_events(),
            ..WebhookConfig::default()
        };
        let (svc, ..) = demo(hook, one_round())?;
        svc.create_ask("demo", Some(7), "owner", "Globex pays?", &[], "test")?;
        let sent = receiver.all(&svc);
        assert_eq!(sent.len(), failed + delivered);
        assert!(sent.windows(2).all(|two| matches!(two, [a, b] if a.body == b.body)));
        let told = recorded(&svc, "webhook-failed")?;
        assert_eq!(
            (told.len(), recorded(&svc, "webhook-delivered")?.len()),
            (failed, delivered)
        );
        assert!(
            told.last().is_some_and(|e| e.contains(&format!("HTTP {}", codes[0]))),
            "{told:?}"
        );
        assert!(
            !told.concat().contains(TOKEN) && !told.concat().contains("Globex"),
            "{told:?}"
        );
    }
    Ok(())
}

#[test]
fn ask_events_leave_out_every_text_unless_full_data_is_set() -> Result<()> {
    for full_data in [false, true] {
        let receiver = Receiver::start()?;
        let hook = WebhookConfig {
            url: receiver.url.clone(),
            events: ask_events(),
            full_data,
            ..WebhookConfig::default()
        };
        let (svc, ..) = demo(hook, one_round())?;
        let options = ["Ship to Globex".to_string()];
        let ask = svc.create_ask("demo", Some(7), "owner", "Globex pays?", &options, "test")?;
        let opened = receiver.only(&svc)?;
        svc.answer_ask(&ask.id, "Ship to Globex", "owner")?;
        let answered = receiver.only(&svc)?;
        let fleet = svc.create_ask("demo", None, "owner", "Globex again?", &[], "test")?;
        let no_issue = receiver.only(&svc)?;

        for (sent, event, id, issue) in [
            (opened, "ask.opened", &ask.id, Some(7)),
            (answered, "ask.answered", &ask.id, Some(7)),
            (no_issue, "ask.opened", &fleet.id, None),
        ] {
            assert_eq!(sent.header("x-drover-event"), Some(event));
            assert_eq!(sent.header("x-drover-signature-256"), None);
            let mut body = sent.json()?;
            let fields = body.as_object_mut().context("not an object")?;
            let data = fields.remove("data");
            assert_eq!(data.is_some(), full_data);
            assert_eq!(sent.body.contains("Globex"), full_data, "{}", sent.body);
            let mut small = json!({"event": event, "repo": "demo", "ask_id": id, "ask_kind": "owner"});
            if let (Some(n), Some(map)) = (issue, small.as_object_mut()) {
                map.insert("issue".into(), json!(n));
            }
            assert_eq!(body, small);
        }
    }
    Ok(())
}

#[test]
fn an_ask_raised_in_a_drive_sends_one_event_with_its_id_and_kind() -> Result<()> {
    let receiver = Receiver::start()?;
    let hook = WebhookConfig {
        url: receiver.url.clone(),
        events: ask_events(),
        ..WebhookConfig::default()
    };
    let demo = demo(hook, one_round())?;
    let (issue, reports) = drive_to_ask(&demo)?;
    assert!(acted(&reports, "escalated ask"), "{reports:?}");
    demo.0.drive_now(Some("demo"), "test")?;
    let ask = demo.0.list_asks(Some("demo"), true)?.pop().context("no ask")?;
    assert_eq!(
        receiver.only(&demo.0)?.json()?,
        json!({"event": "ask.opened", "repo": "demo", "issue": issue, "ask_id": ask.id, "ask_kind": ask.kind})
    );
    Ok(())
}

#[test]
fn a_merge_event_names_the_issue_without_its_summary() -> Result<()> {
    let merged = crate::drive::Merged {
        issue: 7,
        summary: "demo#7: merged PR #9".into(),
    };
    let event = crate::webhook::Event::merged("demo", &merged);
    let mut small = json!({"event": "pr.merged", "repo": "demo", "issue": 7});
    assert_eq!(serde_json::from_str::<Value>(&event.body(None))?, small);
    if let Some(map) = small.as_object_mut() {
        map.insert("data".into(), json!({"summary": merged.summary}));
    }
    assert_eq!(
        serde_json::from_str::<Value>(&event.body(Some(&Config::default().outside_mask())))?,
        small
    );
    Ok(())
}

#[test]
fn a_hook_with_only_files_signs_the_exact_body() -> Result<()> {
    let (receiver, files) = (Receiver::start()?, Files::new("signed")?);
    let hook = WebhookConfig {
        url_file: Some(files.write("url", &format!("  {}\n", receiver.url))?),
        secret_file: Some(files.write("secret", &format!("{SECRET}\n"))?),
        full_data: true,
        events: ask_events(),
        ..WebhookConfig::default()
    };
    let (svc, ..) = demo(hook, one_round())?;
    let question = "Say \"yes\" to C:\\new\\table?\n\tพร้อม {a,b} [1-2] @file";
    svc.create_ask("demo", Some(1), "owner", question, &[], "test")?;
    let sent = receiver.only(&svc)?;
    assert!(sent.head.starts_with(&format!("POST /{TOKEN} ")), "{}", sent.head);
    assert_eq!(sent.json()?.pointer("/data/question"), Some(&json!(question)));
    let expected = format!("sha256={}", hmac_sha256_hex(SECRET.as_bytes(), sent.body.as_bytes()));
    assert_eq!(sent.header("x-drover-signature-256"), Some(expected.as_str()));
    Ok(())
}

#[test]
fn an_unusable_file_sends_nothing_and_the_drive_goes_on() -> Result<()> {
    let files = Files::new("unusable")?;
    let (empty, missing) = (files.write("empty", " \n")?, files.0.join("missing"));
    for (bad, why) in [(empty, "is empty"), (missing, "reading")] {
        for key in ["secret_file", "url_file"] {
            let receiver = Receiver::start()?;
            let mut hook = WebhookConfig {
                url: receiver.url.clone(),
                events: ask_events(),
                ..WebhookConfig::default()
            };
            if key == "secret_file" {
                hook.secret_file = Some(bad.clone());
            } else {
                hook.url = String::new();
                hook.url_file = Some(bad.clone());
            }
            let demo = demo(hook, one_round())?;
            let (_, reports) = drive_to_ask(&demo)?;
            assert!(acted(&reports, "escalated ask"), "{reports:?}");
            assert!(receiver.all(&demo.0).is_empty(), "{key} {why}: sent anyway");
            let told = recorded(&demo.0, "webhook-skipped")?;
            assert!(
                matches!(told.as_slice(), [one] if one.contains(key) && one.contains(why)),
                "{told:?}"
            );
            assert!(!told.concat().contains(TOKEN), "{told:?}");
        }
    }
    Ok(())
}

fn load(files: &Files, text: &str) -> Result<Config> {
    Config::load(&files.write("drover.toml", text)?)
}

fn refusal(files: &Files, text: &str) -> Result<String> {
    match load(files, text) {
        Ok(cfg) => Err(anyhow!("accepted {cfg:?}")),
        Err(err) => Ok(format!("{err:#} {err:?}")),
    }
}

#[test]
fn a_value_next_to_its_file_is_a_config_error() -> Result<()> {
    let files = Files::new("both")?;
    let url = format!("url = \"https://hooks.example/{TOKEN}\"");
    let secret = format!("secret = \"{SECRET}\"");
    for (lines, why) in [
        (format!("{url}\nurl_file = \"~/u\""), "set url or url_file, not both"),
        (
            format!("{url}\n{secret}\nsecret_file = \"~/s\""),
            "set secret or secret_file, not both",
        ),
        (secret.clone(), "needs url or url_file"),
    ] {
        let said = refusal(&files, &format!("[[webhook]]\n{lines}\n"))?;
        assert!(said.contains("webhook 1") && said.contains(why), "{said}");
        assert!(!said.contains(TOKEN) && !said.contains(SECRET), "{said}");
    }
    let cfg = load(
        &files,
        "[[webhook]]\nurl_file = \"~/u\"\nsecret = \"\"\nsecret_file = \"~/s\"\n",
    )?;
    cfg.save(&files.0.join("saved.toml"))?;
    let saved = Config::load(&files.0.join("saved.toml"))?;
    let hook = saved.webhook.first().context("no hook")?;
    assert_eq!(hook.url_file.as_deref(), Some(Path::new("~/u")));
    assert_eq!(hook.secret_file.as_deref(), Some(Path::new("~/s")));
    assert!(!hook.full_data);
    Ok(())
}

#[test]
fn neither_value_shows_in_errors_status_events_or_arguments() -> Result<()> {
    let files = Files::new("hidden")?;
    let hidden = |text: &str| !text.contains(TOKEN) && !text.contains(SECRET);

    for line in [
        format!("url = \"https://hooks.example/{TOKEN}"),
        format!("url = \"https://hooks.example/{TOKEN}\" {SECRET}"),
        format!("url = [\"{TOKEN}\"]"),
        format!("full_data = \"{SECRET}\""),
        format!("events = \"{TOKEN}\""),
    ] {
        let text = format!("[[webhook]]\n{line}\n");
        let said = refusal(&files, &text)?;
        assert!(hidden(&said) && said.contains("line 2"), "{said}");
        let path = files.write("drover.toml", &text)?;
        let said = crate::check_runner::adopt(&Config::default(), &path);
        assert!(hidden(&format!("{said:?}")), "{said:?}");
    }
    assert!(hidden(&refusal(&files, &format!("webhook = \"{TOKEN}\"\n"))?));

    let hook = WebhookConfig {
        url: format!("http://127.0.0.1:1/{TOKEN}"),
        secret: SECRET.into(),
        ..WebhookConfig::default()
    };
    assert!(hidden(&format!("{hook:?}")));
    let cmd = curl("ask.opened");
    assert!(hidden(&format!("{cmd:?}")), "{cmd:?}");
    let input = curl_input(&hook.url, Some(SECRET), "{}");
    assert!(input.contains(TOKEN) && !input.contains(SECRET), "{input}");

    let (svc, ..) = demo(hook, one_round())?;
    svc.create_ask("demo", Some(1), "owner", "Ship it?", &[], "test")?;
    svc.drain_webhooks();
    assert!(hidden(&serde_json::to_string(&svc.status()?)?));
    assert!(hidden(&serde_json::to_string(&svc.recent_events(None, 50)?)?));
    Ok(())
}
