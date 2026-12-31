use super::background::Processes;
use super::cloud_close::{self, on_cloud, Closed};
use super::lane_tmp::Claim;
use super::{paused_candidate, LaneRunner, ShedRunner, SpawnSpec, CLOUD_WAIT};
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::model::LaneInfo;
use crate::process::run_capture;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use shed_client::proto::{ErrorCode, TerminalInfo};
use shed_client::{Calls, Shed};
use std::process::Command;
use std::time::{Duration, SystemTime};

const PS_TIMEOUT: Duration = Duration::from_secs(5);
const UNKNOWN: &str = "unknown, the processes could not be read";

/// What a lane leaves on this host when Drover stops or closes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Left {
    /// The Unix time until which its temporary directory stays, unless disk space runs short.
    pub folder_until: Option<i64>,
    /// The name and number of each process below the lane that still runs, never its arguments.
    pub running: Vec<String>,
}

impl Left {
    /// Without the settings of the lane's repo nobody knows its private names, so the processes stay unnamed.
    pub fn add_to(&self, event: &mut Value, cfg: Option<&RepoConfig>) {
        let Some(fields) = event.as_object_mut() else { return };
        if let Some(until) = self.folder_until {
            fields.insert("temp_folder_until".into(), until.into());
        }
        if !self.running.is_empty() {
            fields.insert(
                "still_running".into(),
                self.running
                    .iter()
                    .map(|name| cfg.map_or_else(|| unnamed(name), |cfg| cfg.scrub(name)))
                    .collect(),
            );
        }
    }

    /// Records a `lane-closed` event, unless the lane left nothing on this host. A failed write is not worth losing the lane's result.
    pub fn record(&self, store: StoreAccess<'_>, (repo, cfg): Of<'_>, issue: Option<u64>, lane: &str, by: &str) {
        if *self == Self::default() {
            return;
        }
        let mut data = json!({"lane": lane});
        self.add_to(&mut data, cfg);
        drop(store.with(|s| s.append_event(repo, issue, "lane-closed", by, &data)));
    }
}

fn unnamed(process: &str) -> String {
    let number = process.rsplit_once(" (").map(|(_, number)| number);
    number.map_or_else(|| process.into(), |number| format!("a process ({number}"))
}

/// The repo of a lane and its settings.
pub type Of<'a> = (&'a str, Option<&'a RepoConfig>);

/// Closes a lane and records what it left on this host.
pub fn close_recorded(
    lanes: &dyn LaneRunner,
    store: StoreAccess<'_>,
    of: Of<'_>,
    issue: Option<u64>,
    lane: &str,
    by: &str,
) -> Result<Closed> {
    let closed = lanes.close_lane(lane)?;
    closed.left.record(store, of, issue, lane, by);
    Ok(closed)
}

/// Starts a lane, on a cloud machine if there is an `upstream`. Records what each lane that had to be closed for it left on this host, also when the start fails.
pub fn spawn_recorded(
    lanes: &dyn LaneRunner,
    store: StoreAccess<'_>,
    of: Of<'_>,
    issue: Option<u64>,
    (spec, upstream): (&SpawnSpec, Option<&str>),
    by: &str,
) -> Result<LaneInfo> {
    let mut closed = Vec::new();
    let started = lanes.start_lane(spec, upstream, &mut closed);
    for left in closed {
        left.record(store, of, issue, &spec.name, by);
    }
    started
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Process {
    pid: i32,
    began: String,
    name: String,
}

impl Process {
    fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_whitespace();
        let (pid, state) = (words.next()?.parse().ok()?, words.next()?);
        let began: Vec<&str> = words.by_ref().take(5).collect();
        (!state.starts_with('Z')).then(|| Self {
            pid,
            began: began.join(" "),
            name: words.collect::<Vec<_>>().join(" "),
        })
    }
}

pub(super) struct Below(Option<Vec<Process>>);

impl Below {
    pub(super) fn of(lane: &TerminalInfo) -> Self {
        let Some(root) = lane.pid.filter(|pid| *pid > 1 && !on_cloud(lane)) else {
            return Self(Some(Vec::new()));
        };
        let listed = Processes::default();
        let pids: Vec<i32> = listed.tree(root).iter().map(|p| p.pid).collect();
        let below: Vec<i32> = pids.iter().copied().filter(|pid| *pid != root).collect();
        Self(pids.contains(&root).then(|| read(&below).ok()).flatten())
    }

