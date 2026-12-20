//! `drover signal` (drover#89): lean inbound signal ingestion for Beacon Signals Hub.
//!
//! Signals are deduplicated against open issues via `<!-- drover-signal: <source>/<key> -->`.
//! Crashes / `--queue` auto-queue at the front of the repo's queue (when unpaused); warnings and
//! paused-repo signals file an unqueued issue and open an owner ask (`kind = "signal"`) so the
//! owner decides before spawning a lane.

use crate::model::{AskRecord, HostIssue};
use crate::service::DroverService;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Ask kind opened for unqueued signals awaiting owner triage.
pub(crate) const SIGNAL_ASK_KIND: &str = "signal";
/// Workflow event emitted whenever `drover signal` handles a signal.
pub(crate) const SIGNAL_EVENT_KIND: &str = "signal-received";
/// Signal ask option that enqueues the issue at the front of the queue immediately.
pub(crate) const SIGNAL_QUEUE_NOW_OPTION: &str = "Queue now";
/// Signal ask option that leaves the issue open and unqueued for manual triage.
pub(crate) const SIGNAL_KEEP_UNQUEUED_OPTION: &str = "Keep unqueued for triage";
/// Signal ask option that closes the issue on the host as noise.
pub(crate) const SIGNAL_CLOSE_AS_NOISE_OPTION: &str = "Close as noise";

const MAX_TITLE_CHARS: usize = 120;

/// Severity of an inbound signal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignalSeverity {
    Crash,
    Error,
    #[default]
    Warn,
}

impl SignalSeverity {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::Error => "error",
            Self::Warn => "warn",
        }
    }
}

/// Parameters for [`DroverService::signal`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalRequest {
    pub repo: String,
    pub source: String,
    pub key: String,
    pub text: String,
    pub issue: bool,
    pub queue: bool,
    pub severity: SignalSeverity,
}

/// Result of handling one inbound signal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalReport {
    pub repo: String,
    pub source: String,
    pub key: String,
    pub severity: SignalSeverity,
    pub issue: u64,
    pub issue_url: String,
    /// True when an open issue with `drover-signal: <source>/<key>` already existed and received a comment.
    pub deduped: bool,
    /// True when the issue was enqueued at the front of `<repo>`'s queue.
    pub queued: bool,
    /// True when `<repo>` is paused (so auto-queue was skipped).
    pub paused: bool,
    /// Owner ask opened for triage, when the issue was left unqueued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_id: Option<String>,
    /// Single-line reference printed to stdout (`queued #<N>` or `issue #<N>`), stored by Beacon as `fired.reference`.
    pub reference: String,
}

/// HTML comment stamped in signal issue bodies for deduplication.
#[must_use]
pub(crate) fn signal_marker(source: &str, key: &str) -> String {
    format!("<!-- drover-signal: {source}/{key} -->")
}

/// Whether `body` carries the dedupe marker for `source`/`key` (exact match, no prefix collisions).
#[must_use]
pub(crate) fn body_matches_signal(body: &str, source: &str, key: &str) -> bool {
    let exact = signal_marker(source, key);
    if body.contains(&exact) {
        return true;
    }
    let tag = format!("drover-signal: {source}/{key}");
    body.lines().any(|line| {
        let trimmed = line.trim();
        let inner = trimmed
            .strip_prefix("<!--")
            .and_then(|s| s.strip_suffix("-->"))
            .map_or(trimmed, str::trim);
        inner == tag
    })
}

fn signal_labels(severity: SignalSeverity) -> Vec<String> {
    match severity {
        SignalSeverity::Crash => vec!["signal".into(), "crash".into()],
        SignalSeverity::Error | SignalSeverity::Warn => vec!["signal".into()],
    }
}

fn should_auto_queue(req: &SignalRequest) -> bool {
    req.queue || (req.issue && req.severity == SignalSeverity::Crash)
}

fn signal_ask_options() -> Vec<String> {
    vec![
        SIGNAL_QUEUE_NOW_OPTION.to_string(),
        SIGNAL_KEEP_UNQUEUED_OPTION.to_string(),
        SIGNAL_CLOSE_AS_NOISE_OPTION.to_string(),
    ]
}

fn issue_title(text: &str) -> String {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(text);
    if first.chars().count() <= MAX_TITLE_CHARS {
        return first.to_string();
    }
    let prefix: String = first.chars().take(MAX_TITLE_CHARS - 1).collect();
    format!("{prefix}…")
}

fn issue_body(source: &str, key: &str, severity: SignalSeverity, text: &str) -> String {
    format!(
        "{text}\n\n---\n- **Source**: `{source}`\n- **Key**: `{key}`\n- **Severity**: `{}`\n\n{}\n",
        severity.as_str(),
        signal_marker(source, key),
    )
}

fn occurrence_comment(source: &str, key: &str, severity: SignalSeverity, text: &str) -> String {
    format!(
        "Signal recurred from `{source}` (`{key}`, severity `{}`):\n\n{text}",
        severity.as_str(),
    )
}

