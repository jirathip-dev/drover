//! The ratchet's state in drover's event log (ADR §1): per repo, job and metric, written only here.
//!
//! | Event | Written by |
//! |---|---|
//! | `ratchet-seeded` (`why: first \| host`) | the job's weekly run, or a merge with no held value on this host |
//! | `ratchet-moved` | a merge that improved its base without weakening the held value |
//! | `ratchet-slipped` | a weekly run or a partial recovery still outside the held band |
//! | `ratchet-run` | the job's weekly run, naming the issue it filed |
//! | `ratchet-row` | the `ratchet` check part, one per metric at a PR head |
//! | `ratchet-network-breach` | the `ratchet` check part, hard `[network]` budget breaches and findings at a PR head |
//! | `ratchet-network-finding-delivered` | `drive`, recording HAR findings delivered for a PR `(head_sha, base_sha)` |
//! | `ratchet-filed` | `drover ratchet file` |
//! | `ratchet-slice` | a merge of a PR naming `Idea: #N` |
//! | `job-skipped` | a ratchet job with no recipe, once per changed reason |

use super::link::{self, Idea, Ideas};
use super::recipe::Better;
use super::share::Share;
use super::verdict::{compare, verdict, Row, Verdict};
use crate::db::Store;
use crate::model::EventRecord;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(crate) const SEEDED: &str = "ratchet-seeded";
pub(crate) const MOVED: &str = "ratchet-moved";
pub(crate) const SLIPPED: &str = "ratchet-slipped";
pub(crate) const RUN: &str = "ratchet-run";
pub(crate) const ROW: &str = "ratchet-row";
pub(crate) const NETWORK_BREACH: &str = "ratchet-network-breach";
pub(crate) const NETWORK_FINDING_DELIVERED: &str = "ratchet-network-finding-delivered";
pub(crate) const FILED: &str = "ratchet-filed";
pub(crate) const SLICE: &str = "ratchet-slice";
pub(crate) const JOB_SKIPPED: &str = "job-skipped";
pub(crate) const LAW_CHANGE: &str = "law-list-change";
pub(crate) const LAW_DECISION: &str = "law-list-decision";

/// A metric's held value: the latest `ratchet-seeded` or `ratchet-moved`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Held {
    pub value: f64,
    /// The integration sha it was measured at.
    pub sha: String,
    /// The host it was measured on; a value is never compared across hosts.
    pub host: String,
    pub at: i64,
    /// A weekly run found the head worse since, and no merge has restored it.
    pub slipped: bool,
}

fn s<'a>(d: &'a Value, k: &str) -> &'a str {
    d.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn f(d: &Value, k: &str) -> Option<f64> {
    d.get(k).and_then(Value::as_f64)
}

/// [`Held`] of `job`'s `metric` from `events` (oldest first).
pub(crate) fn held_in(events: &[EventRecord], job: &str, metric: &str) -> Option<Held> {
    let mut held: Option<Held> = None;
    for e in events
        .iter()
        .filter(|e| s(&e.data, "job") == job && s(&e.data, "metric") == metric)
    {
        let value = match e.kind.as_str() {
            SEEDED => f(&e.data, "value"),
            MOVED => f(&e.data, "to"),
            SLIPPED => {
                if let Some(h) = held.as_mut() {
                    h.slipped = true;
                }
                None
            }
            _ => None,
        };
        if let Some(value) = value {
            held = Some(Held {
                value,
                sha: s(&e.data, "sha").to_string(),
                host: s(&e.data, "host").to_string(),
                at: e.ts,
                slipped: false,
            });
        }
    }
    held
}

/// The held value of `job`'s `metric` on `repo`.
pub(crate) fn held(store: &Store, repo: &str, job: &str, metric: &str) -> Result<Option<Held>> {
    Ok(held_in(
        &store.events_of_kinds(repo, &[SEEDED, MOVED, SLIPPED])?,
        job,
        metric,
    ))
}

/// What a weekly run's head measurement means against the held value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// No held value (`first`), or one from another host (`host`): seed.
    Seed(&'static str),
    /// Worse than held past the band.
    Slip,
    /// Within the band, or better (only a merge moves the held value).
    Hold,
}

