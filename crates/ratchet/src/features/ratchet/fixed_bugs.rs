use super::store::FILED;
use crate::config::{labels::BUG_LABELS, RepoConfig};
use crate::db::{Store, StoreAccess};
use crate::host::RepoHost;
use crate::model::{events::BUNDLE_CLOSED_EVENT, EventRecord, HostIssue};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) const IMPORTED: &str = "bugs-imported";
const IMPORT_FAILED: &str = "bugs-import-failed";
const RETRY_SECS: i64 = 3_600;
const SAID_CHARS: usize = 300;

fn is_bug_label(label: &str) -> bool {
    BUG_LABELS.iter().any(|b| label.eq_ignore_ascii_case(b))
}

fn event_marks_bug(e: &EventRecord) -> bool {
    let text = |key| e.data.get(key).and_then(Value::as_str).unwrap_or("");
    let has_bug_label = e
        .data
        .get("labels")
        .and_then(Value::as_array)
        .is_some_and(|labels| labels.iter().filter_map(Value::as_str).any(is_bug_label));
    let is_repro =
        e.data.get("repro").and_then(Value::as_bool) == Some(true) || text("playbook").eq_ignore_ascii_case("repro");
    let is_counterexample = e.kind == FILED && text("kind") == "counterexample";
    has_bug_label || is_repro || is_counterexample
}

fn merged_bugs(events: &[EventRecord]) -> BTreeSet<u64> {
    let mut merged = BTreeSet::new();
    let mut bugs = BTreeSet::new();
    for e in events {
        let Some(issue) = e.issue else { continue };
        if e.kind == "merged" || e.kind == BUNDLE_CLOSED_EVENT {
            merged.insert(issue);
        }
        if event_marks_bug(e) {
            bugs.insert(issue);
        }
    }
    merged.intersection(&bugs).copied().collect()
}

fn first_import(events: &[EventRecord]) -> BTreeSet<u64> {
    let first = events.iter().find(|e| e.kind == IMPORTED);
    let issues = first.and_then(|e| e.data.get("issues")).and_then(Value::as_array);
    issues.map_or_default(|listed| listed.iter().filter_map(Value::as_u64).collect())
}

/// The fixed bugs of `repo`: the bug issues Drover merged, and those the host had closed before (`import_closed`).
pub fn fixed_bug_issues(store: &Store, repo: &str) -> Result<BTreeSet<u64>> {
    let events = store.events_of_kinds(repo, &["merged", BUNDLE_CLOSED_EVENT, "queued", FILED, IMPORTED])?;
    let mut fixed = merged_bugs(&events);
    fixed.extend(first_import(&events));
    Ok(fixed)
}

fn closed_bugs(issues: &[HostIssue]) -> BTreeSet<u64> {
    issues
        .iter()
        .filter(|i| i.state.eq_ignore_ascii_case("closed") && i.labels.iter().any(|l| is_bug_label(l)))
        .map(|i| i.number)
        .collect()
}

fn import_is_due(store: &Store, repo: &str) -> Result<bool> {
    let now = Store::now_ts();
    let tried = store.events_of_kinds(repo, &[IMPORTED, IMPORT_FAILED])?;
    Ok(tried
        .iter()
        .all(|e| e.kind == IMPORT_FAILED && now.saturating_sub(e.ts) >= RETRY_SECS))
}

/// Save once which bug issues the host of `repo` lists as closed. The first answer stays; without one it asks again after an hour.
pub fn import_closed(
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    repo: &str,
    cfg: &RepoConfig,
    actor: &str,
) -> Result<()> {
    if !store.with(|s| import_is_due(s, repo))? {
        return Ok(());
    }
    let (kind, data) = match host.list_all_issues() {
        Ok(issues) => (IMPORTED, json!({ "issues": closed_bugs(&issues) })),
        Err(err) => {
            let said: String = cfg.scrub(&format!("{err:#}")).chars().take(SAID_CHARS).collect();
            (IMPORT_FAILED, json!({ "error": said }))
        }
    };
    store.with(|s| {
        s.in_immediate_tx(|s| {
            if import_is_due(s, repo)? {
                s.append_event(repo, None, kind, actor, &data)?;
            }
            Ok(())
        })
    })
}

#[cfg(test)]
mod tests;
