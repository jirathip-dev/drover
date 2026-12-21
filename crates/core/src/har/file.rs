//! Reproducible bug filing for HAR findings (ADR `docs/architecture/ratchet-jobs`, §5 / S9).
//!
//! - On private trackers (`Anvil`, `Forgejo`), files each unique finding once as a `--repro` bug
//!   queued at the front of the repo's queue, carrying the redacted HAR entry and `Proof: run`.
//! - On public trackers (`GitHub`), holds security findings (`PUBLIC_FINDING`): nothing is posted
//!   to the public issue tracker; drover logs `har-finding { held: "public" }` and opens a deduped
//!   local owner ask.
//! - Every filed text goes through `RepoConfig::scrub` (`private_names`) and `contains_secret_leak`
//!   (`PUBLIC_LEAK`) before touching the host.

use super::analyze::{HarFinding, Unsafe};
use super::parse::{normalize_path_template, sanitize_perf_entry_json};
use super::scrub::contains_secret_leak;
use crate::config::{ProviderKind, RepoConfig};
use crate::db::StoreAccess;
use crate::host::RepoHost;
use crate::model::HostIssue;
use crate::service::DroverService;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Event kind logged for each HAR finding handled (filed or held on a public tracker).
pub(crate) const EVENT_HAR_FINDING: &str = "har-finding";
/// Owner ask kind opened locally when a security finding is held off a public tracker.
pub(crate) const PUBLIC_FINDING_ASK_KIND: &str = "security-finding";

/// Outcome for one HAR finding after filing/dedupe/public-tracker handling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiledFinding {
    pub kind: String,
    pub class: String,
    pub screen: String,
    pub host: String,
    pub path: String,
    /// Issue number when filed or matched against an existing open issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    /// True when an existing open issue matched (no new issue created).
    pub deduped: bool,
    /// True when held locally because the tracker is public (`PUBLIC_FINDING`).
    pub held_public: bool,
}

fn marker(dedupe_key: &str) -> String {
    format!("<!-- drover-har-finding: {dedupe_key} -->")
}

fn body_matches_marker(body: &str, dedupe_key: &str) -> bool {
    let exact = marker(dedupe_key);
    if body.contains(&exact) {
        return true;
    }
    let tag = format!("drover-har-finding: {dedupe_key}");
    body.lines().any(|line| {
        let trimmed = line.trim();
        let inner = trimmed
            .strip_prefix("<!--")
            .and_then(|s| s.strip_suffix("-->"))
            .map_or(trimmed, str::trim);
        inner == tag
    })
}

fn find_open_duplicate<'a>(open_issues: &'a [HostIssue], dedupe_key: &str) -> Option<&'a HostIssue> {
    open_issues
        .iter()
        .filter(|i| i.state.eq_ignore_ascii_case("open"))
        .filter(|i| body_matches_marker(&i.body, dedupe_key))
        .min_by_key(|i| i.number)
}

fn finding_labels(finding: &HarFinding) -> Vec<String> {
    if finding.class().is_security() {
        vec!["bug".into(), "repro".into(), "security".into(), "network".into()]
    } else {
        vec!["bug".into(), "repro".into(), "network".into()]
    }
}

fn build_repro_body(finding: &HarFinding, entry_json: &str, capture_cmd: Option<&str>, dedupe_key: &str) -> String {
    let proof_cmd = capture_cmd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("verify/explore HAR capture ($DROVER_HAR_DIR)");
    format!(
        "## Finding\n\n\
         - **Kind**: `{}` (`{}`)\n\
         - **Screen**: `{}`\n\
         - **Endpoint**: `{}{}`\n\
         - **Detail**: {}\n\n\
         ## Repro\n\n\
         Proof: run\n\
         ```sh\n\
         {proof_cmd}\n\
         ```\n\n\
         ## Redacted HAR entry\n\n\
         ```json\n\
         {}\n\
         ```\n\n\
         {}\n",
        finding.kind.kind_slug(),
        finding.class().as_str(),
        finding.screen,
        finding.host,
        finding.path,
        finding.kind.summary(),
        entry_json,
        marker(dedupe_key),
    )
}

