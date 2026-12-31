use super::DriveReport;
use crate::db::StoreAccess;
use crate::host::RepoHost;
use crate::model::QueueEntry;
use crate::records::part::PrText;
use anyhow::Result;
use serde_json::json;

/// True when the PR body says the PR does only part of `issue`. A bundle issue never counts: its issues settle one by one.
pub fn only_part(store: StoreAccess<'_>, repo: &str, issue: u64, text: PrText<'_>) -> Result<bool> {
    Ok(text.does_part_of(issue) && store.with(|s| s.bundle_members(repo, issue))?.is_empty())
}

/// Adds `part: true` to the data of a `merged` event when the PR did only part of its issue.
pub fn mark_part(data: &mut serde_json::Value, part: bool) {
    if let Some(fields) = data.as_object_mut().filter(|_| part) {
        fields.insert("part".to_string(), json!(true));
    }
}

pub(super) fn left_open_text(issue: u64, pr: u64) -> String {
    format!(
        "PR #{pr} says that it does only part of this issue, so Drover does not close the issue. The rest is still to do \
         and is not queued by itself. File it as a new issue, or queue this one again with \
         `drover queue rm <repo> {issue}` and then `drover queue add <repo> {issue}`."
    )
}

pub(super) fn part_howto(issue: u64, bundle_note: &str) -> String {
    if !bundle_note.is_empty() {
        return String::new();
    }
    format!(
        "\nIf your PR does only part of the issue, write `Refs #{issue}` in the PR body in place of `Fixes #{issue}` and \
         say what is left: the merge then leaves the issue open. With `Fixes #{issue}`, or with neither line, the merge \
         closes it."
    )
}

/// Ends an issue whose PR has merged: closes it, or with `part` leaves it open and comments that the rest is to do.
pub fn settle_issue(
    host: &dyn RepoHost,
    store: StoreAccess<'_>,
    actor: &str,
    entry: &QueueEntry,
    (pr, part): (u64, bool),
    report: &mut DriveReport,
) -> Result<()> {
    if !part {
        return close_issue_best_effort(host, store, actor, entry, report);
    }
    let (repo, issue) = (&entry.repo, entry.issue);
    let told = host.comment_issue(issue, &left_open_text(issue, pr));
    let note = told.err().map_or_else(String::new, |e| format!(" (no comment: {e:#})"));
    report.actions.push(format!(
        "{repo}#{issue}: left open, PR #{pr} does only part of it{note}"
    ));
    Ok(())
}

pub(crate) fn close_issue_best_effort(
    host: &dyn RepoHost,
    store: StoreAccess<'_>,
    actor: &str,
    entry: &QueueEntry,
    report: &mut DriveReport,
) -> Result<()> {
    if let Err(e) = host.close_issue(entry.issue) {
        store.with(|s| {
            s.append_event(
                &entry.repo,
                Some(entry.issue),
                "close-issue-failed",
                actor,
                &json!({"error": e.to_string()}),
            )
        })?;
        report.actions.push(format!(
            "{}#{}: closing the issue on the host failed: {e}",
            entry.repo, entry.issue
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
