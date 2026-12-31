pub(super) mod seen;

use super::turn::{last_reply, ENDED};
use crate::db::Store;
use anyhow::{bail, Error, Result};
use shed_client::proto::{CloudPlace, ErrorCode, EventKind, ReadParams, TerminalInfo};
use shed_client::{Calls, Shed};
use std::time::Duration;

pub use seen::Seen;

const TOLD: [&str; 2] = ["cloud: ", "cloud sync: "];
const NOT_COPIED: &str = "stays up until its TTL";
const INCOMPLETE: [&str; 4] = [
    "refs/shed-cloud/",
    "vanished before its last copy",
    "its work is lost",
    "reached ttl_mins and was deleted",
];
const COPIED: [&str; 3] = [
    "had uncommitted changes, which are lost",
    "after deletion",
    "may still be creating",
];
const LIMITED: &str = "rate-limited";
const SWEEP_GRACE: Duration = Duration::from_mins(5);

/// How a lane closed. A lane on this host leaves the default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Closed {
    /// What Shed said about the VM of a cloud lane, if anything went wrong.
    pub note: Option<String>,
    /// The branch may lack commits of the lane, and closing it again changes nothing.
    pub partial: bool,
    /// The agent of a cloud lane was cut off, so the commits that came back are not a finished result.
    pub unfinished: bool,
    /// Shed no longer had the lane, so nothing is known about its commits.
    pub gone: bool,
    /// What the lane left on this host.
    pub left: super::Left,
}

/// A lane that failed to start is still in Shed: closing it failed too, for this reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StillOpen(pub String);

impl std::fmt::Display for StillOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the lane could not be closed either ({})", self.0)
    }
}

/// Shed gave no clear answer to a start, so the lane may be running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MayRun;

impl std::fmt::Display for MayRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shed gave no clear answer, so the lane may be running")
    }
}

pub(super) fn unclear(err: Error) -> Error {
    if super::may_have_started(&err) {
        err.context(MayRun)
    } else {
        err
    }
}

pub(super) fn after_failed_start(err: Error, closed: Result<Closed>) -> Error {
    match closed {
        Ok(_) => err,
        Err(why) => err.context(StillOpen(format!("{why:#}"))),
    }
}

#[derive(Debug)]
pub(crate) struct AtLimit;

impl std::fmt::Display for AtLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the agent was at its usage limit")
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Copy {
    Whole,
    Pending,
    Incomplete,
}

pub(super) fn on_cloud(t: &TerminalInfo) -> bool {
    t.cloud.as_ref().is_some_and(|c| c.place == CloudPlace::Cloud)
}

pub(super) fn told(term: &TerminalInfo) -> Option<&str> {
    let note = term.reported.as_ref()?.note.as_deref()?;
    let starts = TOLD.iter().flat_map(|mark| note.match_indices(mark));
    let own = starts.filter(|(at, _)| note.get(..*at).is_some_and(|b| b.is_empty() || b.ends_with("; ")));
    let at = own.map(|(at, _)| at).min()?;
    note.get(at..)
}

fn judge(note: &str) -> Copy {
    let says = |marks: &[&str]| marks.iter().any(|m| note.contains(m));
    if note.contains(NOT_COPIED) {
        Copy::Pending
    } else if says(&INCOMPLETE) {
        Copy::Incomplete
    } else if says(&COPIED) {
        Copy::Whole
    } else {
        Copy::Pending
    }
}

fn past_ttl(term: &TerminalInfo, ttl: Duration, now: i64) -> bool {
    let limit = ttl.saturating_add(SWEEP_GRACE).as_secs();
    let now = u64::try_from(now).unwrap_or(0);
    term.flow.since > 0 && now.saturating_sub(term.flow.since) >= limit
}

pub(super) fn at_limit(term: &TerminalInfo) -> bool {
    term.reported.as_ref().is_some_and(|r| r.state == LIMITED)
}

fn events(client: &Shed, name: &str) -> Result<Vec<EventKind>> {
    let read = client.read(&ReadParams {
        name: name.to_string(),
        events: true,
        ..ReadParams::default()
    })?;
    Ok(read.events.into_iter().map(|logged| logged.kind).collect())
}

fn turn_ended(client: &Shed, term: &TerminalInfo, events: &[EventKind]) -> Result<bool> {
    let Some((reply, ENDED)) = last_reply(events) else {
        return Ok(false);
    };
    let agent = term.acp.as_deref().unwrap_or_default();
    Ok(client.matched(agent, reply)?.limit.is_none())
}

pub(super) fn close(client: &Shed, name: &str, ttl: Duration) -> Result<Closed> {
    let term = match client.kill(name) {
        Err(e) if e.is(ErrorCode::NoSuchTerminal) => {
            return Ok(Closed {
                gone: true,
                ..Closed::default()
            })
        }
        killed => killed?,
    };
    let cloud = on_cloud(&term);
    let mut closed = match told(&term).filter(|_| cloud) {
        None => Closed::default(),
        Some(note) => {
            let copy = judge(note);
            let late = copy == Copy::Pending && past_ttl(&term, ttl, Store::now_ts());
            if copy == Copy::Pending && !late {
                bail!("Shed has not confirmed that the commits came back: {note}");
            }
            let unconfirmed = if late {
                "not confirmed within the VM's lifetime: "
            } else {
                ""
            };
            Closed {
                note: Some(format!("{unconfirmed}{note}")),
                partial: copy != Copy::Whole,
                ..Closed::default()
            }
        }
    };
    closed.unfinished = cloud && !turn_ended(client, &term, &events(client, &term.name)?)?;
    match client.rm(name) {
        Err(e) if !e.is(ErrorCode::NoSuchTerminal) => Err(e.into()),
        _ => Ok(closed),
    }
}

#[cfg(test)]
mod tests;