fn signal_ask_question(
    repo: &str,
    issue: u64,
    title: &str,
    source: &str,
    key: &str,
    severity: SignalSeverity,
    paused_skip: bool,
) -> String {
    if paused_skip {
        format!(
            "Signal ({}) from `{source}` (`{key}`) filed #{issue}: {title} (repo `{repo}` is paused; auto-queue skipped)",
            severity.as_str()
        )
    } else {
        format!(
            "Signal ({}) from `{source}` (`{key}`) filed #{issue}: {title}",
            severity.as_str()
        )
    }
}

fn validate_inputs(req: &SignalRequest) -> Result<(&str, &str, &str, &str)> {
    let repo = req.repo.trim();
    let source = req.source.trim();
    let key = req.key.trim();
    let text = req.text.trim();
    if repo.is_empty() {
        bail!("signal requires a non-empty repo");
    }
    if source.is_empty() || source.contains(['\n', '\r']) || source.contains("-->") {
        bail!("signal --source must be a non-empty single line without `-->`");
    }
    if key.is_empty() || key.contains(['\n', '\r']) || key.contains("-->") {
        bail!("signal --key must be a non-empty single line without `-->`");
    }
    if text.is_empty() {
        bail!("signal --text must not be empty");
    }
    Ok((repo, source, key, text))
}

impl DroverService {
    /// Handle an inbound signal (`drover signal`): deduplicate against open issues, then either
    /// auto-queue at the front (crashes / `--queue` on an unpaused repo) or open an owner ask.
    pub fn signal(&self, req: &SignalRequest, actor: &str) -> Result<SignalReport> {
        let (repo, source, key, text) = validate_inputs(req)?;
        let paused = self.read_cfg()?.repo(repo)?.paused;
        let host = self.host(repo)?;
        let open_issues = host.list_issues(true)?;
        if let Some(existing) = open_issues
            .iter()
            .filter(|i| i.state == "open" && body_matches_signal(&i.body, source, key))
            .min_by_key(|i| i.number)
        {
            return self.record_deduped_signal(repo, source, key, text, req.severity, paused, existing, actor);
        }

        let title = issue_title(text);
        let body = issue_body(source, key, req.severity, text);
        let labels = signal_labels(req.severity);
        let filed = host.create_issue(&title, &body, &labels)?;
        self.route_new_signal(repo, source, key, req, &filed, &title, paused, actor)
    }

    fn record_deduped_signal(
        &self,
        repo: &str,
        source: &str,
        key: &str,
        text: &str,
        severity: SignalSeverity,
        paused: bool,
        existing: &HostIssue,
        actor: &str,
    ) -> Result<SignalReport> {
        let host = self.host(repo)?;
        host.comment_issue(existing.number, &occurrence_comment(source, key, severity, text))?;
        let reference = format!("issue #{}", existing.number);
        self.append_event(
            repo,
            Some(existing.number),
            SIGNAL_EVENT_KIND,
            actor,
            &json!({
                "source": source,
                "key": key,
                "severity": severity.as_str(),
                "deduped": true,
                "queued": false,
                "paused": paused,
                "reference": reference,
            }),
        )?;
        Ok(SignalReport {
            repo: repo.to_string(),
            source: source.to_string(),
            key: key.to_string(),
            severity,
            issue: existing.number,
            issue_url: existing.url.clone(),
            deduped: true,
            queued: false,
            paused,
            ask_id: None,
            reference,
        })
    }

    fn route_new_signal(
        &self,
        repo: &str,
        source: &str,
        key: &str,
        req: &SignalRequest,
        filed: &HostIssue,
        title: &str,
        paused: bool,
        actor: &str,
    ) -> Result<SignalReport> {
        let auto_queue = should_auto_queue(req);
        let (queued, ask_id, reference) = if auto_queue && !paused {
            let _ = self.queue_add_front_known(
                repo,
                filed.number,
                Some(&filed.title),
                Some(&filed.url),
                &filed.labels,
                actor,
            )?;
            (true, None, format!("queued #{}", filed.number))
        } else {
            let question = signal_ask_question(repo, filed.number, title, source, key, req.severity, auto_queue);
            let ask = self.create_ask(
                repo,
                Some(filed.number),
                SIGNAL_ASK_KIND,
                &question,
                &signal_ask_options(),
                actor,
            )?;
            (false, Some(ask.id), format!("issue #{}", filed.number))
        };
        self.append_event(
            repo,
            Some(filed.number),
            SIGNAL_EVENT_KIND,
            actor,
            &json!({
                "source": source,
                "key": key,
                "severity": req.severity.as_str(),
                "deduped": false,
                "queued": queued,
                "paused": paused,
                "ask_id": ask_id,
                "reference": reference,
            }),
        )?;
        Ok(SignalReport {
            repo: repo.to_string(),
            source: source.to_string(),
            key: key.to_string(),
            severity: req.severity,
            issue: filed.number,
            issue_url: filed.url.clone(),
            deduped: false,
            queued,
            paused,
            ask_id,
            reference,
        })
    }