/// Pure: a weekly run measured `value` on `host`; what to record against `held`.
pub(crate) fn assess(held: Option<&Held>, value: f64, band_pct: f64, better: Better, host: &str) -> Step {
    match held {
        None => Step::Seed("first"),
        Some(h) if h.host != host => Step::Seed("host"),
        Some(h) if compare(h.value, value, band_pct, better) == Verdict::Worse => Step::Slip,
        Some(_) => Step::Hold,
    }
}

/// One metric's weekly measurement, for [`record_run`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Measured {
    pub metric: String,
    pub unit: String,
    pub better: Better,
    pub value: f64,
    pub band_pct: f64,
}

/// Record a weekly run of `job` at integration `sha` on `host`: seed or slip each metric. Returns each metric's
/// step and the value it was held at before.
pub(crate) fn record_run(
    store: &Store,
    repo: &str,
    job: &str,
    sha: &str,
    host: &str,
    measured: &[Measured],
    actor: &str,
) -> Result<Vec<(Measured, Step, Option<Held>)>> {
    let mut out = Vec::new();
    for m in measured {
        let before = held(store, repo, job, &m.metric)?;
        let step = assess(before.as_ref(), m.value, m.band_pct, m.better, host);
        match (&step, &before) {
            (Step::Seed(why), _) => {
                store.append_event(
                    repo,
                    None,
                    SEEDED,
                    actor,
                    &json!({"job": job, "metric": m.metric, "value": m.value, "unit": m.unit, "better": m.better,
                            "sha": sha, "host": host, "why": why}),
                )?;
            }
            (Step::Slip, Some(h)) => {
                let prs = merged_prs_since(store, repo, h.at)?;
                store.append_event(
                    repo,
                    None,
                    SLIPPED,
                    actor,
                    &json!({"job": job, "metric": m.metric, "held": h.value, "value": m.value,
                            "band_pct": m.band_pct, "sha": sha, "prs": prs}),
                )?;
            }
            _ => {}
        }
        out.push((m.clone(), step, before));
    }
    Ok(out)
}

/// PR numbers merged on `repo` since unix time `ts`.
pub(crate) fn merged_prs_since(store: &Store, repo: &str, ts: i64) -> Result<Vec<u64>> {
    Ok(store
        .events_of_kinds(repo, &["merged"])?
        .into_iter()
        .filter(|e| e.ts >= ts)
        .filter_map(|e| e.data.get("pr").and_then(Value::as_u64))
        .collect())
}

/// Record that `job`'s weekly run filed `issue`.
pub(crate) fn record_job_issue(
    store: &Store,
    repo: &str,
    job: &str,
    issue: u64,
    playbook: Option<&str>,
    actor: &str,
) -> Result<()> {
    store.append_event(
        repo,
        Some(issue),
        RUN,
        actor,
        &json!({"job": job, "issue": issue, "playbook": playbook}),
    )?;
    Ok(())
}

/// The ratchet job whose weekly run filed `issue`, and its playbook mark.
pub(crate) fn job_of_issue(store: &Store, repo: &str, issue: u64) -> Result<Option<(String, Option<String>)>> {
    Ok(store
        .events_of_kinds(repo, &[RUN])?
        .into_iter()
        .rev()
        .find(|e| e.issue == Some(issue))
        .map(|e| {
            (
                s(&e.data, "job").to_string(),
                e.data.get("playbook").and_then(Value::as_str).map(String::from),
            )
        }))
}

/// The last issue `job`'s weekly run filed on `repo`.
pub(crate) fn last_job_issue(store: &Store, repo: &str, job: &str) -> Result<Option<u64>> {
    Ok(store
        .events_of_kinds(repo, &[RUN])?
        .into_iter()
        .rev()
        .find(|e| s(&e.data, "job") == job)
        .and_then(|e| e.issue))
}

/// Log `job-skipped` for `job` unless its last one gave the same `why`. Returns whether it logged.
pub(crate) fn record_skip(store: &Store, repo: &str, job: &str, why: &str, actor: &str) -> Result<bool> {
    let last = store
        .events_of_kinds(repo, &[JOB_SKIPPED])?
        .into_iter()
        .rev()
        .find(|e| s(&e.data, "job") == job);
    if last.is_some_and(|e| s(&e.data, "why") == why) {
        return Ok(false);
    }
    store.append_event(repo, None, JOB_SKIPPED, actor, &json!({"job": job, "why": why}))?;
    Ok(true)
}

