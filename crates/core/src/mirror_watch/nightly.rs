use super::{github_slug, watched_branches, GhRun, WatchedBranch, RED};
use crate::config::RepoConfig;
use crate::model::EventRecord;
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(crate) const RUN: &str = "mirror-nightly-run";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteNightly {
    pub(crate) run_at: i64,
    pub(crate) status: &'static str,
    pub(crate) summary: String,
}

fn text<'e>(data: &'e Value, key: &str) -> Option<&'e str> {
    data.get(key).and_then(Value::as_str)
}

fn number(data: &Value, key: &str) -> Option<u64> {
    data.get(key).and_then(Value::as_u64)
}

pub(super) fn recorded(events: &[EventRecord], slug: &str, branch: &str, run: &GhRun) -> bool {
    events.iter().any(|e| {
        e.kind == RUN
            && text(&e.data, "mirror") == Some(slug)
            && text(&e.data, "branch") == Some(branch)
            && number(&e.data, "run_id") == Some(run.database_id)
            && number(&e.data, "attempt") == Some(run.attempt.max(1))
    })
}

pub(super) fn event_data(slug: &str, watched: &WatchedBranch, run: &GhRun) -> Value {
    json!({
        "mirror": slug, "workflow": run.workflow_name, "branch": watched.tested, "listed_branch": watched.listed,
        "run_id": run.database_id, "attempt": run.attempt.max(1), "conclusion": run.conclusion, "url": run.url,
        watched.sha_key(): run.head_sha,
        "run_at": crate::host::parse_rfc3339(&run.updated_at),
    })
}

pub(crate) fn latest(rcfg: &RepoConfig, events: &[&EventRecord]) -> Option<RemoteNightly> {
    let watched: BTreeSet<(String, String, String)> = rcfg
        .mirror
        .iter()
        .filter(|m| m.active_watches(rcfg.local_nightly).contains(&"nightly"))
        .filter_map(|m| Some((github_slug(&m.remote_url)?, m)))
        .flat_map(|(slug, m)| {
            watched_branches(rcfg, m, "nightly")
                .into_iter()
                .map(move |w| (slug.clone(), w.tested, w.listed))
        })
        .collect();
    events
        .iter()
        .filter(|e| e.kind == RUN)
        .filter_map(|e| {
            let (slug, branch) = (text(&e.data, "mirror")?, text(&e.data, "branch")?);
            let listed = text(&e.data, "listed_branch").unwrap_or(branch);
            if !watched.contains(&(slug.to_string(), branch.to_string(), listed.to_string())) {
                return None;
            }
            let run_id = number(&e.data, "run_id")?;
            let conclusion = text(&e.data, "conclusion")?;
            let run_at = e.data.get("run_at").and_then(Value::as_i64).unwrap_or(e.ts);
            let found = RemoteNightly {
                run_at,
                status: if RED.contains(&conclusion) { "failed" } else { "ok" },
                summary: format!("{slug} run {run_id}: {conclusion} on {branch}"),
            };
            Some(((run_at, run_id, e.seq), found))
        })
        .max_by_key(|(order, _)| *order)
        .map(|(_, found)| found)
}
