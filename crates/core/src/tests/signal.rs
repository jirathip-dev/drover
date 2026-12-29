use super::{demo_service, service_on, DummyWorktree};
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::shed::FakeLaneRunner;
use crate::signal::{
    signal_marker, SignalReport, SignalRequest, SignalSeverity, SIGNAL_ASK_KIND, SIGNAL_CLOSE_AS_NOISE_OPTION,
    SIGNAL_EVENT_KIND, SIGNAL_KEEP_UNQUEUED_OPTION, SIGNAL_QUEUE_NOW_OPTION,
};
use crate::DroverService;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::sync::Arc;

fn number(rep: &SignalReport) -> Result<u64> {
    rep.issue.context("the signal has no issue")
}

fn req(key: &str, text: &str) -> SignalRequest {
    SignalRequest {
        repo: "demo".into(),
        source: "beacon".into(),
        key: key.into(),
        text: text.into(),
        issue: false,
        queue: false,
        severity: SignalSeverity::Warn,
    }
}

#[test]
fn warning_signal_files_unqueued_issue_opens_owner_ask_and_emits_event() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let rep = svc.signal(&req("lat-1", "API p99 latency spike\nExceeded 2s for 5m"), "cli")?;

    assert_eq!(rep.reference, format!("issue #{}", number(&rep)?));
    assert!(!rep.deduped);
    assert!(!rep.queued);
    assert!(!rep.paused);
    let ask_id = rep.ask_id.clone().ok_or_else(|| anyhow::anyhow!("expected ask_id"))?;

    let filed = host.get_issue(number(&rep)?)?;
    assert_eq!(filed.title, "API p99 latency spike");
    assert_eq!(filed.labels, vec!["signal"]);
    assert!(filed.body.contains(&signal_marker("beacon", "lat-1")));
    assert_eq!(svc.queue_list(Some("demo"), false)?, Vec::new());

    let asks = svc.list_asks(Some("demo"), true)?;
    assert_eq!(asks.len(), 1);
    let ask = asks.first().ok_or_else(|| anyhow::anyhow!("missing ask"))?;
    assert_eq!(ask.id, ask_id);
    assert_eq!(ask.kind, SIGNAL_ASK_KIND);
    assert_eq!(ask.issue, rep.issue);
    assert_eq!(
        ask.options,
        vec![
            SIGNAL_QUEUE_NOW_OPTION,
            SIGNAL_KEEP_UNQUEUED_OPTION,
            SIGNAL_CLOSE_AS_NOISE_OPTION,
        ]
    );

    let events = svc.recent_events(Some("demo"), 20)?;
    assert!(events
        .iter()
        .any(|e| e.kind == SIGNAL_EVENT_KIND && e.issue == rep.issue));
    Ok(())
}

#[test]
fn issue_flag_without_queue_or_crash_still_routes_to_owner_ask() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let mut r = req("err-1", "Background job returned 502");
    r.issue = true;
    r.severity = SignalSeverity::Error;

    let rep = svc.signal(&r, "cli")?;
    assert_eq!(rep.reference, format!("issue #{}", number(&rep)?));
    assert!(!rep.queued);
    assert!(rep.ask_id.is_some());
    assert_eq!(host.get_issue(number(&rep)?)?.labels, vec!["signal"]);
    assert_eq!(svc.queue_list(Some("demo"), false)?, Vec::new());
    Ok(())
}

#[test]
fn queue_flag_and_crash_issue_auto_queue_at_front_without_owner_ask() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let existing = crate::tests::queued(&svc, &host, "Normal backlog item", "Do later")?;

    let mut q_req = req("urgent-1", "Queue backlog growing");
    q_req.issue = true;
    q_req.queue = true;
    let first = svc.signal(&q_req, "cli")?;
    assert_eq!(first.reference, format!("queued #{}", number(&first)?));
    assert!(first.queued);
    assert!(first.ask_id.is_none());
    assert_eq!(host.get_issue(number(&first)?)?.labels, vec!["signal"]);

    let mut crash_req = req("crash-1", "Worker panic in parser");
    crash_req.issue = true;
    crash_req.severity = SignalSeverity::Crash;
    let second = svc.signal(&crash_req, "cli")?;
    assert_eq!(second.reference, format!("queued #{}", number(&second)?));
    assert!(second.queued);
    assert!(second.ask_id.is_none());
    assert_eq!(host.get_issue(number(&second)?)?.labels, vec!["signal", "crash"]);

    let queued_order: Vec<u64> = svc.queue_list(Some("demo"), false)?.iter().map(|e| e.issue).collect();
    assert_eq!(queued_order, [number(&second)?, number(&first)?, existing.number]);
    assert_eq!(svc.list_asks(Some("demo"), true)?, Vec::new());
    Ok(())
}

