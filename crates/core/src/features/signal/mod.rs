use crate::config::RepoConfig;
use crate::model::{AskRecord, HostIssue};
use crate::service::DroverService;
use anyhow::{bail, Result};
use drover_ratchet::tracker_text::{clean, without_secrets, Origin};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub(crate) const SIGNAL_ASK_KIND: &str = "signal";
pub(crate) const SIGNAL_EVENT_KIND: &str = "signal-received";
pub(crate) const SIGNAL_QUEUE_NOW_OPTION: &str = "Queue now";
pub(crate) const SIGNAL_KEEP_UNQUEUED_OPTION: &str = "Keep unqueued for triage";
pub(crate) const SIGNAL_CLOSE_AS_NOISE_OPTION: &str = "Close as noise";

const MAX_TITLE_CHARS: usize = 120;
const MASKED_SOURCE: &str = "***";

type Name = (String, String);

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
    /// The issue the signal is on, or nothing when Drover held it back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_url: Option<String>,
    /// True when an open issue with `drover-signal: <source>/<key>` already existed and received a comment.
    pub deduped: bool,
    /// True when the issue was enqueued at the front of `<repo>`'s queue.
    pub queued: bool,
    /// True when `<repo>` is paused (so auto-queue was skipped).
    pub paused: bool,
    /// Owner ask opened for triage, when the issue was left unqueued or the signal was held back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_id: Option<String>,
    /// Single-line reference printed to stdout (`queued #<N>`, `issue #<N>` or `held <ask>`), stored by Beacon as `fired.reference`.
    pub reference: String,
}

#[must_use]
pub(crate) fn signal_marker(source: &str, key: &str) -> String {
    format!("<!-- drover-signal: {source}/{key} -->")
}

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

fn issue_body(source: &str, key: &str, marker: &str, severity: SignalSeverity, text: &str) -> String {
    format!(
        "{text}\n\n---\n- **Source**: `{source}`\n- **Key**: `{key}`\n- **Severity**: `{}`\n\n{marker}\n",
        severity.as_str(),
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

fn shown_name(cfg: &RepoConfig, name: &str) -> String {
    without_secrets(name).map_or_else(|| "hidden".into(), |safe| cfg.scrub(&safe.text))
}

impl DroverService {
    /// Handle an inbound signal (`drover signal`): deduplicate against open issues, then either auto-queue at the front (crashes / `--queue` on an unpaused repo) or open an owner ask.
    pub fn signal(&self, req: &SignalRequest, actor: &str) -> Result<SignalReport> {
        let (repo, raw_source, raw_key, raw_text) = validate_inputs(req)?;
        let cfg = self.read_cfg()?;
        let rcfg = cfg.repo(repo)?;
        let paused = rcfg.paused;
        let (source, masked_key) = (&*shown_name(rcfg, raw_source), &*shown_name(rcfg, raw_key));
        let (key, marker, known) = &self.known_as(repo, (raw_source, raw_key), (source, masked_key))?;
        let names = format!("{raw_source}\n{raw_key}");
        let has_safe_names = without_secrets(&names).is_some_and(|safe| !safe.redacted);
        let whole = if has_safe_names {
            raw_text.to_string()
        } else {
            format!("{names}\n\n{raw_text}")
        };
        let host = self.host(repo)?;
        let open_issues = host.list_all_open_issues()?;
        let existing = open_issues
            .iter()
            .filter(|i| i.state == "open" && known.iter().any(|(s, k)| body_matches_signal(&i.body, s, k)))
            .min_by_key(|i| i.number);

        let origin = Origin {
            repo,
            issue: existing.map(|i| i.number),
            what: &format!("signal `{source}` (`{key}`)"),
            actor,
        };
        let posted = origin.post(self.store_access(), &whole, clean(rcfg, &whole))?;
        let mut opened = Vec::new();
        let ask_id = origin.ask(self.store_access(), &posted, &mut opened)?;
        for ask in &opened {
            self.announce_ask(ask);
        }

        if let Some(existing) = existing {
            return self.record_deduped_signal(
                repo,
                source,
                key,
                &posted.text,
                req.severity,
                paused,
                existing,
                ask_id,
                actor,
            );
        }
        if let Some(ask_id) = ask_id {
            return self.record_held_signal(repo, source, key, req.severity, paused, ask_id, actor);
        }
        let title = issue_title(&clean(rcfg, raw_text).map_or_else(|_| String::new(), |safe| safe.text));
        let body = issue_body(source, key, marker, req.severity, &posted.text);
        let labels = signal_labels(req.severity);
        let filed = host.create_issue(&title, &body, &labels)?;
        self.route_new_signal(repo, source, key, req, &filed, &title, paused, actor)
    }

    fn known_as(&self, repo: &str, raw: (&str, &str), shown: (&str, &str)) -> Result<(String, String, Vec<Name>)> {
        let owned = |(source, key): (&str, &str)| (source.to_string(), key.to_string());
        let raw_marker = signal_marker(raw.0, raw.1);
        let masked = (raw != shown).then(|| signal_marker(shown.0, shown.1));
        let number = self.with_store(|s| s.masked_name(repo, &raw_marker, masked.as_deref()))?;
        let Some((id, is_first)) = number else {
            return Ok((raw.1.into(), raw_marker, vec![owned(raw)]));
        };
        let id = id.to_string();
        let mut known = vec![owned(raw), owned((MASKED_SOURCE, &id))];
        if masked.is_none() {
            return Ok((raw.1.into(), raw_marker, known));
        }
        known.extend(is_first.then(|| owned(shown)));
        Ok((format!("{} ({id})", shown.1), signal_marker(MASKED_SOURCE, &id), known))
    }

    fn record_held_signal(
        &self,
        repo: &str,
        source: &str,
        key: &str,
        severity: SignalSeverity,
        paused: bool,
        ask_id: String,
        actor: &str,
    ) -> Result<SignalReport> {
        let reference = format!("held {ask_id}");
        self.append_event(
            repo,
            None,
            SIGNAL_EVENT_KIND,
            actor,
            &json!({
                "source": source,
                "key": key,
                "severity": severity.as_str(),
                "deduped": false,
                "queued": false,
                "paused": paused,
                "ask_id": ask_id,
                "reference": reference,
            }),
        )?;
        Ok(SignalReport {
            repo: repo.to_string(),
            source: source.to_string(),
            key: key.to_string(),
            severity,
            issue: None,
            issue_url: None,
            deduped: false,
            queued: false,
            paused,
            ask_id: Some(ask_id),
            reference,
        })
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
        ask_id: Option<String>,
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
                "ask_id": ask_id,
                "reference": reference,
            }),
        )?;
        Ok(SignalReport {
            repo: repo.to_string(),
            source: source.to_string(),
            key: key.to_string(),
            severity,
            issue: Some(existing.number),
            issue_url: Some(existing.url.clone()),
            deduped: true,
            queued: false,
            paused,
            ask_id,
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
            issue: Some(filed.number),
            issue_url: Some(filed.url.clone()),
            deduped: false,
            queued,
            paused,
            ask_id,
            reference,
        })
    }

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
        let marker = signal_marker("beacon", "sig-1");
        let body = issue_body("beacon", "sig-1", &marker, SignalSeverity::Warn, "High latency");
        assert!(body.contains(&marker));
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