/// True when `finding` must be held off a public tracker (`PUBLIC_FINDING`): either it is itself a security
/// finding, its redacted path would disclose a path secret, or its endpoint metadata would disclose a
/// co-occurring `UnknownHost` or `MixedContent` finding.
fn should_hold_public(finding: &HarFinding, batch: &[(HarFinding, Option<String>)]) -> bool {
    if finding.class().is_security() || finding.path.contains(super::scrub::REDACTED) {
        return true;
    }
    batch.iter().any(|(other, _)| {
        if other.screen != finding.screen || other.host != finding.host {
            return false;
        }
        match other.kind {
            Unsafe::UnknownHost => true,
            Unsafe::MixedContent => other.path == finding.path || normalize_path_template(&other.path) == finding.path,
            _ => false,
        }
    })
}

fn assert_no_public_leak(title: &str, body: &str) -> Result<()> {
    if let Some(kind) = contains_secret_leak(title).or_else(|| contains_secret_leak(body)) {
        bail!("PUBLIC_LEAK: refused to file HAR finding containing unredacted `{kind}`");
    }
    Ok(())
}

/// File HAR findings through [`DroverService`] (used by weekly `speed-app` runs and `drover ratchet har --file`).
pub fn file_findings(
    svc: &DroverService,
    repo: &str,
    findings: &[(HarFinding, Option<String>)],
    actor: &str,
) -> Result<Vec<FiledFinding>> {
    if findings.is_empty() {
        return Ok(Vec::new());
    }
    let cfg = svc.config_snapshot()?;
    let rcfg = cfg.repo(repo)?.clone();
    let host = svc.host(repo)?;
    let results = file_findings_with_access(repo, &rcfg, svc.store_access(), host.as_ref(), findings, actor)?;
    if results.iter().any(|r| r.issue.is_some() && !r.deduped) {
        svc.kick(Some(repo), "har finding queued");
    }
    Ok(results)
}

struct FileCtx<'a> {
    repo: &'a str,
    rcfg: &'a RepoConfig,
    store: StoreAccess<'a>,
    host: &'a dyn RepoHost,
    actor: &'a str,
    is_public: bool,
}

/// Core filing implementation usable from [`DroverService`] without holding the store mutex across host HTTP calls.
pub(crate) fn file_findings_with_access(
    repo: &str,
    rcfg: &RepoConfig,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    findings: &[(HarFinding, Option<String>)],
    actor: &str,
) -> Result<Vec<FiledFinding>> {
    if findings.is_empty() {
        return Ok(Vec::new());
    }
    let is_public = rcfg.provider == ProviderKind::Github;
    let needs_host_lookup = findings
        .iter()
        .any(|(f, _)| !(is_public && should_hold_public(f, findings)));
    let mut open_issues = if needs_host_lookup {
        host.list_issues(true)?
    } else {
        Vec::new()
    };
    let ctx = FileCtx {
        repo,
        rcfg,
        store,
        host,
        actor,
        is_public,
    };

    let mut out = Vec::with_capacity(findings.len());
    for (finding, capture_cmd) in findings {
        if is_public && should_hold_public(finding, findings) {
            out.push(hold_public_finding(repo, rcfg, store, finding, actor)?);
        } else {
            out.push(file_one_finding(
                &ctx,
                &mut open_issues,
                finding,
                capture_cmd.as_deref(),
            )?);
        }
    }
    Ok(out)
}

/// Result of a best-effort batch filing pass, including the dedupe keys of findings successfully delivered.
pub(crate) struct BestEffortFiling {
    pub filed: Vec<FiledFinding>,
    pub delivered_keys: Vec<String>,
    pub errors: Vec<String>,
}

