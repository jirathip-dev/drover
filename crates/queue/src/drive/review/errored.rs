use super::markdown::with_closed_fence;
use super::progress::is_progress;
use super::{event_text, final_review, last_verdict, parse_review_verdict, reviewed_at, shorten};
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::drive::{retry_ask, DriveReport};
use crate::host::RepoHost;
use crate::model::{AskRecord, LaneInfo, QueueEntry};
use crate::shed::Unfinished;
use anyhow::Result;
use serde_json::json;

const ERRORED_NOTE: &str = "errored_review";
const REASON_MAX_CHARS: usize = 300;

pub(super) fn reason(lane: &LaneInfo, transcript: Option<String>, cfg: &RepoConfig) -> Option<String> {
    let why = cfg.scrub(&lane.turn_failure().map(Into::into).or(transcript)?);
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(shorten(&why, REASON_MAX_CHARS))
}

pub(super) fn unfinished_turn(messages: &[String], turn: Option<Unfinished>) -> Option<String> {
    let turn = turn?;
    let has_verdict = last_verdict(messages).map_or(messages.is_empty(), |(at, ..)| at < turn.messages);
    (turn.is_last || has_verdict).then_some(turn.why)
}

pub(super) fn unfinished_review(messages: &[String]) -> Option<String> {
    let failed = final_review(messages).filter(|review| parse_review_verdict(review) == Some("FAIL"));
    let all = || {
        let said = messages.iter().filter(|m| !is_progress(m));
        let said: Vec<String> = said.map(|m| with_closed_fence(m.trim_end())).collect();
        (!said.is_empty()).then(|| said.join("\n\n"))
    };
    failed.or_else(all)
}

pub(super) fn with_note(findings: &str, error: Option<&str>) -> String {
    match error {
        Some(why) if !findings.is_empty() => format!(
            "_drover: the reviewer's turn ended with an error, so findings may be missing: {why}_\n\n{findings}"
        ),
        _ => findings.to_string(),
    }
}

pub(super) fn forget(entry: &mut QueueEntry) {
    entry.workflow.notes.remove(ERRORED_NOTE);
}

#[allow(
    clippy::too_many_arguments,
    reason = "harvest helper updates store, host comments, entry and report"
)]
pub(super) fn harvest(
    host: &dyn RepoHost,
    store: StoreAccess<'_>,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    (out, why): (&str, &str),
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let stage = entry.stage.as_str();
    let issue = format!("{}#{}", entry.repo, entry.issue);
    let turn = format!("{stage}@{}", entry.head_sha.as_deref().unwrap_or_default());
    let is_second = !entry.has_claim() && entry.workflow.notes.get(ERRORED_NOTE) == Some(&turn);
    let next = if entry.has_claim() {
        "the issue is claimed, so Drover does not run it again"
    } else if is_second {
        "this is the second time, so Drover asks the owner"
    } else {
        "Drover runs it again"
    };
    let posted = if out.trim().is_empty() {
        Ok(())
    } else {
        host.comment_issue_in_parts(
            entry.issue,
            &format!(
                "### {stage} ended with an error{}\n\nIt does not count as a {stage}: {next}. The error: {why}\n\nThis is \
                 what the reviewer wrote before it.\n\n{}",
                reviewed_at(entry),
                out.trim_end()
            ),
        )
    };
    let comment_error = posted.err().map(|e| format!("{e:#}"));
    if let Some(err) = &comment_error {
        report.actions.push(format!(
            "{issue}: posting the unfinished {stage} on the issue failed: {err}"
        ));
    }
    let event = (
        "lane-ended",
        json!({"lane": lane_name, "stage": stage, "note": "the turn ended with an error", "error": why, "head_sha": entry.head_sha, "tail": event_text(out), "comment_error": comment_error, "round": entry.round}),
    );
    if is_second {
        forget(entry);
        let question =
            format!("{issue} {stage} lane `{lane_name}` ended with an error twice ({why}) — how should we proceed?");
        if let Some(ask) = retry_ask::open(store, actor, entry, lane_name, &question, event, opened_asks)? {
            report.actions.push(format!(
                "{issue}: the {stage} ended with an error twice ({why}), escalated ask {}",
                ask.id
            ));
        }
        return Ok(());
    }
    if !entry.has_claim() {
        entry.workflow.notes.insert(ERRORED_NOTE.into(), turn);
    }
    store.with(|s| s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[event], actor))?;
    report
        .actions
        .push(format!("{issue}: the {stage} ended with an error ({why}); {next}"));
    Ok(())
}
