use super::{DriveReport, DriveTurn, LaneCtx};
use crate::db::{KeptLane, SpawnClaim, UnusedLane};
use crate::heavy::{HeavyHolder, HeavySlots};
use crate::model::{IssueStage, LaneInfo, QueueEntry};
use crate::shed::{close_paused_lane, default_lane_name, StillOpen};
use anyhow::{Error, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub(super) struct Claimed<'a> {
    pub issue: u64,
    pub stages: (IssueStage, IssueStage),
    pub claim: SpawnClaim,
    pub role: &'a str,
    pub counted: bool,
    pub captures: Option<PathBuf>,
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
    fn track_unused(&self, claimed: &Claimed<'_>, (name, cloud): (&str, bool), note: &str) -> Result<()> {
        let builds = !cloud && drover_laws::heavy::lane_holds_slot(true, claimed.role.as_bytes(), b"running");
        self.unclosed.borrow_mut().push(Survivor {
            slot: builds.then(|| holder(self.repo_name, name, claimed.role, claimed.issue)),
            counted: claimed.counted,
        });
        let (stage, back_to) = claimed.stages;
        let cwd = claimed.captures.as_ref();
        let lane = UnusedLane {
            name,
            cwd: cwd.map_or_default(|cwd| cwd.display().to_string()),
            claimed: stage,
            back_to: (back_to, claimed.claim.prev_waiting.clone()),
            note: self.cfg.scrub(note),
        };
        self.store
            .with(|s| s.queue_track_unused(self.repo_name, claimed.issue, lane, claimed.actor))
    }

    pub(super) fn failed_start(&self, entry: &QueueEntry, claimed: &Claimed<'_>, err: Error) -> Result<Option<String>> {
        if let Some(cwd) = &claimed.captures {
            crate::har::clear_har_files(cwd);
        }
        if let Some(open) = err.downcast_ref::<StillOpen>() {
            let name = default_lane_name(self.repo_name, claimed.issue, claimed.role);
            self.track_unused(claimed, (&name, false), &open.0)?;
            return Err(err);
        }
        let released = self.release(claimed.issue, claimed.stages, &claimed.claim);
        if self.lost_name_to_late_lane(entry, claimed.role) {
            return released.map(|()| None);
        }
        Err(err)
    }

    pub(super) fn drop_lane(&self, claimed: &Claimed<'_>, name: &str, cloud: bool) -> Result<()> {
        let closed = self.lanes.close_lane(name);
        if let Some(cwd) = &claimed.captures {
            crate::har::clear_har_files(cwd);
        }
        match closed {
            Ok(_) => Ok(()),
            Err(why) => self.track_unused(claimed, (name, cloud), &format!("{why:#}")),
        }
    }

    pub(super) fn close_kept(
        &self,
        kept: &[KeptLane],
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
                Ok(Some(_)) => {
                    if !old.cwd.is_empty() {
                        crate::har::clear_har_files(Path::new(&old.cwd));
                    }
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