fn deliver_best_effort_finding(
    ctx: &FileCtx<'_>,
    all_findings: &[(HarFinding, Option<String>)],
    open_issues: &mut Option<Vec<HostIssue>>,
    finding: &HarFinding,
    capture_cmd: Option<&str>,
    out: &mut BestEffortFiling,
) {
    let outcome = if ctx.is_public && should_hold_public(finding, all_findings) {
        hold_public_finding(ctx.repo, ctx.rcfg, ctx.store, finding, ctx.actor)
            .map_err(|err| format!("holding HAR finding ({}): {err:#}", finding.kind.kind_slug()))
    } else if let Some(issues) = open_issues.as_mut() {
        file_one_finding(ctx, issues, finding, capture_cmd)
            .map_err(|err| format!("filing HAR finding ({}): {err:#}", finding.kind.kind_slug()))
    } else {
        return;
    };
    match outcome {
        Ok(res) => {
            out.delivered_keys.push(finding.dedupe_key());
            out.filed.push(res);
        }
        Err(msg) => out.errors.push(msg),
    }
}

/// Best-effort batch filing for `drive` passes: one host error or `PUBLIC_LEAK` refusal logs an error and continues
/// filing the remaining findings instead of aborting the whole drive pass.
pub(crate) fn file_findings_best_effort_detailed(
    repo: &str,
    rcfg: &RepoConfig,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    findings: &[(HarFinding, Option<String>)],
    actor: &str,
) -> BestEffortFiling {
    let mut out = BestEffortFiling {
        filed: Vec::new(),
        delivered_keys: Vec::new(),
        errors: Vec::new(),
    };
    if findings.is_empty() {
        return out;
    }
    let is_public = rcfg.provider == ProviderKind::Github;
    let needs_host_lookup = findings
        .iter()
        .any(|(f, _)| !(is_public && should_hold_public(f, findings)));
    let mut open_issues = if needs_host_lookup {
        match host.list_issues(true) {
            Ok(issues) => Some(issues),
            Err(err) => {
                out.errors
                    .push(format!("listing open issues for HAR finding dedupe failed: {err:#}"));
                None
            }
        }
    } else {
        Some(Vec::new())
    };
    let ctx = FileCtx {
        repo,
        rcfg,
        store,
        host,
        actor,
        is_public,
    };
    for (finding, capture_cmd) in findings {
        deliver_best_effort_finding(
            &ctx,
            findings,
            &mut open_issues,
            finding,
            capture_cmd.as_deref(),
            &mut out,
        );
    }
    out
}

/// Convenience wrapper for tests returning `(filed, errors)`.
#[cfg(test)]
pub(crate) fn file_findings_best_effort(
    repo: &str,
    rcfg: &RepoConfig,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    findings: &[(HarFinding, Option<String>)],
    actor: &str,
) -> (Vec<FiledFinding>, Vec<String>) {
    let res = file_findings_best_effort_detailed(repo, rcfg, store, host, findings, actor);
    (res.filed, res.errors)
}

fn file_one_finding(
    ctx: &FileCtx<'_>,
    open_issues: &mut Vec<HostIssue>,
    finding: &HarFinding,
    capture_cmd: Option<&str>,
) -> Result<FiledFinding> {
    let title = ctx.rcfg.scrub(&finding.issue_title());
    let dedupe_key = ctx.rcfg.scrub(&finding.dedupe_key());
    if let Some(existing) = find_open_duplicate(open_issues, &dedupe_key) {
        return Ok(filed_record(finding, Some(existing.number), true, false));
    }

    let entry_json = if ctx.is_public && !finding.class().is_security() {
        sanitize_perf_entry_json(&finding.entry)
    } else {
        finding.entry.clone()
    };
    let body = ctx
        .rcfg
        .scrub(&build_repro_body(finding, &entry_json, capture_cmd, &dedupe_key));
    assert_no_public_leak(&title, &body)?;
    let labels = finding_labels(finding);
    let filed = ctx.host.create_issue(&title, &body, &labels)?;
    ctx.store.with(|s| {
        drop(s.queue_add_front_labeled(
            ctx.repo,
            filed.number,
            Some(&filed.title),
            Some(&filed.url),
            &labels,
            ctx.actor,
        )?);
        s.append_event(
            ctx.repo,
            Some(filed.number),
            EVENT_HAR_FINDING,
            ctx.actor,
            &json!({
                "kind": finding.kind.kind_slug(),
                "class": finding.class().as_str(),
                "screen": finding.screen,
                "host": finding.host,
                "path": finding.path,
                "issue": filed.number,
            }),
        )
    })?;
    open_issues.push(filed.clone());
    Ok(filed_record(finding, Some(filed.number), false, false))
}

