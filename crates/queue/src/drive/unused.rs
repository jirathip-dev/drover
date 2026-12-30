use super::{DriveReport, DriveTurn, LaneCtx};
use crate::db::{ExpectedPrState, KeptLane, SpawnClaim, UnusedLane};
use crate::heavy::{HeavyHolder, HeavySlots};
use crate::model::{IssueStage, LaneInfo, LaneStep, QueueEntry};
use crate::shed::{close_paused_lane, close_recorded, default_lane_name, Closed, MayRun, StillOpen};
use anyhow::{Error, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

pub(super) struct Claimed<'a> {
    pub issue: u64,
    pub stages: (IssueStage, IssueStage),
    pub claim: SpawnClaim,
    pub role: &'a str,
    pub counted: bool,
    pub actor: &'a str,
}

pub(super) struct Survivor {
    slot: Option<HeavyHolder>,
    counted: bool,
}

pub(super) type Survivors = Rc<RefCell<Vec<Survivor>>>;

fn holder(repo: &str, lane: &str, role: &str, issue: u64) -> HeavyHolder {
    HeavyHolder {
        repo: repo.to_string(),
        issue: Some(issue),
        lane: lane.to_string(),
        role: role.to_string(),
    }
}

pub(super) fn hold_slot(heavy: Option<&mut HeavySlots>, repo: &str, lane: &str, role: &str, issue: u64) {
    if let Some(slots) = heavy {
        slots.take(holder(repo, lane, role, issue));
    }
}

impl DriveTurn {
    pub(super) fn count_unclosed(&mut self, mut heavy: Option<&mut HeavySlots>, in_flight: &mut usize) {
        for lane in self.unclosed.take() {
            self.spawned = true;
            *in_flight += usize::from(!lane.counted);
            if let Some((slots, holder)) = heavy.as_deref_mut().zip(lane.slot) {
                slots.take(holder);
            }
        }
    }
}

pub(super) struct Counting<'a, 'b> {
    pub turn: &'a mut DriveTurn,
    pub heavy: Option<&'b mut HeavySlots>,
}

impl Drop for Counting<'_, '_> {
    fn drop(&mut self) {
        self.turn.count_unclosed(self.heavy.as_deref_mut(), &mut 0);
    }
}

impl LaneCtx<'_> {
    fn count_as_running(&self, claimed: &Claimed<'_>, (name, cloud): (&str, bool)) {
        let builds = !cloud && drover_laws::heavy::lane_holds_slot(true, claimed.role.as_bytes(), b"running");
        self.unclosed.borrow_mut().push(Survivor {
            slot: builds.then(|| holder(self.repo_name, name, claimed.role, claimed.issue)),
            counted: claimed.counted,
        });
    }

    fn track_unused(&self, claimed: &Claimed<'_>, (name, cloud): (&str, bool), note: &str) -> Result<()> {
        self.count_as_running(claimed, (name, cloud));
        let (stage, back_to) = claimed.stages;
        let lane = UnusedLane {
            name,
            claimed: stage,
            back_to: (back_to, claimed.claim.prev_waiting.clone()),
            note: self.cfg.scrub(note),
        };
        self.store
            .with(|s| s.queue_track_unused(self.repo_name, claimed.issue, lane, claimed.actor))
    }

    pub(super) fn failed_start(
        &self,
        entry: &mut QueueEntry,
        claimed: &Claimed<'_>,
        expected: &ExpectedPrState,
        err: Error,
    ) -> Result<Option<String>> {
        let name = default_lane_name(self.repo_name, claimed.issue, claimed.role);
        if let Some(open) = err.downcast_ref::<StillOpen>() {
            self.track_unused(claimed, (&name, false), &open.0)?;
            if let Some(kept) = self.store.with(|s| s.queue_get(self.repo_name, claimed.issue))? {
                *entry = kept;
            }
            let expected = ExpectedPrState::from_entry(entry);
            self.hold_failed(entry, &expected, LaneStep::Lane, err, claimed.actor)?;
            return Ok(None);
        }
        let released = self.release(claimed.issue, claimed.stages, &claimed.claim);
        if self.lost_name_to_late_lane(entry, claimed.role) {
            return released.map(|()| None);
        }
        if err.is::<MayRun>() {
            self.count_as_running(claimed, (&name, false));
        }
        released?;
        self.hold_failed(entry, expected, LaneStep::Lane, err, claimed.actor)?;
        Ok(None)
    }

    pub(crate) fn close_recorded(&self, issue: u64, lane: &str, actor: &str) -> Result<Closed> {
        let of = (self.repo_name, Some(self.cfg));
        close_recorded(self.lanes, self.store, of, Some(issue), lane, actor)
    }

    pub(super) fn drop_lane(&self, claimed: &Claimed<'_>, name: &str, cloud: bool) -> Result<()> {
        match self.close_recorded(claimed.issue, name, claimed.actor) {
            Ok(_) => Ok(()),
            Err(why) => self.track_unused(claimed, (name, cloud), &format!("{why:#}")),
        }
    }

    pub(super) fn close_kept(
        &self,
        (kept, actor): (&[KeptLane], &str),
        listed: Option<&HashMap<String, LaneInfo>>,
        mut heavy: Option<&mut HeavySlots>,
        report: &mut DriveReport,
    ) -> Result<usize> {
        let Some(listed) = listed else { return Ok(kept.len()) };
        let mut unclosed = 0;
        for old in kept {
            let name = &old.lane;
            let closed = match listed.get(name) {
                Some(lane) if self.cfg.paused => close_paused_lane(self.lanes, self.repo_name, lane),
                Some(_) => self.lanes.close_lane(name).map(Some),
                None => Ok(Some(crate::shed::Closed::default())),
            };
            let what = match closed {
                Ok(Some(closed)) => {
                    let of = (self.repo_name, Some(self.cfg));
                    closed.left.record(self.store, of, Some(old.issue), name, actor);
                    self.store.with(|s| s.forget_unused(name))?;
                    if let Some(slots) = heavy.as_deref_mut() {
                        slots.release(name);
                    }
                    format!("closed lane {name}, which no issue tracked")
                }
                Ok(None) => {
                    unclosed += 1;
                    continue;
                }
                Err(why) => {
                    unclosed += 1;
                    let why = self.cfg.scrub(&format!("{why:#}"));
                    format!("lane {name} could not be closed yet, trying again: {why}")
                }
            };
            report.actions.push(format!("{}#{}: {what}", self.repo_name, old.issue));
        }
        Ok(unclosed)
    }
}

#[cfg(test)]
mod tests;
