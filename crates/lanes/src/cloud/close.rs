use crate::config::RepoConfig;
use crate::db::{PendingDriveAsk, Store, StoreAccess};
use crate::model::report::DriveReport;
use crate::model::{AskRecord, CloudUnclosed, IssueStage, LaneInfo, QueueEntry, PARK_OPTION, RETRY_IMPL_OPTION};
use crate::records::cloud::{mark_unclosed, remember_left, LEFT_NOTE};
use crate::shed::cloud_close::AtLimit;
use crate::shed::{close_paused_lane, default_lane_name, Closed, LaneRunner, Seen};
use anyhow::Result;
use serde_json::json;
use std::collections::HashMap;

const GONE: &str = "the lane is gone from Shed";
const UNTRACKED: &str = "Shed did not confirm its end, and `shed ls` shows why";

pub fn left_section(entry: &QueueEntry) -> String {
    entry
        .workflow
        .notes
        .get(LEFT_NOTE)
        .map_or_default(|left| tell_left(left))
}

/// Tells a lane on this host what a cloud lane left behind.
pub fn tell_left(left: &str) -> String {
    format!(
        "\n## Work a cloud lane left behind\n\
         An earlier lane ran on a cloud VM, and this branch may lack some of its commits. What is known: {left}\n\
         A `refs/shed-cloud/<commit>` or `refs/drover/<name>` named there is a ref in this repository. Look at it \
         with `git log` before you start, and bring over what is still right. Check that work the branch already \
         has is finished.\n"
    )
}

pub fn has_cloud_lane(lanes: &dyn LaneRunner, repo: &str, name: &str) -> Result<bool> {
    let listed = lanes.list_lanes(Some(repo))?;
    Ok(listed.iter().any(|l| l.cloud && l.name == name))
}

fn gone(before: Option<&CloudUnclosed>) -> String {
    let known = before.map_or_else(
        || "so nothing tells whether its commits came back or its work was done".into(),
        |b| format!("before that, {}", b.note),
    );
    format!("{GONE}; {known}")
}

#[derive(Debug, Default)]
pub struct Ended {
    left: Option<String>,
    stopped: bool,
    gone: bool,
}

impl Ended {
    pub fn left_commits(&self) -> bool {
        self.left.is_some()
    }
}

struct Looked<'a> {
    issue: Option<u64>,
    stage: Option<IssueStage>,
    lane: &'a str,
    seen: Result<Option<Seen>>,
}

pub struct Closing<'a> {
    pub repo_name: &'a str,
    pub cfg: &'a RepoConfig,
    pub store: StoreAccess<'a>,
    pub lanes: &'a dyn LaneRunner,
    pub actor: &'a str,
}

