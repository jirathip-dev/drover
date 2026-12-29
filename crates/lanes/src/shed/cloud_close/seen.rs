use super::{at_limit, turn_ended, AtLimit};
use crate::shed::turn::{last_reply, ENDED, NO_END};
use anyhow::{Context, Result};
use serde::Serialize;
use shed_client::proto::flow::Life;
use shed_client::proto::{ErrorCode, EventKind, SessionsLsParams, TerminalInfo};
use shed_client::{Calls, Shed};
use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, UNIX_EPOCH};

const NO_RESPONSE: &str = "no response";
const OPEN: [&str; 2] = ["in_progress", "pending"];
const NOT_TOLD: &str = "not told by Shed";
pub(in crate::shed) const ASK_WAIT: Duration = Duration::from_secs(10);
const LAST_STEPS: usize = 12;
const UNKNOWN: &str = "unknown";
const SAID: &str = "said";
const TURN_ENDED: &str = "turn ended";
const STOPS: [&str; 7] = [
    ENDED,
    "auth_error",
    "cancelled",
    "max_tokens",
    "max_turn_requests",
    "rate_limited",
    "refusal",
];
const TOOLS: [&str; 10] = [
    "delete",
    "edit",
    "execute",
    "fetch",
    "move",
    "other",
    "read",
    "search",
    "switch_mode",
    "think",
];
const PROGRESS: [&str; 4] = ["completed", "failed", "in_progress", "pending"];
const REPORTED: [&str; 8] = [
    "blocked",
    "done",
    "error",
    "hibernated",
    "rate-limited",
    "running",
    "waiting-approval",
    "working",
];
const NOTES: [&str; 26] = [
    "agent ended",
    "authentication",
    "broken pipe",
    "connection closed",
    "connection refused",
    "connection reset",
    "did not answer within",
    "had uncommitted changes",
    "internal error",
    "its work is lost",
    "kept at refs/shed-cloud",
    "killed",
    NO_RESPONSE,
    "no space left",
    "out of memory",
    "overloaded",
    "permission denied",
    "prompt is too long",
    "rate limit",
    "reached its ttl",
    "reached ttl_mins",
    "sign in",
    "stays up until its ttl",
    "timed out",
    "usage limit",
    "vanished before its last copy",
];

/// What Drover saw of a cloud lane that had not ended by itself. Every text is one of Drover's own, never one of the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Seen {
    pub why: String,
    exit: Option<i32>,
    state: Life,
    reported: Option<&'static str>,
    note: Vec<&'static str>,
    no_response: bool,
    last_heard: &'static str,
    transcript_grew: Option<u64>,
    open_calls: Vec<&'static str>,
    commands: &'static str,
    last: Vec<String>,
}

#[derive(Debug)]
struct Step<'a> {
    call: &'a str,
    what: &'static str,
    how: &'static str,
}

