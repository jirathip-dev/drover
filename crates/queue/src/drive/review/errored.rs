use super::markdown::with_closed_fence;
use super::progress::is_progress;
use super::{
    comment_on_saved, final_review, last_verdict, not_saved, parse_review_verdict, reviewed_at, safe_event_text,
    shorten, SECRET_TAIL,
};
use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::drive::{retry_ask, DriveReport};
use crate::host::RepoHost;
use crate::model::{AskRecord, LaneInfo, QueueEntry};
use crate::shed::Unfinished;
use crate::tracker_text::without_secrets;
use anyhow::Result;
use serde_json::{json, Value};

const ERRORED_NOTE: &str = "errored_review";
const REASON_MAX_CHARS: usize = 300;

pub(super) fn reason(lane: &LaneInfo, transcript: Option<String>, cfg: &RepoConfig) -> Option<String> {
    let why: String = lane.turn_failure().map(Into::into).or(transcript)?;
    let why = without_secrets(&why).map_or_else(|| SECRET_TAIL.into(), |w| cfg.scrub(&w.text));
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

fn next_step(entry: &QueueEntry, turn: &str) -> (bool, &'static str) {
    if entry.has_claim() {
        (false, "the issue is claimed, so Drover does not run it again")
    } else if entry.workflow.notes.get(ERRORED_NOTE).is_some_and(|t| t == turn) {
        (true, "this is the second time, so Drover asks the owner")
    } else {
        (false, "Drover runs it again")
    }
}

fn save_end(
    s: &Store,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    (why, turn): (&str, &str),
    event: (&str, Value),
    opened_asks: &mut Vec<AskRecord>,
) -> Result<(&'static str, Option<String>)> {
    let stage = entry.stage.as_str();
    let (is_second, next) = next_step(entry, turn);
    if !is_second {
        if !entry.has_claim() {
            entry.workflow.notes.insert(ERRORED_NOTE.into(), turn.into());
        }
        s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[event], actor)?;
        return Ok((next, Some(format!("the {stage} ended with an error ({why}); {next}"))));
    }
    forget(entry);
    let question = format!(
        "{}#{} {stage} lane `{lane_name}` ended with an error twice ({why}) — how should we proceed?",
        entry.repo, entry.issue
    );
    let store = StoreAccess::Direct(s);
    let ask = retry_ask::open(store, actor, entry, lane_name, &question, event, opened_asks)?;
    let done = ask.map(|ask| {
        format!(
            "the {stage} ended with an error twice ({why}), escalated ask {}",
            ask.id
        )
    });
    Ok((next, done))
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
    cfg: &RepoConfig,
    (out, why): (&str, &str),
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<bool> {
    let stage = entry.stage.as_str();
    let issue = format!("{}#{}", entry.repo, entry.issue);
    let turn = format!("{stage}@{}", entry.head_sha.as_deref().unwrap_or_default());
    let event = (
        "lane-ended",
        json!({"lane": lane_name, "stage": stage, "note": "the turn ended with an error", "error": why, "head_sha": entry.head_sha, "tail": safe_event_text(cfg, out), "round": entry.round}),
    );
    let saved = store.with(|s| {
        s.queue_end_lane(entry, lane_name, |s, entry| {
            save_end(s, actor, entry, lane_name, (why, &turn), event, opened_asks)
        })
    })?;
    let Some((next, done)) = saved else {
        report.actions.push(not_saved(entry, stage, lane_name));
        return Ok(false);
    };
    report.actions.extend(done.map(|done| format!("{issue}: {done}")));
    if out.trim().is_empty() {
        return Ok(true);
    }
    let heading = format!(
        "### {stage} ended with an error{}\n\nIt does not count as a {stage}: {next}. The error: {why}\n\nThis is what \
         the reviewer wrote before it.",
        reviewed_at(entry)
    );
    let what = format!("posting the unfinished {stage}");
    let said = (heading.as_str(), out.trim_end());
    comment_on_saved(
        host,
        store,
        actor,
        entry,
        cfg,
        (stage, &what),
        said,
        report,
        opened_asks,
    )?;
    Ok(true)
}
