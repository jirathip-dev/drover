use crate::config::{Config, ProviderKind, RepoConfig, WebhookConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::AskRecord;
use crate::ratchet::{file, store};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use crate::signal::{SignalRequest, SignalSeverity};
use crate::tests::webhook::{Received, Receiver};
use crate::tests::{service_on, DummyWorktree};
use crate::triage::bundling::BundleAsk;
use anyhow::{Context, Result};
use std::sync::Arc;

const NAME: &str = "Globex";

fn repo(provider: ProviderKind, names: &[&str]) -> RepoConfig {
    RepoConfig {
        provider,
        slug: "example/demo".into(),
        private_names: names.iter().map(ToString::to_string).collect(),
        ..RepoConfig::default()
    }
}

fn config(provider: ProviderKind) -> Config {
    Config {
        repo: [("demo".to_string(), repo(provider, &[NAME]))].into(),
        ..Config::default()
    }
}

fn service(cfg: Config) -> Result<(DroverService, FakeHost)> {
    let (host, trees) = (FakeHost::new(), DummyWorktree { checks_ok: true });
    let lanes = Arc::new(FakeLaneRunner::new());
    let svc = service_on(cfg, Store::open_memory()?, lanes, Arc::new(trees), &host);
    Ok((svc, host))
}

fn tracker(host: &FakeHost) -> Result<String> {
    host.with_state(|s| format!("{:?} {:?} {:?} {:?}", s.issues, s.prs, s.comments, s.pr_edits))
}

fn refused<T>(result: Result<T>, place: &str) -> Result<()> {
    let why = result.err().with_context(|| format!("{place}: it was not refused"))?;
    let why = format!("{why:#}");
    assert!(why.contains(place), "{place}: {why}");
    assert!(!why.contains(NAME), "{why}");
    Ok(())
}

#[test]
fn bug_555_a_typed_text_with_a_private_name_is_refused_on_a_public_tracker() -> Result<()> {
    let (svc, host) = service(config(ProviderKind::Github))?;
    let queued = |title: &str| -> Result<u64> {
        let n = svc.create_issue("demo", title, "Do it.", &[], true, "test")?.number;
        Ok(n)
    };
    let (one, two) = (queued("One")?, queued("Two")?);
    let bundle = |title, spec| {
        let issues = [one, two];
        let ask = BundleAsk {
            repo: "demo",
            issues: &issues,
            title,
            spec,
            keep_open: false,
            lane: None,
        };
        svc.triage_bundle(&ask, "test").map(drop)
    };
    bundle("Both", "Together.")?;
    let entries = svc.queue_list(Some("demo"), false)?;
    let both = entries
        .iter()
        .find(|e| e.title.as_deref() == Some("Both"))
        .context("no bundle")?
        .issue;
    let pr = host.create_pr("Work", "Fine", "drover/issue-9", "staging")?.number;
    let job = queued("shrink: demo week of 2026-12-28")?;
    svc.with_store(|s| store::record_job_issue(s, "demo", "shrink", job, None, "test"))?;
    let before = tracker(&host)?;
    let queue = format!("{:?}", svc.queue_list(Some("demo"), false)?);

    let create = |title: &str, body: &str, labels: &[String]| {
        svc.create_issue("demo", title, body, labels, true, "test").map(drop)
    };
    refused(create("For globex", "", &[]), "line 1 of the title")?;
    refused(create("Fine", "First.\nFor Globex.", &[]), "line 2 of the text")?;
    refused(create("Fine", "", &[NAME.into()]), "line 1 of the label")?;
    let edit = |title, body| svc.edit_pr("demo", pr, title, body, "test").map(drop);
    refused(edit(Some("For Globex"), None), "private-name in PR title:1")?;
    refused(edit(None, Some("For Globex")), "private-name in PR body:1")?;
    let note = "Ask Globex first";
    refused(svc.amend("demo", both, note, false, "owner"), "line 1 of the amendment")?;
    let unbundled = svc.triage_unbundle("demo", both, &[], Some(note), None, "test");
    refused(unbundled, "line 1 of the `--why` text")?;
    refused(bundle(note, "Together."), "line 1 of the title")?;
    refused(bundle("Both", note), "line 1 of the spec")?;
    refused(svc.triage_fold("demo", one, note, "test"), "line 1 of the spec")?;
    refused(
        file::file_removal(&svc, "demo", job, "Drop it", note, "test"),
        "line 1 of the text",
    )?;

    assert_eq!(tracker(&host)?, before, "nothing reached the tracker");
    assert_eq!(format!("{:?}", svc.queue_list(Some("demo"), false)?), queue);
    Ok(())
}

#[test]
fn bug_555_a_private_tracker_takes_a_typed_text_as_it_is() -> Result<()> {
    let (svc, host) = service(config(ProviderKind::Anvil))?;
    let filed = svc.create_issue("demo", "For Globex", "Globex asks", &[], true, "test")?;
    svc.amend("demo", filed.number, "Ask Globex first", false, "owner")?;
    let there = host.get_issue(filed.number)?;
    assert_eq!(there.title, "For Globex");
    assert!(there.body.contains("Ask Globex first"), "{}", there.body);
    Ok(())
}

#[test]
fn bug_555_a_public_tracker_gets_what_drover_writes_itself_with_the_name_masked() -> Result<()> {
    let (svc, host) = service(config(ProviderKind::Github))?;
    svc.file_issue("demo", "nightly failed", "tail: globex.rs", &[], false, "test")?;
    assert_eq!(host.get_issue(1)?.body, "tail: ***.rs");
    let old = host.create_issue("Old", "Globex wrote this before.", &[])?.number;
    svc.queue_add("demo", old, "test")?;
    svc.amend("demo", old, "Use the v2 API", false, "owner")?;
    let body = host.get_issue(old)?.body;
    assert!(
        body.starts_with("*** wrote this") && body.contains("Use the v2 API"),
        "{body}"
    );
    Ok(())
}

#[test]
fn bug_555_no_field_of_a_signal_takes_a_private_name_to_a_public_tracker() -> Result<()> {
    let (svc, host) = service(config(ProviderKind::Github))?;
    let signal = SignalRequest {
        repo: "demo".into(),
        source: "globex-beacon".into(),
        key: "import/Globex".into(),
        text: "Globex import failed\nsee GLOBEX.csv".into(),
        issue: true,
        queue: false,
        severity: SignalSeverity::Error,
    };
    let first = svc.signal(&signal, "test")?;
    assert!(svc.signal(&signal, "test")?.deduped);
    let there = tracker(&host)?;
    assert!(first.issue.is_some() && there.contains("***"), "{there}");
    assert!(!there.to_lowercase().contains("globex"), "{there}");
    Ok(())
}

fn asked(svc: &DroverService) -> Result<AskRecord> {
    let options = ["Ship to Globex".to_string(), "Wait".to_string()];
    svc.create_ask(
        "demo",
        Some(7),
        "owner",
        "Does Globex or Initech pay?",
        &options,
        "test",
    )
}

#[test]
fn bug_555_a_webhook_gets_an_ask_without_the_private_names_of_any_repo() -> Result<()> {
    let receiver = Receiver::start()?;
    let mut cfg = config(ProviderKind::Anvil);
    cfg.repo.insert("other".into(), repo(ProviderKind::Anvil, &["Initech"]));
    cfg.webhook = vec![WebhookConfig {
        url: receiver.url.clone(),
        events: ["ask.opened", "ask.answered", "needs_you.opened"]
            .map(String::from)
            .to_vec(),
        full_data: true,
        ..WebhookConfig::default()
    }];
    let (svc, _) = service(cfg)?;
    let ask = asked(&svc)?;
    svc.answer_ask(&ask.id, "Ship to Globex", "owner")?;
    let sent = receiver.all(&svc);
    assert!(sent.len() >= 3, "{} events", sent.len());
    for event in &sent {
        let body = event.body.to_lowercase();
        assert!(!body.contains("globex") && !body.contains("initech"), "{body}");
        assert!(body.contains("drover left out private names"), "{body}");
    }
    let opened = sent.iter().map(Received::json).collect::<Result<Vec<_>>>()?;
    let opened = opened.iter().find(|e| e["event"] == "ask.opened").context("no ask")?;
    assert_eq!(opened["data"]["question"], "Does *** or *** pay?");
    assert_eq!(
        (&opened["data"]["id"], &opened["repo"]),
        (&ask.id.clone().into(), &"demo".into())
    );
    assert_eq!(
        ask.question, "Does Globex or Initech pay?",
        "Drover keeps the whole text"
    );
    Ok(())
}

#[test]
fn bug_555_a_push_to_a_phone_leaves_out_private_names_and_says_so() -> Result<()> {
    let repo = repo(ProviderKind::Anvil, &[NAME, "Initech"]);
    let lanes = Arc::new(FakeLaneRunner::new());
    let subject = Some("mailto:ops@example.com");
    let (svc, fake, _) = crate::tests::push_fixture(Store::open_memory()?, lanes, subject, repo)?;
    asked(&svc)?;
    let ua = crate::push::key_from_b64(crate::push::tests::UA_PRIVATE)?;
    let auth = crate::push::b64url_decode(crate::push::tests::AUTH)?;
    let calls = fake.calls.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
    let (_, _, sealed) = calls.first().context("nothing was pushed")?;
    let plain = crate::push::tests::decrypt(sealed, &ua, &auth)?;
    let got: crate::push::PushMessage = serde_json::from_slice(&plain)?;
    assert_eq!(got.title, "demo#7 needs you");
    let (shown, note) = got.body.split_once('\n').context("no note")?;
    assert_eq!(shown, "Does *** or *** pay?");
    assert!(note.contains("left out private names"), "{note}");
    Ok(())
}

#[test]
fn bug_555_an_ask_is_withheld_while_a_names_file_cannot_be_used() {
    let mut cfg = config(ProviderKind::Anvil);
    let other = RepoConfig {
        private_names_files: vec!["/nonexistent/names.txt".into()],
        ..repo(ProviderKind::Anvil, &[])
    };
    cfg.repo.insert("other".into(), other);
    let shown = cfg.outside_mask().apply("Does Globex pay?");
    assert_eq!(shown, "[text withheld: a file with private names cannot be used]");
}