/// The last `job-skipped` reason of `job`, if the job has skipped since it last filed an issue.
pub(crate) fn skip_reason(store: &Store, repo: &str, job: &str) -> Result<Option<String>> {
    let last = store
        .events_of_kinds(repo, &[JOB_SKIPPED, RUN])?
        .into_iter()
        .rev()
        .find(|e| s(&e.data, "job") == job);
    Ok(last
        .filter(|e| e.kind == JOB_SKIPPED)
        .map(|e| s(&e.data, "why").to_string()))
}

/// One check-part row as recorded: the row and the trees and host it was measured at.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RowAt {
    pub row: Row,
    pub head_sha: String,
    pub base_sha: String,
    pub host: String,
}

/// Record a check-part row for `issue`.
pub(crate) fn record_row(store: &Store, repo: &str, issue: u64, at: &RowAt, actor: &str) -> Result<()> {
    let mut data = serde_json::to_value(&at.row)?;
    if let Some(obj) = data.as_object_mut() {
        obj.insert("head_sha".into(), json!(at.head_sha));
        obj.insert("base_sha".into(), json!(at.base_sha));
        obj.insert("host".into(), json!(at.host));
    }
    store.append_event(repo, Some(issue), ROW, actor, &data)?;
    Ok(())
}

/// The latest row per metric of `issue` at `head_sha` (and `base_sha`, when given), oldest metric first.
pub(crate) fn rows_at(
    store: &Store,
    repo: &str,
    issue: u64,
    head_sha: &str,
    base_sha: Option<&str>,
) -> Result<Vec<RowAt>> {
    let mut out: Vec<RowAt> = Vec::new();
    for e in store
        .events_of_kinds(repo, &[ROW])?
        .into_iter()
        .filter(|e| e.issue == Some(issue))
    {
        if s(&e.data, "head_sha") != head_sha || base_sha.is_some_and(|b| s(&e.data, "base_sha") != b) {
            continue;
        }
        let Ok(row) = serde_json::from_value::<Row>(e.data.clone()) else {
            continue;
        };
        let at = RowAt {
            row,
            head_sha: head_sha.to_string(),
            base_sha: s(&e.data, "base_sha").to_string(),
            host: s(&e.data, "host").to_string(),
        };
        match out
            .iter_mut()
            .find(|r| r.row.job == at.row.job && r.row.metric == at.row.metric)
        {
            Some(slot) => *slot = at,
            None => out.push(at),
        }
    }
    Ok(out)
}

/// Key identifying one PR's `[network]` measurement at exact `(head_sha, base_sha)` trees.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NetworkBreachKey<'a> {
    pub repo: &'a str,
    pub issue: u64,
    pub job: &'a str,
    pub head_sha: &'a str,
    pub base_sha: &'a str,
}

/// Complete cached `[network]` budget verdict, recorded metric names, and scrubbed findings at one `(head_sha, base_sha)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetworkCache {
    pub breaches: Vec<String>,
    pub metrics: Vec<String>,
    pub findings: Vec<crate::har::HarFinding>,
}

/// Atomically record a `[network]` capture's rows, budget breaches (including empty), and scrubbed findings in one
/// SQLite transaction so an interrupted write can never leave partial `net-*` rows without their verdict or findings.
pub(crate) fn record_network_measurement(
    store: &Store,
    key: &NetworkBreachKey<'_>,
    rows: &[RowAt],
    breaches: &[String],
    findings: &[crate::har::HarFinding],
    actor: &str,
) -> Result<()> {
    let metrics: Vec<&str> = rows.iter().map(|r| r.row.metric.as_str()).collect();
    store.in_immediate_tx(|s| {
        for at in rows {
            record_row(s, key.repo, key.issue, at, actor)?;
        }
        s.append_event(
            key.repo,
            Some(key.issue),
            NETWORK_BREACH,
            actor,
            &json!({
                "job": key.job,
                "head_sha": key.head_sha,
                "base_sha": key.base_sha,
                "breaches": breaches,
                "metrics": metrics,
                "findings": findings,
            }),
        )?;
        Ok(())
    })
}