    pub(super) fn still_running(&self) -> Vec<String> {
        let now = self.0.as_ref().and_then(|before| {
            let pids: Vec<i32> = before.iter().map(|p| p.pid).collect();
            Some((before, read(&pids).ok()?))
        });
        let Some((before, now)) = now else {
            return vec![UNKNOWN.into()];
        };
        let same = |p: &&Process| before.iter().any(|old| (old.pid, &old.began) == (p.pid, &p.began));
        now.iter()
            .filter(same)
            .map(|p| format!("{} ({})", p.name, p.pid))
            .collect()
    }
}

pub fn close_paused_lane(lanes: &dyn LaneRunner, repo: &str, lane: &LaneInfo) -> Result<Option<Closed>> {
    let current = lanes.list_lanes(Some(repo))?;
    if !current.iter().any(|now| {
        now.name == lane.name
            && now.issue == lane.issue
            && now.role == lane.role
            && now.cwd == lane.cwd
            && now.since == lane.since
            && paused_candidate(now, repo)
    }) {
        return Ok(None);
    }
    lanes.close_lane(&lane.name).map(Some)
}

impl ShedRunner {
    pub(super) fn close_and_clean(&self, name: &str) -> Result<Closed> {
        let mut client = self.client();
        let term = client.get(name).ok();
        term.as_ref().map_or(Ok(()), super::cloud_runs::ensure_same_run)?;
        let cloud = term.as_ref().filter(|term| on_cloud(term));
        if cloud.is_some() {
            client = client.timeout(Some(CLOUD_WAIT));
        }
        let folder = self.claim(&client, name);
        let closed = self.close_and_look(&client, name, term.as_ref(), &folder);
        if !cloud.is_some_and(cloud_close::at_limit) {
            return closed;
        }
        let mut closed = closed.context(cloud_close::AtLimit)?;
        closed.unfinished = true;
        Ok(closed)
    }

    pub(super) fn claim(&self, client: &Shed, name: &str) -> Claim {
        let folder = self.tmp.claim(name);
        let is_gone = || client.get(name).is_err_and(|e| e.is(ErrorCode::NoSuchTerminal));
        if folder.is_unsure() && !is_gone() {
            folder.reopen_unsure();
        }
        folder
    }

    pub(super) fn close_and_look(
        &self,
        client: &Shed,
        name: &str,
        term: Option<&TerminalInfo>,
        folder: &Claim,
    ) -> Result<Closed> {
        let below = term.map(Below::of);
        let closed = cloud_close::close(client, name, self.vm_ttl)?;
        let unseen = || if closed.gone { Vec::new() } else { vec![UNKNOWN.into()] };
        Ok(Closed {
            left: Left {
                folder_until: folder.end(SystemTime::now()),
                running: below.map_or_else(unseen, |below| below.still_running()),
            },
            ..closed
        })
    }

    pub(super) fn stop_and_look(&self, client: &Shed, term: &TerminalInfo) -> Result<Left> {
        let folder = self.claim(client, &term.name);
        let below = Below::of(term);
        if term.acp.is_some() {
            client.cancel(&term.name)?;
        } else {
            client.kill(&term.name)?;
        }
        Ok(Left {
            folder_until: folder.kept_until(SystemTime::now()),
            running: below.still_running(),
        })
    }
}

impl Left {
    pub(super) fn replaced(previous: &Claim) -> Self {
        let was_open = previous.is_open();
        Self {
            folder_until: previous.end(SystemTime::now()).filter(|_| was_open),
            running: Vec::new(),
        }
    }
}

fn read(pids: &[i32]) -> Result<Vec<Process>> {
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    let list: Vec<String> = pids.iter().map(ToString::to_string).collect();
    let mut ps = Command::new("ps");
    ps.env("LC_ALL", "C")
        .args(["-p", &list.join(","), "-o", "pid=,stat=,lstart=,ucomm="]);
    let out = run_capture(&mut ps, PS_TIMEOUT)?;
    let none_left = out.status.code() == Some(1) && out.stdout.is_empty();
    ensure!(out.status.success() || none_left, "reading processes failed");
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(Process::parse)
        .collect())
}

#[cfg(test)]
mod tests;