#[test]
fn repeated_signal_while_open_posts_comment_instead_of_duplicate_and_reopens_after_close() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let first = svc.signal(&req("dup-1", "First occurrence"), "cli")?;
    assert!(!first.deduped);

    let second = svc.signal(&req("dup-1", "Second occurrence details"), "cli")?;
    assert!(second.deduped);
    assert!(!second.queued);
    assert!(second.ask_id.is_none());
    assert_eq!(second.issue, first.issue);
    assert_eq!(second.reference, format!("issue #{}", number(&first)?));
    assert_eq!(host.list_issues(false)?.len(), 1);
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 1);

    let comments = host.with_state(|s| s.comments.clone())?;
    assert_eq!(comments.len(), 1);
    assert_eq!(comments.first().map(|c| c.0), first.issue);
    assert!(comments
        .first()
        .is_some_and(|c| c.1.contains("Second occurrence details")));

    host.close_issue(number(&first)?)?;
    let third = svc.signal(&req("dup-1", "Recurred after fix"), "cli")?;
    assert!(!third.deduped);
    assert_ne!(third.issue, first.issue);
    assert_eq!(host.list_issues(false)?.len(), 2);
    Ok(())
}

#[test]
fn paused_repo_skips_auto_queue_and_falls_back_to_owner_ask() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig {
        paused: true,
        ..RepoConfig::default()
    })?;
    let mut crash_req = req("crash-paused", "OOM killer hit worker");
    crash_req.issue = true;
    crash_req.queue = true;
    crash_req.severity = SignalSeverity::Crash;

    let rep = svc.signal(&crash_req, "cli")?;
    assert_eq!(rep.reference, format!("issue #{}", number(&rep)?));
    assert!(!rep.queued);
    assert!(rep.paused);
    assert!(rep.ask_id.is_some());
    assert_eq!(host.get_issue(number(&rep)?)?.labels, vec!["signal", "crash"]);
    assert_eq!(svc.queue_list(Some("demo"), false)?, Vec::new());

    let asks = svc.list_asks(Some("demo"), true)?;
    assert_eq!(asks.len(), 1);
    assert!(asks.first().is_some_and(|a| a.question.contains("paused")));
    Ok(())
}

#[test]
fn answering_signal_ask_queues_keeps_or_closes_the_filed_issue() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let backlog = crate::tests::queued(&svc, &host, "Existing work", "")?;

    let r1 = svc.signal(&req("triage-q", "Needs immediate fix"), "cli")?;
    let a1 = r1.ask_id.clone().ok_or_else(|| anyhow::anyhow!("missing ask 1"))?;
    svc.answer_ask(&a1, "1", "owner")?;
    let order: Vec<u64> = svc.queue_list(Some("demo"), false)?.iter().map(|e| e.issue).collect();
    assert_eq!(order, [number(&r1)?, backlog.number]);

    let r2 = svc.signal(&req("triage-keep", "Low priority warning"), "cli")?;
    let a2 = r2.ask_id.clone().ok_or_else(|| anyhow::anyhow!("missing ask 2"))?;
    svc.answer_ask(&a2, "2", "owner")?;
    assert_eq!(host.get_issue(number(&r2)?)?.state, "open");
    assert!(!svc
        .queue_list(Some("demo"), false)?
        .iter()
        .any(|e| Some(e.issue) == r2.issue));

    let r3 = svc.signal(&req("triage-noise", "Transient blip"), "cli")?;
    let a3 = r3.ask_id.clone().ok_or_else(|| anyhow::anyhow!("missing ask 3"))?;
    svc.answer_ask(&a3, "3", "owner")?;
    assert_eq!(host.get_issue(number(&r3)?)?.state, "closed");
    Ok(())
}

#[test]
fn signal_rejects_unknown_repo() -> Result<()> {
    let (svc, _, _) = demo_service(RepoConfig::default())?;
    let mut bad = req("k", "msg");
    bad.repo = "nope".into();
    assert!(svc.signal(&bad, "cli").is_err());
    Ok(())
}

const TOKEN: &str = concat!("ghp_", "1234567890abcdef1234");

fn on_tracker(provider: ProviderKind) -> Result<(DroverService, FakeHost)> {
    let repo = RepoConfig {
        provider,
        slug: "example/demo".into(),
        private_names: vec!["Globex".into(), "Initech".into()],
        ..RepoConfig::default()
    };
    let cfg = Config {
        repo: BTreeMap::from([("demo".into(), repo)]),
        ..Config::default()
    };
    let (host, trees) = (FakeHost::new(), DummyWorktree { checks_ok: true });
    let lanes = Arc::new(FakeLaneRunner::new());
    let svc = service_on(cfg, Store::open_memory()?, lanes, Arc::new(trees), &host);
    Ok((svc, host))
}