fn filed_record(finding: &HarFinding, issue: Option<u64>, deduped: bool, held_public: bool) -> FiledFinding {
    FiledFinding {
        kind: finding.kind.kind_slug().to_string(),
        class: finding.class().as_str().to_string(),
        screen: finding.screen.clone(),
        host: finding.host.clone(),
        path: finding.path.clone(),
        issue,
        deduped,
        held_public,
    }
}

fn is_known_summary_prefix(s: &str) -> bool {
    [
        "secret/token passed in URL ",
        "credentials passed in URL userinfo",
        "cookie `",
        "response sets `Access-Control-Allow-Origin: *`",
        "insecure `http://`",
        "request contacted a host",
        "N+1 call pattern: ",
        "unbounded response payload: ",
    ]
    .iter()
    .any(|prefix| s.starts_with(prefix))
}

fn extract_public_finding_dedupe_key(question: &str) -> Option<&str> {
    let rest = question.strip_prefix("PUBLIC_FINDING held off public tracker for `")?;
    let (_, after_repo) = rest.split_once("` (")?;
    let before_screen = after_repo
        .rsplit_once(" on screen `")
        .map_or(after_repo, |(before, _)| before);
    for (idx, _) in before_screen.rmatch_indices("): ") {
        let after = before_screen.get(idx + 3..).unwrap_or_default();
        if is_known_summary_prefix(after) {
            return before_screen.get(..idx);
        }
    }
    before_screen.split_once("): ").map(|(key, _)| key)
}

fn public_finding_ask_matches(question: &str, dedupe_key: &str) -> bool {
    extract_public_finding_dedupe_key(question) == Some(dedupe_key)
}

fn hold_public_finding(
    repo: &str,
    rcfg: &RepoConfig,
    store: StoreAccess<'_>,
    finding: &HarFinding,
    actor: &str,
) -> Result<FiledFinding> {
    let dedupe_key = rcfg.scrub(&finding.dedupe_key());
    let question = rcfg.scrub(&format!(
        "PUBLIC_FINDING held off public tracker for `{repo}` ({dedupe_key}): {} on screen `{}` ({}{})",
        finding.kind.summary(),
        finding.screen,
        finding.host,
        finding.path,
    ));
    let deduped = store.with(|s| {
        let already_open = s
            .list_asks(Some(repo), true)?
            .iter()
            .any(|a| a.kind == PUBLIC_FINDING_ASK_KIND && public_finding_ask_matches(&a.question, &dedupe_key));
        if !already_open {
            drop(s.create_ask(
                repo,
                None,
                PUBLIC_FINDING_ASK_KIND,
                &question,
                &["Acknowledge".into()],
                actor,
            )?);
            s.append_event(
                repo,
                None,
                EVENT_HAR_FINDING,
                actor,
                &json!({
                    "kind": finding.kind.kind_slug(),
                    "class": finding.class().as_str(),
                    "screen": finding.screen,
                    "host": finding.host,
                    "path": finding.path,
                    "held": "public",
                }),
            )?;
        }
        Ok(already_open)
    })?;
    Ok(FiledFinding {
        kind: finding.kind.kind_slug().to_string(),
        class: finding.class().as_str().to_string(),
        screen: finding.screen.clone(),
        host: finding.host.clone(),
        path: finding.path.clone(),
        issue: None,
        deduped,
        held_public: true,
    })
}