/// Stored complete `[network]` cache record for `key` (`None` if no complete breach record exists).
pub(crate) fn network_breaches_at(store: &Store, key: &NetworkBreachKey<'_>) -> Result<Option<NetworkCache>> {
    let latest = store
        .events_of_kinds(key.repo, &[NETWORK_BREACH])?
        .into_iter()
        .rev()
        .find(|e| {
            e.issue == Some(key.issue)
                && s(&e.data, "job") == key.job
                && s(&e.data, "head_sha") == key.head_sha
                && s(&e.data, "base_sha") == key.base_sha
        });
    let Some(ev) = latest else {
        return Ok(None);
    };
    let Some(breaches_arr) = ev.data.get("breaches").and_then(Value::as_array) else {
        return Ok(None);
    };
    let Some(metrics_arr) = ev.data.get("metrics").and_then(Value::as_array) else {
        return Ok(None);
    };
    let breaches: Option<Vec<String>> = breaches_arr
        .iter()
        .map(|v| v.as_str().map(ToString::to_string))
        .collect();
    let metrics: Option<Vec<String>> = metrics_arr
        .iter()
        .map(|v| v.as_str().map(ToString::to_string))
        .collect();
    let findings: Vec<crate::har::HarFinding> = match ev.data.get("findings") {
        Some(val) => match serde_json::from_value(val.clone()) {
            Ok(parsed) => parsed,
            Err(_) => return Ok(None),
        },
        None => Vec::new(),
    };
    match (breaches, metrics) {
        (Some(breaches), Some(metrics)) if !metrics.is_empty() => Ok(Some(NetworkCache {
            breaches,
            metrics,
            findings,
        })),
        _ => Ok(None),
    }
}

/// Record that the HAR findings identified by `dedupe_keys` were delivered (filed, deduped, or held locally)
/// for `(repo, issue, head_sha, base_sha)`.
pub(crate) fn record_network_findings_delivered(
    store: &Store,
    repo: &str,
    issue: u64,
    head_sha: &str,
    base_sha: &str,
    dedupe_keys: &[String],
    actor: &str,
) -> Result<()> {
    if dedupe_keys.is_empty() {
        return Ok(());
    }
    store.append_event(
        repo,
        Some(issue),
        NETWORK_FINDING_DELIVERED,
        actor,
        &json!({
            "head_sha": head_sha,
            "base_sha": base_sha,
            "dedupe_keys": dedupe_keys,
        }),
    )?;
    Ok(())
}

/// Dedupe keys of HAR findings already delivered for `(repo, issue, head_sha, base_sha)`.
pub(crate) fn delivered_network_findings_at(
    store: &Store,
    repo: &str,
    issue: u64,
    head_sha: &str,
    base_sha: &str,
) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for e in store.events_of_kinds(repo, &[NETWORK_FINDING_DELIVERED])? {
        if e.issue != Some(issue) || s(&e.data, "head_sha") != head_sha || s(&e.data, "base_sha") != base_sha {
            continue;
        }
        if let Some(arr) = e.data.get("dedupe_keys").and_then(Value::as_array) {
            for k in arr.iter().filter_map(Value::as_str) {
                out.insert(k.to_string());
            }
        }
    }
    Ok(out)
}

/// Record an idea `drover ratchet file` filed.
pub(crate) fn record_idea(
    store: &Store,
    repo: &str,
    job: &str,
    from: u64,
    issue: u64,
    title: &str,
    share: Share,
    actor: &str,
) -> Result<()> {
    store.append_event(
        repo,
        Some(issue),
        FILED,
        actor,
        &json!({"kind": "idea", "job": job, "from": from, "issue": issue, "title": title,
                "share": share.to_string()}),
    )?;
    Ok(())
}

/// Record a counterexample bug `drover ratchet file --kind counterexample` filed.
pub(crate) fn record_counterexample(
    store: &Store,
    repo: &str,
    job: &str,
    from: u64,
    issue: u64,
    title: &str,
    actor: &str,
) -> Result<()> {
    store.append_event(
        repo,
        Some(issue),
        FILED,
        actor,
        &json!({"kind": "counterexample", "job": job, "from": from, "issue": issue, "title": title}),
    )?;
    Ok(())
}