#[test]
fn bug_198_a_signal_is_filed_without_private_names_and_still_found_again() -> Result<()> {
    let (svc, host) = on_tracker(ProviderKind::Github)?;
    let first = svc.signal(
        &req("globex-import", "Import for Globex failed\nin `globex.csv`"),
        "cli",
    )?;
    let filed = host.get_issue(number(&first)?)?;
    assert_eq!(filed.title, "Import for *** failed");
    assert!(filed.body.contains(&signal_marker("***", "1")), "{}", filed.body);

    let again = svc.signal(&req("globex-import", "Globex failed again"), "cli")?;
    assert!(again.deduped && again.issue == first.issue);
    let old = host.create_issue("Old", &signal_marker("beacon", "globex-old"), &[])?;
    assert_eq!(svc.signal(&req("globex-old", "Again"), "cli")?.issue, Some(old.number));

    let asks = svc.list_asks(Some("demo"), true)?;
    let posted = host.with_state(|s| format!("{:?} {:?}", s.comments, filed))?;
    let shown = format!("{posted} {asks:?} {:?}", svc.recent_events(Some("demo"), 50)?);
    assert!(
        !shown.to_lowercase().replace("globex-old", "").contains("globex"),
        "{shown}"
    );
    Ok(())
}

#[test]
fn bug_198_two_signals_that_look_the_same_when_masked_stay_two_issues() -> Result<()> {
    let (svc, host) = on_tracker(ProviderKind::Github)?;
    let old = host.create_issue("Old", &signal_marker("beacon", "***-import"), &[])?;
    let first = svc.signal(&req("globex-import", "Import failed"), "cli")?;
    assert_eq!(
        first.issue,
        Some(old.number),
        "a marker without a number is still found"
    );
    let second = svc.signal(&req("initech-import", "Import failed"), "cli")?;
    assert!(!second.deduped && second.issue != first.issue);
    for (key, known) in [("globex-import", &first), ("initech-import", &second)] {
        let again = svc.signal(&req(key, "Again"), "cli")?;
        assert!(again.deduped && again.issue == known.issue, "{key}");
    }
    Ok(())
}

#[test]
fn bug_198_a_signal_with_a_secret_is_held_off_a_public_tracker() -> Result<()> {
    let (svc, host) = on_tracker(ProviderKind::Github)?;
    let mut crash = req("crash-1", &format!("Worker panic\nsent {TOKEN} to the host"));
    (crash.issue, crash.severity) = (true, SignalSeverity::Crash);
    let held = svc.signal(&crash, "cli")?;
    let asks = svc.list_asks(Some("demo"), true)?;
    let ask = asks.first().context("the owner was not told")?;
    assert_eq!(held.reference, format!("held {}", ask.id));
    assert_eq!((held.issue, held.queued), (None, false));
    assert!(ask.question.contains("the signal `beacon` (`crash-1`)") && ask.question.contains("`drover held 1`"));
    assert!(svc
        .with_store_ro(Store::held_texts)??
        .iter()
        .any(|t| t.text == crash.text));
    assert_eq!(
        svc.signal(&crash, "cli")?.reference,
        held.reference,
        "one ask is enough"
    );

    let open = svc.signal(&req("crash-2", "Worker panic"), "cli")?;
    let again = svc.signal(&req("crash-2", &crash.text), "cli")?;
    assert!(again.deduped && again.ask_id.is_some() && again.issue == open.issue);
    let in_key = svc.signal(&req(TOKEN, "Worker panic"), "cli")?;
    assert_eq!(in_key.issue, None);

    let filed = host.list_issues(false)?;
    assert_eq!(filed.len(), 1);
    let asks = svc.list_asks(Some("demo"), true)?;
    let comments = host.with_state(|s| s.comments.clone())?;
    let events = svc.recent_events(Some("demo"), 50)?;
    let shown = format!("{filed:?} {comments:?} {asks:?} {events:?} {in_key:?}");
    assert!(!shown.contains(TOKEN), "a secret is shown");
    Ok(())
}

#[test]
fn bug_198_a_private_tracker_gets_a_signal_without_its_secret() -> Result<()> {
    let (svc, host) = on_tracker(ProviderKind::Anvil)?;
    let text = format!("Login with {TOKEN} failed\nWorker panic in parser");
    let filed = host.get_issue(number(&svc.signal(&req("crash-1", &text), "cli")?)?)?;
    assert_eq!(filed.title, "Login with <redacted> failed");
    assert!(filed.body.contains("Worker panic in parser") && !filed.body.contains(TOKEN));
    Ok(())
}
