//! Tests for `drover signal` (drover#89): deduplication, crash auto-queue at front,
//! warning owner-ask triage, paused-repo handling, and signal ask answers.

use super::demo_service;
use crate::config::RepoConfig;
use crate::host::RepoHost;
use crate::signal::{
    signal_marker, SignalRequest, SignalSeverity, SIGNAL_ASK_KIND, SIGNAL_CLOSE_AS_NOISE_OPTION, SIGNAL_EVENT_KIND,
    SIGNAL_KEEP_UNQUEUED_OPTION, SIGNAL_QUEUE_NOW_OPTION,
};
use anyhow::Result;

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

    assert_eq!(rep.reference, format!("issue #{}", rep.issue));
    assert!(!rep.deduped);
    assert!(!rep.queued);
    assert!(!rep.paused);
    let ask_id = rep.ask_id.clone().ok_or_else(|| anyhow::anyhow!("expected ask_id"))?;

    // Filed on host with `signal` label and dedupe marker; NOT queued.
    let filed = host.get_issue(rep.issue)?;
    assert_eq!(filed.title, "API p99 latency spike");
    assert_eq!(filed.labels, vec!["signal"]);
    assert!(filed.body.contains(&signal_marker("beacon", "lat-1")));
    assert_eq!(svc.queue_list(Some("demo"), false)?, Vec::new());

    // Owner ask created with kind="signal" and the three triage options.
    let asks = svc.list_asks(Some("demo"), true)?;
    assert_eq!(asks.len(), 1);
    let ask = asks.first().ok_or_else(|| anyhow::anyhow!("missing ask"))?;
    assert_eq!(ask.id, ask_id);
    assert_eq!(ask.kind, SIGNAL_ASK_KIND);
    assert_eq!(ask.issue, Some(rep.issue));
    assert_eq!(
        ask.options,
        vec![
            SIGNAL_QUEUE_NOW_OPTION,
            SIGNAL_KEEP_UNQUEUED_OPTION,
            SIGNAL_CLOSE_AS_NOISE_OPTION,
        ]
    );

    // `signal-received` workflow event recorded in drover.db.
    let events = svc.recent_events(Some("demo"), 20)?;
    assert!(events
        .iter()
        .any(|e| e.kind == SIGNAL_EVENT_KIND && e.issue == Some(rep.issue)));
    Ok(())
}

#[test]
fn issue_flag_without_queue_or_crash_still_routes_to_owner_ask() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let mut r = req("err-1", "Background job returned 502");
    r.issue = true;
    r.severity = SignalSeverity::Error;

    let rep = svc.signal(&r, "cli")?;
    assert_eq!(rep.reference, format!("issue #{}", rep.issue));
    assert!(!rep.queued);
    assert!(rep.ask_id.is_some());
    assert_eq!(host.get_issue(rep.issue)?.labels, vec!["signal"]);
    assert_eq!(svc.queue_list(Some("demo"), false)?, Vec::new());
    Ok(())
}

#[test]
fn queue_flag_and_crash_issue_auto_queue_at_front_without_owner_ask() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let existing = host.create_issue("Normal backlog item", "Do later", &[])?;
    svc.queue_add("demo", existing.number, "test")?;

    // 1. `--issue --queue` (default severity): labeled ["signal"], queued at front.
    let mut q_req = req("urgent-1", "Queue backlog growing");
    q_req.issue = true;
    q_req.queue = true;
    let first = svc.signal(&q_req, "cli")?;
    assert_eq!(first.reference, format!("queued #{}", first.issue));
    assert!(first.queued);
    assert!(first.ask_id.is_none());
    assert_eq!(host.get_issue(first.issue)?.labels, vec!["signal"]);

    // 2. `--issue --severity crash` (without explicit `--queue`): labeled ["signal", "crash"], queued ahead of all.
    let mut crash_req = req("crash-1", "Worker panic in parser");
    crash_req.issue = true;
    crash_req.severity = SignalSeverity::Crash;
    let second = svc.signal(&crash_req, "cli")?;
    assert_eq!(second.reference, format!("queued #{}", second.issue));
    assert!(second.queued);
    assert!(second.ask_id.is_none());
    assert_eq!(host.get_issue(second.issue)?.labels, vec!["signal", "crash"]);

    // Queue order: crash-1 (front) -> urgent-1 -> normal backlog item.
    let queued_order: Vec<u64> = svc.queue_list(Some("demo"), false)?.iter().map(|e| e.issue).collect();
    assert_eq!(queued_order, vec![second.issue, first.issue, existing.number]);
    assert_eq!(svc.list_asks(Some("demo"), true)?, Vec::new());
    Ok(())
}