/// Record a feature removal proposal `drover ratchet file --kind removal` filed.
pub(crate) fn record_removal(
    store: &Store,
    repo: &str,
    job: &str,
    from: u64,
    issue: u64,
    title: &str,
    ask_id: &str,
    actor: &str,
) -> Result<()> {
    store.append_event(
        repo,
        Some(issue),
        FILED,
        actor,
        &json!({"kind": "removal", "job": job, "from": from, "issue": issue, "title": title, "ask_id": ask_id}),
    )?;
    Ok(())
}

/// Owner decision state for one `(repo, issue, law-list digest)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LawApproval {
    None,
    Approved,
    Rejected(String),
}

/// Record that `issue` at `head_sha` introduces or rewords `[law]` gates with `digest`.
pub(crate) fn record_law_change(
    store: &Store,
    repo: &str,
    issue: u64,
    head_sha: &str,
    digest: &str,
    ask_id: Option<&str>,
    actor: &str,
) -> Result<()> {
    store.append_event(
        repo,
        Some(issue),
        LAW_CHANGE,
        actor,
        &json!({"issue": issue, "head_sha": head_sha, "digest": digest, "ask_id": ask_id}),
    )?;
    Ok(())
}

/// Record the owner's approve/reject decision for `(repo, issue, digest)`.
pub(crate) fn record_law_decision(
    store: &Store,
    repo: &str,
    issue: u64,
    digest: &str,
    ask_id: &str,
    approved: bool,
    answer: &str,
    actor: &str,
) -> Result<()> {
    let decision = if approved { "approve" } else { "reject" };
    store.append_event(
        repo,
        Some(issue),
        LAW_DECISION,
        actor,
        &json!({"issue": issue, "digest": digest, "ask_id": ask_id, "decision": decision, "answer": answer}),
    )?;
    Ok(())
}

/// Latest owner decision for `(repo, issue, digest)`.
pub(crate) fn law_approval(store: &Store, repo: &str, issue: u64, digest: &str) -> Result<LawApproval> {
    let latest = store
        .events_of_kinds(repo, &[LAW_DECISION])?
        .into_iter()
        .rev()
        .find(|e| e.issue == Some(issue) && s(&e.data, "digest") == digest);
    Ok(match latest {
        Some(e) if s(&e.data, "decision") == "approve" => LawApproval::Approved,
        Some(e) => LawApproval::Rejected(s(&e.data, "answer").to_string()),
        None => LawApproval::None,
    })
}

/// Latest `[law]` list digest recorded for `(repo, issue, head_sha)`, if any.
pub(crate) fn latest_law_digest_at_head(
    store: &Store,
    repo: &str,
    issue: u64,
    head_sha: &str,
) -> Result<Option<String>> {
    Ok(store
        .events_of_kinds(repo, &[LAW_CHANGE])?
        .into_iter()
        .rev()
        .find(|e| e.issue == Some(issue) && s(&e.data, "head_sha") == head_sha)
        .map(|e| s(&e.data, "digest").to_string())
        .filter(|d| !d.is_empty()))
}

/// Open `law-list` owner ask ID for `(repo, issue, digest)`, if one is already waiting.
pub(crate) fn has_open_law_ask(store: &Store, repo: &str, issue: u64, digest: &str) -> Result<Option<String>> {
    Ok(store
        .list_asks(Some(repo), true)?
        .into_iter()
        .find(|a| {
            a.issue == Some(issue)
                && a.kind == super::invariants::LAW_ASK_KIND
                && super::invariants::extract_ask_digest(&a.question).as_deref() == Some(digest)
        })
        .map(|a| a.id))
}

fn event_marks_bug(e: &EventRecord) -> bool {
    let has_bug_label = e.data.get("labels").and_then(Value::as_array).is_some_and(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .any(|label| crate::rethink::BUG_LABELS.iter().any(|b| label.eq_ignore_ascii_case(b)))
    });
    let is_repro = e.data.get("repro").and_then(Value::as_bool) == Some(true)
        || e.data
            .get("playbook")
            .and_then(Value::as_str)
            .is_some_and(|p| p.eq_ignore_ascii_case("repro"));
    let is_counterexample = e.kind == FILED && s(&e.data, "kind") == "counterexample";
    has_bug_label || is_repro || is_counterexample
}