fn known(list: &[&'static str], text: &str) -> &'static str {
    list.iter().copied().find(|own| *own == text).unwrap_or(UNKNOWN)
}

pub(in crate::shed) fn look(client: Shed, name: &str, wait: Duration) -> Result<Option<Seen>> {
    let (tell, told) = mpsc::channel();
    let (client, name) = (client.timeout(Some(wait * 2)), name.to_string());
    std::thread::Builder::new().spawn(move || drop(tell.send(ask(&client, &name))))?;
    told.recv_timeout(wait).context("Shed does not answer in time")?
}

fn ask(client: &Shed, name: &str) -> Result<Option<Seen>> {
    let term = match client.get(name) {
        Err(e) if e.is(ErrorCode::NoSuchTerminal) => return Ok(None),
        term => term?,
    };
    let events = super::events(client, name)?;
    if !at_limit(&term) && turn_ended(client, &term, &events)? {
        return Ok(None);
    }
    let grew = transcript_grew(client, &term);
    Ok(Some(Seen::of(&term, grew, &events)))
}

fn transcript_grew(client: &Shed, term: &TerminalInfo) -> Option<u64> {
    let session = term.session.as_ref()?;
    let agent = term.acp.clone();
    let kept = client.sessions_ls(&SessionsLsParams {
        agent,
        ..SessionsLsParams::default()
    });
    let record = kept.ok()?.into_iter().find(|record| record.id == session.id)?;
    let grew = std::fs::metadata(record.transcript?).ok()?.modified().ok()?;
    Some(grew.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

impl Seen {
    fn of(term: &TerminalInfo, transcript_grew: Option<u64>, events: &[EventKind]) -> Self {
        let reported = term.reported.as_ref().map(|r| known(&REPORTED, &r.state));
        let failed = term
            .reported
            .as_ref()
            .filter(|_| matches!(reported, Some("error" | "rate-limited")));
        let note = failed.and_then(|r| r.note.as_deref()).map_or_default(str::to_lowercase);
        let no_response = reported == Some("error") && note.split("; ").next() == Some(NO_RESPONSE);
        Self {
            why: match (last_reply(events), term.exit) {
                _ if at_limit(term) => AtLimit.to_string(),
                (Some((_, ENDED)), _) => AtLimit.to_string(),
                (Some((_, stop)), _) => format!("the turn stopped early: {}", known(&STOPS, stop)),
                (None, _) if no_response => "the turn ended with no response from the agent".into(),
                (None, Some(code)) => {
                    format!("the lane's process ended with exit code {code}, and the transcript does not show the end of the last turn")
                }
                (None, None) => NO_END.into(),
            },
            exit: term.exit,
            state: term.flow.state,
            reported,
            note: phrases(&note),
            no_response,
            last_heard: NOT_TOLD,
            transcript_grew,
            open_calls: open_calls(events),
            commands: NOT_TOLD,
            last: last_steps(events),
        }
    }
}

fn phrases(note: &str) -> Vec<&'static str> {
    let found: Vec<_> = NOTES.into_iter().filter(|own| note.contains(own)).collect();
    if found.is_empty() && !note.trim().is_empty() {
        return vec![UNKNOWN];
    }
    found
}

fn open_calls(events: &[EventKind]) -> Vec<&'static str> {
    let turn = events.iter().rposition(|event| matches!(event, EventKind::Turn { .. }));
    let mut calls: Vec<Step<'_>> = Vec::new();
    let mut seen = HashMap::new();
    for event in events.iter().skip(turn.unwrap_or(0)) {
        let EventKind::ToolCall { id, status, kind, .. } = event else {
            continue;
        };
        let (what, how) = (
            kind.as_deref().map(|kind| known(&TOOLS, kind)),
            known(&PROGRESS, status),
        );
        let earlier = seen.get(id.as_str()).filter(|_| !id.is_empty());
        if let Some(call) = earlier.and_then(|at: &usize| calls.get_mut(*at)) {
            call.what = what.unwrap_or(call.what);
            if OPEN.contains(&call.how) {
                call.how = how;
            }
            continue;
        }
        seen.insert(id.as_str(), calls.len());
        calls.push(Step {
            call: id,
            what: what.unwrap_or(UNKNOWN),
            how,
        });
    }
    let open = calls.iter().rev().filter(|call| OPEN.contains(&call.how));
    open.map(|call| call.what).take(LAST_STEPS).collect()
}

fn last_steps(events: &[EventKind]) -> Vec<String> {
    let mut steps: Vec<Step<'_>> = Vec::new();
    for event in events.iter().rev() {
        let (call, what, how) = match event {
            EventKind::Text { .. } if steps.last().is_some_and(|step| step.what == SAID) => continue,
            EventKind::Text { .. } => ("", SAID, ""),
            EventKind::ToolCall { id, status, kind, .. } => {
                let what = kind.as_deref().map_or(UNKNOWN, |kind| known(&TOOLS, kind));
                (id.as_str(), what, known(&PROGRESS, status))
            }
            EventKind::Reply { stop_reason, .. } => ("", TURN_ENDED, known(&STOPS, stop_reason)),
            EventKind::Turn { .. } if steps.len() == LAST_STEPS => break,
            EventKind::Turn { .. } => {
                for step in &mut steps {
                    step.call = "";
                }
                continue;
            }
            _ => continue,
        };
        let later = steps.iter_mut().find(|step| !call.is_empty() && step.call == call);
        if let Some(step) = later {
            if step.what == UNKNOWN {
                step.what = what;
            }
            if OPEN.contains(&step.how) && !OPEN.contains(&how) {
                step.how = how;
            }
            continue;
        }
        if steps.len() < LAST_STEPS {
            steps.push(Step { call, what, how });
        }
    }
    let shown = steps.iter().rev().map(|step| format!("{} {}", step.what, step.how));
    shown.map(|step| step.trim_end().to_string()).collect()
}

#[cfg(test)]
mod tests;
