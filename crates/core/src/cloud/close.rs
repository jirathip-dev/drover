use crate::config::RepoConfig;
use crate::db::{PendingDriveAsk, Store, StoreAccess};
use crate::drive::DriveReport;
use crate::model::{AskRecord, CloudUnclosed, LaneInfo, QueueEntry, PARK_OPTION, RETRY_IMPL_OPTION};
use crate::shed::cloud_close::AtLimit;
use crate::shed::{close_paused_lane, default_lane_name, Closed, LaneRunner};
use anyhow::Result;
use serde_json::json;
use std::collections::HashMap;

const LEFT_NOTE: &str = "cloud_left";
const GONE: &str = "the lane is gone from Shed";

pub(crate) fn left_section(entry: &QueueEntry) -> String {
    entry.workflow.notes.get(LEFT_NOTE).map_or_default(|left| {
        format!(
            "\n## Work a cloud lane left behind\n\
             An earlier lane ran on a cloud VM, and this branch may lack some of its commits. Shed said: {left}\n\
             A `refs/shed-cloud/<commit>` named there is a ref in this repository. Look at it with `git log` before you \
             start, and bring over what is still right. Check that work the branch already has is finished.\n"
        )
    })
}

pub(crate) fn remember_left(entry: &mut QueueEntry, left: &str) {
    entry.workflow.notes.insert(LEFT_NOTE.into(), left.into());
}

pub(crate) fn forget_left(entry: &mut QueueEntry) {
    entry.workflow.notes.remove(LEFT_NOTE);
}

pub(crate) fn mark_unclosed(entry: &mut QueueEntry, stopped: bool, note: String) -> Option<CloudUnclosed> {
    let before = entry.workflow.cloud_unclosed.take();
    entry.workflow.cloud_unclosed = Some(CloudUnclosed {
        stopped: stopped || before.as_ref().is_some_and(|b| b.stopped),
        note,
    });
    before
}

pub(crate) fn has_cloud_lane(lanes: &dyn LaneRunner, repo: &str, name: &str) -> Result<bool> {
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
pub(crate) struct Ended {
    left: Option<String>,
    stopped: bool,
}

impl Ended {
    pub(crate) fn left_commits(&self) -> bool {
        self.left.is_some()
    }
}

pub(crate) struct Closing<'a> {
    pub(crate) repo_name: &'a str,
    pub(crate) cfg: &'a RepoConfig,
    pub(crate) store: StoreAccess<'a>,
    pub(crate) lanes: &'a dyn LaneRunner,
    pub(crate) actor: &'a str,
}

impl Closing<'_> {
    fn say(&self, entry: &QueueEntry, report: &mut DriveReport, what: &str) {
        let line = format!("{}#{}: {what}", self.repo_name, entry.issue);
        report.actions.push(line);
    }

    pub(crate) fn close(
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
            Err(_) => Closed::default(),
        };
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
        }))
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

    pub(crate) fn settle(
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

    pub(crate) fn settle_missing(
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

    pub(crate) fn sweep_late(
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

    pub(crate) fn holds_leftover(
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