    /// Acts on an answered `kind = "signal"` owner ask: `"Queue now"` enqueues the linked issue at the
    /// front of its repo's queue, `"Close as noise"` closes it on the host, and anything else leaves it
    /// open and unqueued for manual triage.
    pub(crate) fn apply_signal_ask_answer(&self, ask: &AskRecord, actor: &str) {
        let (Some(issue_n), Some(answer)) = (ask.issue, ask.answer.as_deref().map(str::trim)) else {
            return;
        };
        if answer.eq_ignore_ascii_case(SIGNAL_QUEUE_NOW_OPTION) {
            let hi = self.host(&ask.repo).ok().and_then(|h| h.get_issue(issue_n).ok());
            let title = hi.as_ref().map(|i| i.title.as_str());
            let url = hi.as_ref().map(|i| i.url.as_str());
            let labels = hi.as_ref().map_or(&[][..], |i| i.labels.as_slice());
            if let Err(err) =
                self.with_store(|s| s.queue_add_front_labeled(&ask.repo, issue_n, title, url, labels, actor))
            {
                self.log_signal_ask_error(&ask.repo, issue_n, &ask.id, "queue", &err, actor);
            }
        } else if answer.eq_ignore_ascii_case(SIGNAL_CLOSE_AS_NOISE_OPTION) {
            let res = self.host(&ask.repo).and_then(|host| {
                drop(host.comment_issue(issue_n, &format!("Closed as noise by {actor} (ask {}).", ask.id)));
                host.close_issue(issue_n)
            });
            if let Err(err) = res {
                self.log_signal_ask_error(&ask.repo, issue_n, &ask.id, "close", &err, actor);
            }
        }
    }

    fn log_signal_ask_error(
        &self,
        repo: &str,
        issue: u64,
        ask_id: &str,
        action: &str,
        err: &anyhow::Error,
        actor: &str,
    ) {
        let msg = format!("{err:#}");
        drop(self.append_event(
            repo,
            Some(issue),
            "signal-ask-action-failed",
            actor,
            &json!({ "ask": ask_id, "action": action, "error": msg }),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        body_matches_signal, issue_body, issue_title, should_auto_queue, signal_labels, signal_marker, validate_inputs,
        SignalRequest, SignalSeverity,
    };

    #[test]
    fn marker_matches_exact_key_without_prefix_collisions() {
        let body = issue_body("beacon", "sig-1", SignalSeverity::Warn, "High latency");
        assert!(body.contains(&signal_marker("beacon", "sig-1")));
        assert!(body_matches_signal(&body, "beacon", "sig-1"));
        assert!(!body_matches_signal(&body, "beacon", "sig-10"));
        assert!(!body_matches_signal(&body, "beacon", "sig-"));
        assert!(!body_matches_signal(&body, "other", "sig-1"));
        assert!(body_matches_signal("drover-signal: beacon/sig-1", "beacon", "sig-1"));
        assert!(!body_matches_signal("drover-signal: beacon/sig-10", "beacon", "sig-1"));
    }

    #[test]
    fn title_uses_first_non_empty_line_and_truncates_utf8_safely() {
        assert_eq!(issue_title("\n  API 500 spike \nstack trace"), "API 500 spike");
        let long = "é".repeat(150);
        let t = issue_title(&long);
        assert_eq!(t.chars().count(), 120);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn labels_and_auto_queue_follow_routing_policy() {
        assert_eq!(signal_labels(SignalSeverity::Crash), vec!["signal", "crash"]);
        assert_eq!(signal_labels(SignalSeverity::Error), vec!["signal"]);
        assert_eq!(signal_labels(SignalSeverity::Warn), vec!["signal"]);

        let base = SignalRequest {
            repo: "demo".into(),
            source: "beacon".into(),
            key: "k1".into(),
            text: "msg".into(),
            issue: false,
            queue: false,
            severity: SignalSeverity::Warn,
        };
        assert!(!should_auto_queue(&base));
        assert!(!should_auto_queue(&SignalRequest {
            issue: true,
            ..base.clone()
        }));
        assert!(!should_auto_queue(&SignalRequest {
            severity: SignalSeverity::Crash,
            ..base.clone()
        }));
        assert!(should_auto_queue(&SignalRequest {
            issue: true,
            severity: SignalSeverity::Crash,
            ..base.clone()
        }));
        assert!(should_auto_queue(&SignalRequest { queue: true, ..base }));
    }

    #[test]
    fn validate_rejects_empty_or_malformed_fields() {
        let ok = SignalRequest {
            repo: "demo".into(),
            source: "beacon".into(),
            key: "prod/api/500".into(),
            text: "alert".into(),
            issue: false,
            queue: false,
            severity: SignalSeverity::Warn,
        };
        assert!(validate_inputs(&ok).is_ok());
        assert!(validate_inputs(&SignalRequest {
            source: " ".into(),
            ..ok.clone()
        })
        .is_err());
        assert!(validate_inputs(&SignalRequest {
            key: "a\nb".into(),
            ..ok.clone()
        })
        .is_err());
        assert!(validate_inputs(&SignalRequest {
            key: "a-->b".into(),
            ..ok.clone()
        })
        .is_err());
        assert!(validate_inputs(&SignalRequest {
            text: String::new(),
            ..ok
        })
        .is_err());
    }
}