/// Pure projection of fixed bugs in `events`: issues that have a `"merged"` event and were queued `--repro`,
/// filed as a counterexample, or labelled `bug`/`repro` on any logged event.
pub(crate) fn fixed_bug_issues_in(events: &[EventRecord]) -> BTreeSet<u64> {
    let mut merged = BTreeSet::new();
    let mut bugs = BTreeSet::new();
    for e in events {
        let Some(issue) = e.issue else { continue };
        if e.kind == "merged" {
            merged.insert(issue);
        }
        if event_marks_bug(e) {
            bugs.insert(issue);
        }
    }
    merged.intersection(&bugs).copied().collect()
}

/// Merged issues on `repo` that were queued `--repro`, filed as a counterexample, or labelled `bug`/`repro`
/// in drover's event log (ADR S7).
pub(crate) fn fixed_bug_issues(store: &Store, repo: &str) -> Result<BTreeSet<u64>> {
    Ok(fixed_bug_issues_in(
        &store.events_of_kinds(repo, &["merged", "queued", FILED])?,
    ))
}

fn ideas_in(events: &[EventRecord]) -> Ideas {
    events
        .iter()
        .filter(|e| e.kind == FILED && s(&e.data, "kind") == "idea")
        .filter_map(|e| {
            let issue = e.data.get("issue").and_then(Value::as_u64)?;
            let share = Share::parse(s(&e.data, "share")).ok()?;
            Some((
                issue,
                Idea {
                    job: s(&e.data, "job").to_string(),
                    share,
                },
            ))
        })
        .collect()
}

/// The ideas filed on `repo`.
pub(crate) fn ideas(store: &Store, repo: &str) -> Result<Ideas> {
    Ok(ideas_in(&store.events_of_kinds(repo, &[FILED])?))
}

/// Whether issue `n` is an idea filed on a repo other than `repo`.
pub(crate) fn idea_elsewhere(store: &Store, repo: &str, n: u64) -> Result<bool> {
    Ok(store.events_of_kind_all_repos(FILED)?.iter().any(|e| {
        e.repo != repo && s(&e.data, "kind") == "idea" && e.data.get("issue").and_then(Value::as_u64) == Some(n)
    }))
}

/// Whether idea `n` is started: a lane ran for it, it merged, or a slice naming it merged.
pub(crate) fn started(store: &Store, repo: &str, n: u64) -> Result<bool> {
    let events = store.events_of_kinds(repo, &[SLICE, "merged", "spawn-impl", "spawn-fix", "spawn-architect"])?;
    Ok(events.iter().any(|e| {
        (e.kind == SLICE && e.data.get("idea").and_then(Value::as_u64) == Some(n))
            || (e.kind != SLICE && e.issue == Some(n))
    }))
}

/// A PR may improve on a regressed base while still missing the held value. Keep the original
/// anchor and attribution window in that case. Noise controls the slip warning only, so repeated
/// changes inside the band cannot accumulate into a weaker target.
fn leaves_drift(store: &Store, repo: &str, issue: u64, pr: u64, at: &RowAt, h: &Held, actor: &str) -> Result<bool> {
    let r = &at.row;
    if compare(h.value, r.head, 0.0, r.better) != Verdict::Worse {
        return Ok(false);
    }
    if !h.slipped && compare(h.value, r.head, r.band_pct, r.better) == Verdict::Worse {
        let mut prs = merged_prs_since(store, repo, h.at)?;
        if !prs.contains(&pr) {
            prs.push(pr);
        }
        store.append_event(
            repo,
            Some(issue),
            SLIPPED,
            actor,
            &json!({"job": r.job, "metric": r.metric, "held": h.value, "value": r.head,
                    "band_pct": r.band_pct, "sha": at.head_sha, "prs": prs}),
        )?;
    }
    Ok(true)
}