impl Closing<'_> {
    fn say(&self, entry: &QueueEntry, report: &mut DriveReport, what: &str) {
        self.tell(Some(entry.issue), report, what);
    }

    fn tell(&self, issue: Option<u64>, report: &mut DriveReport, what: &str) {
        let issue = issue.map_or_default(|issue| format!("#{issue}"));
        report.actions.push(format!("{}{issue}: {what}", self.repo_name));
    }

    pub fn close(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        stopped: bool,
        report: &mut DriveReport,
    ) -> Result<Option<Ended>> {
        let first = lane.cloud && entry.workflow.cloud_unclosed.is_none();
        let seen = first.then(|| self.lanes.cloud_seen(&lane.name));
        let ended = self.close_now(entry, lane, stopped, report);
        let closed = ended.as_ref().ok().and_then(Option::as_ref);
        let tried = closed.is_some() || entry.workflow.cloud_unclosed.is_some();
        let gone = closed.is_some_and(|ended| ended.gone);
        if let Some(seen) = seen.filter(|_| tried) {
            let looked = Looked {
                issue: Some(entry.issue),
                stage: Some(entry.stage),
                lane: &lane.name,
                seen,
            };
            self.keep_seen(&looked, gone, report);
        }
        ended
    }

    /// Close an idle lane of a paused repo that no queue entry tracks. `None` means that the lane is still there.
    pub fn close_untracked(&self, lane: &LaneInfo, report: &mut DriveReport) -> Result<Option<Closed>> {
        if !lane.cloud {
            let closed = close_paused_lane(self.lanes, self.repo_name, lane)?;
            return Ok(closed.inspect(|closed| self.tell_left(closed, lane.issue, &lane.name)));
        }
        let (stage, tried) = self.store.with(|s| {
            let entry = lane.issue.map(|n| s.queue_get(self.repo_name, n)).transpose()?;
            let stage = entry.flatten().map(|entry| entry.stage);
            Ok((stage, s.cloud_close_tried(self.repo_name, &lane.name)?))
        })?;
        let seen = (!tried).then(|| self.lanes.cloud_seen(&lane.name));
        let closed = match close_paused_lane(self.lanes, self.repo_name, lane) {
            Ok(None) => return Ok(None),
            Ok(closed) => Ok(closed),
            Err(_) => {
                let what = format!(
                    "cloud lane {} could not be closed yet, trying again: {UNTRACKED}",
                    lane.name
                );
                self.tell(lane.issue, report, &what);
                let (repo, issue) = (self.repo_name, lane.issue);
                self.store
                    .with(|s| s.queue_untracked_unclosed(repo, issue, &lane.name, UNTRACKED, self.actor))
                    .map(|()| None)
            }
        };
        let gone = closed
            .as_ref()
            .is_ok_and(|closed| closed.as_ref().is_some_and(|closed| closed.gone));
        if let Some(seen) = seen {
            let looked = Looked {
                issue: lane.issue,
                stage,
                lane: &lane.name,
                seen,
            };
            self.keep_seen(&looked, gone, report);
        }
        closed
    }

    fn tell_left(&self, closed: &Closed, issue: Option<u64>, lane: &str) {
        let of = (self.repo_name, Some(self.cfg));
        closed.left.record(self.store, of, issue, lane, self.actor);
    }

    fn close_now(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        stopped: bool,
        report: &mut DriveReport,
    ) -> Result<Option<Ended>> {
        let closed = if self.cfg.paused {
            close_paused_lane(self.lanes, self.repo_name, lane)
        } else {
            self.lanes.close_lane(&lane.name).map(Some)
        };
        let closed = match closed {
            Ok(Some(closed)) => closed,
            Ok(None) => return Ok(None),
            Err(err) if lane.cloud => {
                self.unclosed(entry, lane, stopped, &err, report)?;
                return Ok(None);
            }
            Err(err) if self.cfg.paused => return Err(err),
            Err(err) => {
                let note = self.cfg.scrub(&format!("{err:#}"));
                let what = format!("lane {} could not be closed yet, trying again: {note}", lane.name);
                self.say(entry, report, &what);
                return Ok(None);
            }
        };
        self.tell_left(&closed, Some(entry.issue), &lane.name);
        let before = entry.workflow.cloud_unclosed.take();
        let note = closed.note.map(|n| self.cfg.scrub(&n));
        if let Some(note) = &note {
            self.say(entry, report, &format!("cloud lane {} closed: {note}", lane.name));
        }
        let tracked = entry.lane.as_ref() == Some(&lane.name);
        let left = if tracked && lane.cloud && closed.gone {
            Some(gone(before.as_ref()))
        } else {
            note.filter(|_| closed.partial)
        };
        Ok(Some(Ended {
            left,
            stopped: closed.unfinished || before.is_some_and(|b| b.stopped),
            gone: closed.gone,
        }))
    }

    fn keep_seen(&self, looked: &Looked<'_>, gone: bool, report: &mut DriveReport) {
        let seen = match &looked.seen {
            Ok(Some(seen)) => Some(seen),
            Err(_) if !gone => None,
            _ => return,
        };
        let (lane, stage) = (looked.lane, looked.stage.map(IssueStage::as_str));
        let why = seen.map_or("Drover could not look at it", |seen| seen.why.as_str());
        let data = json!({"lane": lane, "stage": stage, "why": why, "seen": seen});
        let kept = self
            .store
            .with(|s| s.append_event(self.repo_name, looked.issue, "cloud-lane-seen", self.actor, &data));
        let lost = if kept.is_ok() { "" } else { " (the event was not saved)" };
        let what = format!("cloud lane {lane}, right before Drover first closed it: {why}{lost}");
        self.tell(looked.issue, report, &what);
    }

    fn unclosed(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        stopped: bool,
        err: &anyhow::Error,
        report: &mut DriveReport,
    ) -> Result<()> {
        let note = self.cfg.scrub(&format!("{err:#}"));
        let what = format!("cloud lane {} could not be closed yet, trying again: {note}", lane.name);
        self.say(entry, report, &what);
        let data = json!({"lane": lane.name, "note": note});
        let limited = err.downcast_ref::<AtLimit>().is_some();
        let before = mark_unclosed(entry, stopped || limited, note);
        let first = before.is_none();
        if before != entry.workflow.cloud_unclosed {
            self.store.with(|s| s.queue_save_drive(entry))?;
        }
        if first {
            self.store
                .with(|s| s.append_event(self.repo_name, Some(entry.issue), "cloud-unclosed", self.actor, &data))?;
        }
        Ok(())
    }

    pub fn settle(
        &self,
        entry: &mut QueueEntry,
        lane: &str,
        ended: &Ended,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        if let Some(left) = &ended.left {
            remember_left(entry, left);
        }
        if entry.has_claim() || (ended.left.is_none() && !ended.stopped) {
            return Ok(false);
        }
        entry.lane = None;
        entry.waiting = None;
        entry.updated_at = Store::now_ts();
        let question = ended.left.as_ref().map(|left| {
            format!(
                "{}#{}: cloud lane `{lane}` ended, but its branch may lack commits, so Drover opened no PR. Shed said: \
                 {left}. A retry runs on this host and is told this. How should we proceed?",
                self.repo_name, entry.issue
            )
        });
        let options = [RETRY_IMPL_OPTION.to_string(), PARK_OPTION.to_string()];
        let ask = question.as_deref().map(|question| PendingDriveAsk::Standard {
            kind: "owner",
            question,
            options: &options,
            images: &[],
            waiting: Some("waiting on owner ask"),
        });
        let data =
            json!({"lane": lane, "stage": entry.stage.as_str(), "has_open_pr": false, "left_behind": ended.left});
        let saved = self
            .store
            .with(|s| s.queue_save_drive_with_ask(entry, ask, Some(lane), &[("lane-ended", data)], self.actor))?;
        opened_asks.extend(saved.filter(|(_, created)| *created).map(|(ask, _)| ask));
        let what = if ended.left.is_some() {
            "left commits behind, asked the owner"
        } else {
            "was stopped before its work was done, going on here"
        };
        self.say(entry, report, &format!("cloud lane {lane} {what}"));
        Ok(true)
    }

    pub fn settle_missing(
        &self,
        entry: &mut QueueEntry,
        lane: &str,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        let before = entry.workflow.cloud_unclosed.take();
        if before.is_none() && !entry.workflow.cloud_lane {
            return Ok(false);
        }
        let ended = Ended {
            left: Some(gone(before.as_ref())),
            stopped: true,
            ..Ended::default()
        };
        self.settle(entry, lane, &ended, report, opened_asks)
    }

    fn close_late(&self, entry: &QueueEntry, lane: &str, report: &mut DriveReport) -> Result<bool> {
        let closed = match self.lanes.close_lane(lane) {
            Ok(closed) => closed,
            Err(err) => {
                let why = self.cfg.scrub(&format!("{err:#}"));
                let what =
                    format!("cloud lane {lane} started too late and could not be closed yet, trying again: {why}");
                self.say(entry, report, &what);
                return Ok(false);
            }
        };
        let data = json!({"lane": lane, "note": closed.note.map(|n| self.cfg.scrub(&n))});
        self.store.with(|s| {
            s.append_event(
                self.repo_name,
                Some(entry.issue),
                "cloud-late-closed",
                self.actor,
                &data,
            )
        })?;
        self.say(
            entry,
            report,
            &format!("closed cloud lane {lane}, which started too late"),
        );
        Ok(true)
    }

    pub fn sweep_late(
        &self,
        entries: &[QueueEntry],
        lane_by_name: &mut HashMap<String, LaneInfo>,
        report: &mut DriveReport,
    ) -> Result<()> {
        for entry in entries.iter().filter(|e| e.workflow.cloud_late) {
            let name = default_lane_name(self.repo_name, entry.issue, "impl");
            let late = lane_by_name.get(&name).is_some_and(|l| l.cloud);
            if late && self.close_late(entry, &name, report)? {
                lane_by_name.remove(&name);
            }
        }
        Ok(())
    }

    fn holds_late(
        &self,
        entry: &QueueEntry,
        lane_by_name: &HashMap<String, LaneInfo>,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let name = default_lane_name(self.repo_name, entry.issue, "impl");
        if lane_by_name.get(&name).is_some_and(|l| l.cloud) {
            return Ok(true);
        }
        Ok(has_cloud_lane(self.lanes, self.repo_name, &name)? && !self.close_late(entry, &name, report)?)
    }

    pub fn holds_leftover(
        &self,
        entry: &mut QueueEntry,
        lane_by_name: &HashMap<String, LaneInfo>,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        if entry.workflow.cloud_late {
            return self.holds_late(entry, lane_by_name, report);
        }
        let name = default_lane_name(self.repo_name, entry.issue, "impl");
        let old = lane_by_name.get(&name).filter(|l| l.cloud && !l.is_live());
        let Some(old) = old.filter(|_| entry.lane.is_none()) else {
            return Ok(false);
        };
        let Some(ended) = self.close(entry, old, true, report)? else {
            return Ok(true);
        };
        Ok(ended.left_commits() && self.settle(entry, &name, &ended, report, opened_asks)?)
    }
}