#[test]
fn repeated_signal_while_open_posts_comment_instead_of_duplicate_and_reopens_after_close() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let first = svc.signal(&req("dup-1", "First occurrence"), "cli")?;
    assert!(!first.deduped);

    // Repeating same source/key while open posts an occurrence comment and keeps one issue + one ask.
    let second = svc.signal(&req("dup-1", "Second occurrence details"), "cli")?;
    assert!(second.deduped);
    assert!(!second.queued);
    assert!(second.ask_id.is_none());
    assert_eq!(second.issue, first.issue);
    assert_eq!(second.reference, format!("issue #{}", first.issue));
    assert_eq!(host.list_issues(false)?.len(), 1);
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 1);

    let comments = host.with_state(|s| s.comments.clone())?;
    assert_eq!(comments.len(), 1);
    assert_eq!(comments.first().map(|c| c.0), Some(first.issue));
    assert!(comments
        .first()
        .is_some_and(|c| c.1.contains("Second occurrence details")));

    // Closing the issue allows a fresh recurrence to open a new issue.
    host.close_issue(first.issue)?;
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
    assert_eq!(rep.reference, format!("issue #{}", rep.issue));
    assert!(!rep.queued);
    assert!(rep.paused);
    assert!(rep.ask_id.is_some());
    assert_eq!(host.get_issue(rep.issue)?.labels, vec!["signal", "crash"]);
    assert_eq!(svc.queue_list(Some("demo"), false)?, Vec::new());

    let asks = svc.list_asks(Some("demo"), true)?;
    assert_eq!(asks.len(), 1);
    assert!(asks.first().is_some_and(|a| a.question.contains("paused")));
    Ok(())
}

#[test]
fn answering_signal_ask_queues_keeps_or_closes_the_filed_issue() -> Result<()> {
    let (svc, host, _) = demo_service(RepoConfig::default())?;
    let backlog = host.create_issue("Existing work", "", &[])?;
    svc.queue_add("demo", backlog.number, "test")?;

    // 1. "Queue now" (option 1) puts the signal issue at the front of the queue.
    let r1 = svc.signal(&req("triage-q", "Needs immediate fix"), "cli")?;
    let a1 = r1.ask_id.ok_or_else(|| anyhow::anyhow!("missing ask 1"))?;
    svc.answer_ask(&a1, "1", "owner")?;
    let order: Vec<u64> = svc.queue_list(Some("demo"), false)?.iter().map(|e| e.issue).collect();
    assert_eq!(order, vec![r1.issue, backlog.number]);

    // 2. "Keep unqueued for triage" (option 2) leaves the issue open and unqueued.
    let r2 = svc.signal(&req("triage-keep", "Low priority warning"), "cli")?;
    let a2 = r2.ask_id.ok_or_else(|| anyhow::anyhow!("missing ask 2"))?;
    svc.answer_ask(&a2, "2", "owner")?;
    assert_eq!(host.get_issue(r2.issue)?.state, "open");
    assert!(!svc.queue_list(Some("demo"), false)?.iter().any(|e| e.issue == r2.issue));

    // 3. "Close as noise" (option 3) closes the issue on the host.
    let r3 = svc.signal(&req("triage-noise", "Transient blip"), "cli")?;
    let a3 = r3.ask_id.ok_or_else(|| anyhow::anyhow!("missing ask 3"))?;
    svc.answer_ask(&a3, "3", "owner")?;
    assert_eq!(host.get_issue(r3.issue)?.state, "closed");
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