/// Move improved rows that meet the held target, seed a first measurement on this host and
/// record any linked idea slice. Returns the moved metrics.
pub(crate) fn on_merge(
    store: &Store,
    repo: &str,
    issue: u64,
    pr: u64,
    head_sha: &str,
    body: &str,
    actor: &str,
) -> Result<Vec<String>> {
    let mut moved = Vec::new();
    for at in rows_at(store, repo, issue, head_sha, None)? {
        if verdict(&at.row) != Verdict::Better {
            continue;
        }
        let r = &at.row;
        match held(store, repo, &r.job, &r.metric)? {
            Some(h) if h.host == at.host => {
                if leaves_drift(store, repo, issue, pr, &at, &h, actor)? {
                    continue;
                }
                store.append_event(
                    repo,
                    Some(issue),
                    MOVED,
                    actor,
                    &json!({"job": r.job, "metric": r.metric, "from": h.value, "to": r.head, "unit": r.unit,
                            "better": r.better, "sha": head_sha, "host": at.host, "pr": pr}),
                )?;
            }
            before => {
                let why = if before.is_some() { "host" } else { "first" };
                store.append_event(
                    repo,
                    Some(issue),
                    SEEDED,
                    actor,
                    &json!({"job": r.job, "metric": r.metric, "value": r.head, "unit": r.unit, "better": r.better,
                            "sha": head_sha, "host": at.host, "why": why}),
                )?;
            }
        }
        moved.push(r.metric.clone());
    }
    let ideas = ideas(store, repo)?;
    if let Ok(Some((idea, _))) = link::link(&link::parse(body), issue, &ideas, |_| false) {
        if idea != issue {
            store.append_event(
                repo,
                Some(issue),
                SLICE,
                actor,
                &json!({"idea": idea, "issue": issue, "pr": pr}),
            )?;
        }
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(value: f64) -> Measured {
        Measured {
            metric: "idle-pass-mem".into(),
            unit: "MB".into(),
            better: Better::Lower,
            value,
            band_pct: 3.0,
        }
    }

    #[test]
    fn weekly_runs_seed_then_hold_then_slip_and_reseed_on_another_host() -> Result<()> {
        let store = Store::open_memory()?;
        let steps = |v: f64, host: &str| -> Result<Step> {
            let out = record_run(&store, "demo", "speed-app", "abc", host, &[m(v)], "test")?;
            Ok(out.into_iter().next().map_or(Step::Hold, |(_, s, _)| s))
        };
        assert_eq!(steps(10.0, "mini")?, Step::Seed("first"));
        assert_eq!(steps(10.2, "mini")?, Step::Hold);
        // A better head does not move the held value: only a merge does.
        assert_eq!(steps(5.0, "mini")?, Step::Hold);
        assert_eq!(
            held(&store, "demo", "speed-app", "idle-pass-mem")?.map(|h| h.value),
            Some(10.0)
        );
        assert_eq!(steps(12.0, "mini")?, Step::Slip);
        assert_eq!(
            held(&store, "demo", "speed-app", "idle-pass-mem")?.map(|h| h.slipped),
            Some(true)
        );
        assert_eq!(steps(30.0, "studio")?, Step::Seed("host"));
        assert_eq!(
            held(&store, "demo", "speed-app", "idle-pass-mem")?.map(|h| h.value),
            Some(30.0)
        );
        Ok(())
    }

    fn improve_from_base(store: &Store, m: &Measured, base: f64, head: f64, host: &str) -> Result<Vec<String>> {
        let at = RowAt {
            row: Row {
                job: "speed-app".into(),
                metric: m.metric.clone(),
                unit: m.unit.clone(),
                better: m.better,
                base,
                head,
                band_pct: m.band_pct,
                runs: 5,
            },
            head_sha: "head".into(),
            base_sha: "base".into(),
            host: host.into(),
        };
        record_row(store, "demo", 5, &at, "test")?;
        on_merge(store, "demo", 5, 50, "head", "", "test")
    }

    #[test]
    fn a_partial_recovery_cannot_walk_the_held_value_backwards() -> Result<()> {
        use anyhow::Context;
        for (better, base, head, restored) in [(Better::Lower, 130.0, 120.0, 90.0), (Better::Higher, 70.0, 80.0, 110.0)]
        {
            let store = Store::open_memory()?;
            let metric = Measured { better, ..m(100.0) };
            let run = |value| {
                let sample = Measured {
                    value,
                    ..metric.clone()
                };
                record_run(&store, "demo", "speed-app", "abc", "mini", &[sample], "test")
            };
            run(100.0)?;
            store.append_event("demo", Some(4), "merged", "test", &json!({"pr": 40}))?;
            if better == Better::Higher {
                // The landing event may already be present when the merge hook runs.
                store.append_event("demo", Some(5), "merged", "test", &json!({"pr": 50}))?;
            }
            let current = || held(&store, "demo", "speed-app", &metric.metric);
            let seed = current()?.context("expected seed")?;
            assert_eq!(
                improve_from_base(&store, &metric, base, head, "mini")?,
                Vec::<String>::new()
            );
            assert_eq!(store.events_of_kinds("demo", &[MOVED])?, Vec::new());
            let slips = store.events_of_kinds("demo", &[SLIPPED])?;
            assert_eq!(slips.len(), 1);
            assert_eq!(slips.first().and_then(|e| e.data.get("prs")), Some(&json!([40, 50])));
            let drift = Held { slipped: true, ..seed };
            assert_eq!(current()?, Some(drift.clone()));
            assert_eq!(run(head)?.first().map(|(_, step, _)| step), Some(&Step::Slip));
            assert_eq!(
                improve_from_base(&store, &metric, base, head, "mini")?,
                Vec::<String>::new()
            );
            assert_eq!(store.events_of_kinds("demo", &[SLIPPED])?.len(), 2);
            assert_eq!(current()?, Some(drift));
            assert_eq!(
                improve_from_base(&store, &metric, head, restored, "mini")?,
                std::slice::from_ref(&metric.metric)
            );
            assert_eq!(current()?.map(|h| (h.value, h.slipped)), Some((restored, false)));
        }
        Ok(())
    }

    #[test]
    fn a_noisy_partial_recovery_does_not_compound_or_compare_across_hosts() -> Result<()> {
        let store = Store::open_memory()?;
        record_run(&store, "demo", "speed-app", "abc", "mini", &[m(100.0)], "test")?;
        let current = || held(&store, "demo", "speed-app", "idle-pass-mem");
        let before = current()?;
        assert_eq!(
            improve_from_base(&store, &m(100.0), 130.0, 101.0, "mini")?,
            Vec::<String>::new()
        );
        assert_eq!(current()?, before);
        assert_eq!(
            improve_from_base(&store, &m(100.0), 130.0, 120.0, "studio")?,
            ["idle-pass-mem"]
        );
        assert_eq!(current()?.map(|h| (h.host, h.value)), Some(("studio".into(), 120.0)));
        Ok(())
    }

    #[test]
    fn a_merge_moves_only_better_rows_and_records_idea_slices() -> Result<()> {
        let store = Store::open_memory()?;
        record_run(&store, "demo", "speed-app", "abc", "mini", &[m(10.0)], "test")?;
        record_idea(
            &store,
            "demo",
            "speed-app",
            1,
            9,
            "projections",
            Share::Times(40.0),
            "test",
        )?;
        let row = |metric: &str, base, head| RowAt {
            row: Row {
                job: "speed-app".into(),
                metric: metric.into(),
                unit: "MB".into(),
                better: Better::Lower,
                base,
                head,
                band_pct: 3.0,
                runs: 5,
            },
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            host: "mini".into(),
        };
        record_row(&store, "demo", 5, &row("idle-pass-mem", 10.0, 8.0), "test")?;
        record_row(&store, "demo", 5, &row("status-ms", 10.0, 10.1), "test")?;
        assert!(!started(&store, "demo", 9)?);
        let moved = on_merge(&store, "demo", 5, 50, "h1", "## Biggest idea\nIdea: #9\n", "test")?;
        assert_eq!(moved, ["idle-pass-mem"]);
        assert_eq!(
            held(&store, "demo", "speed-app", "idle-pass-mem")?.map(|h| h.value),
            Some(8.0)
        );
        assert_eq!(held(&store, "demo", "speed-app", "status-ms")?, None);
        assert!(started(&store, "demo", 9)?);
        Ok(())
    }

    #[test]
    fn job_skipped_logs_once_per_changed_reason() -> Result<()> {
        let store = Store::open_memory()?;
        assert!(record_skip(&store, "demo", "speed-app", "no recipe for rust", "t")?);
        assert!(!record_skip(&store, "demo", "speed-app", "no recipe for rust", "t")?);
        assert!(record_skip(&store, "demo", "shrink", "no recipe for rust", "t")?);
        assert!(record_skip(&store, "demo", "speed-app", "no recipe for rust, ts", "t")?);
        assert_eq!(
            skip_reason(&store, "demo", "speed-app")?.as_deref(),
            Some("no recipe for rust, ts")
        );
        Ok(())
    }
}
