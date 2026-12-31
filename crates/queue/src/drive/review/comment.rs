use super::reviewed_at;
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::drive::DriveReport;
use crate::host::RepoHost;
use crate::model::{AskRecord, QueueEntry};
use crate::tracker_text::{clean_finding, Origin};
use anyhow::Result;
use serde_json::json;

const COMMENT_FAILED: &str = "review-comment-failed";

pub(super) fn comment_on_saved(
    host: &dyn RepoHost,
    store: StoreAccess<'_>,
    actor: &str,
    entry: &QueueEntry,
    cfg: &RepoConfig,
    (stage, what): (&str, &str),
    (heading, findings): (&str, &str),
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let known_as = format!("{stage} findings{}", reviewed_at(entry));
    let origin = Origin {
        repo: &entry.repo,
        issue: Some(entry.issue),
        what: &known_as,
        actor,
    };
    let posted = origin.post(store, findings, clean_finding(cfg, findings))?;
    if let Some(ask) = origin.ask(store, &posted, opened_asks)? {
        report.actions.push(format!(
            "{}#{}: kept the {stage} findings off the tracker, ask {ask}",
            entry.repo, entry.issue
        ));
    }
    let text = format!("{heading}\n\n{}", posted.text);
    let Err(err) = host.comment_issue_in_parts(entry.issue, &text) else {
        return Ok(());
    };
    let why = format!("{err:#}");
    report.actions.push(format!(
        "{}#{}: {what} on the issue failed: {why}",
        entry.repo, entry.issue
    ));
    let data = json!({"stage": stage, "head_sha": entry.head_sha, "comment_error": why});
    store.with(|s| s.append_event(&entry.repo, Some(entry.issue), COMMENT_FAILED, actor, &data))?;
    Ok(())
}
