use super::{FakeLaneRunner, FakeLaneState, LaneRunner, SpawnSpec, VM_LIMIT};
use crate::cloud::runs::{CloudRuns, LastTurn, NoLane, Seen};
use crate::db::Store;
use crate::model::cloud::run::CloudEnd;
use crate::model::LaneInfo;
use anyhow::{ensure, Context, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// What the fake Shed says about the end of a cloud fix.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FakeEnd {
    #[default]
    Whole,
    Unsaid,
    Is(CloudEnd),
}

#[derive(Debug, Default)]
pub struct FakeRuns {
    /// Every `start`, also a failed one: the spec and the commit sent along.
    pub asked: Vec<(SpawnSpec, String)>,
    /// When set, `start` fails with it and there is no lane.
    pub no_lane: Option<NoLane>,
    /// `start` makes the lane, but its answer is lost.
    pub lost_answer: bool,
    /// While `start` makes the lane, the owner stops it in the database here.
    pub stopped_in: Option<PathBuf>,
    /// Every `prompt` that arrived: lane and text.
    pub prompts: Vec<(String, String)>,
    pub fail_prompt: bool,
    pub fail_look: bool,
    pub fail_stop: bool,
    pub fail_remove: bool,
    pub end: FakeEnd,
    /// What only the removal of the lane tells about the end.
    pub last_end: Option<CloudEnd>,
    /// The reports have no name of the machine.
    pub nameless: bool,
    /// The removal says nothing about the end.
    pub forgets_end: bool,
    /// When set, somebody commits in the folder while `start` runs.
    pub moves_folder: bool,
    pub told: Option<String>,
    /// Lanes that have the name of a run but another id.
    pub strangers: BTreeSet<String>,
    /// Every lane that `stop` or `remove` ended, in this order.
    pub ended: Vec<String>,
}

fn whole(cwd: &str) -> Option<CloudEnd> {
    let git = |args: &[&str]| crate::git::out(Path::new(cwd), args).ok();
    let head = git(&["rev-parse", "HEAD"])?;
    let kept = format!("refs/shed-cloud/{head}");
    git(&["update-ref", &kept, &head])?;
    Some(CloudEnd {
        kept: Some(kept),
        head: Some(head),
        landed: true,
        gone: true,
        unsaved_lost: Some(false),
    })
}

impl FakeLaneState {
    fn own_run(&self, lane: &str) -> Option<LaneInfo> {
        self.lanes
            .get(lane)
            .filter(|_| !self.runs.strangers.contains(lane))
            .cloned()
    }

    fn seen(&self, lane: LaneInfo) -> Seen {
        let end = match &self.runs.end {
            FakeEnd::Whole => whole(&lane.cwd),
            FakeEnd::Unsaid => None,
            FakeEnd::Is(end) => Some(end.clone()),
        };
        Seen {
            machine: if self.runs.nameless { "" } else { "vm-1" }.into(),
            told: self.runs.told.clone(),
            end: end.filter(|_| !lane.is_live()),
            lane,
        }
    }
}

impl CloudRuns for FakeLaneRunner {
    fn start(&self, spec: &SpawnSpec, upstream: &str) -> Result<Seen, NoLane> {
        let broken = |err: anyhow::Error| NoLane::Silent(format!("{err:#}"));
        let refused = self.with_state(|s| {
            s.runs.asked.push((spec.clone(), upstream.to_string()));
            let used = s.lanes.values().filter(|l| l.cloud && l.name != spec.name).count();
            let full = s.cloud_max.filter(|max| used >= *max);
            let limit = full.map(|max| NoLane::Full(format!("{used}{VM_LIMIT}{max}")));
            s.runs.no_lane.clone().or(limit)
        });
        if let Some(why) = refused.map_err(broken)? {
            return Err(why);
        }
        if self.with_state(|s| s.own_run(&spec.name)).map_err(broken)?.is_none() {
            let lane = self.spawn_lane(spec).map_err(broken)?;
            self.with_state(|s| s.lanes.insert(spec.name.clone(), LaneInfo { cloud: true, ..lane }))
                .map_err(broken)?;
        }
        if let Some(db) = self.with_state(|s| s.runs.stopped_in.clone()).map_err(broken)? {
            let store = Store::open(&db).map_err(broken)?;
            store.stop_cloud_run(&spec.name).map_err(broken)?;
        }
        if self.with_state(|s| s.runs.lost_answer).map_err(broken)? {
            return Err(NoLane::Silent("timed out".into()));
        }
        if self.with_state(|s| s.runs.moves_folder).map_err(broken)? {
            let commit =
                "-c user.name=t -c user.email=t@example.com -c commit.gpgsign=false commit -q --allow-empty -m late";
            crate::git::out(&spec.cwd, &commit.split(' ').collect::<Vec<_>>()).map_err(broken)?;
        }
        let shown = self.with_state(|s| s.own_run(&spec.name).map(|lane| s.seen(lane)));
        shown.map_err(broken)?.ok_or_else(|| NoLane::Silent("no lane".into()))
    }

    fn prompt(&self, lane: &str, text: &str) -> Result<()> {
        self.with_state(|s| {
            ensure!(!s.runs.fail_prompt, "fake prompt failed");
            s.own_run(lane).with_context(|| format!("no lane `{lane}`"))?;
            s.runs.prompts.push((lane.into(), text.into()));
            Ok(())
        })?
    }

    fn look(&self, lane: &str) -> Result<Option<Seen>> {
        self.with_state(|s| {
            ensure!(!s.runs.fail_look, "fake Shed is silent");
            Ok(s.own_run(lane).map(|lane| s.seen(lane)))
        })?
    }

    fn stop(&self, lane: &str) -> Result<Option<Seen>> {
        self.with_state(|s| {
            ensure!(!s.runs.fail_stop, "fake Shed is silent");
            let Some(mut own) = s.own_run(lane) else {
                return Ok(None);
            };
            if own.is_live() {
                own.state = "exited".into();
                s.runs.cut_off(lane);
            }
            s.lanes.insert(lane.into(), own.clone());
            s.runs.ended.push(format!("stop {lane}"));
            Ok(Some(s.seen(own)))
        })?
    }

    fn last_turn(&self, lane: &str) -> Result<Option<LastTurn>> {
        self.with_state(|s| {
            ensure!(!s.fail_read, "fake lane read failed");
            Ok(s.own_run(lane).map(|_| LastTurn {
                finished: !s.runs.was_cut_off(lane) && !s.unfinished.contains_key(lane),
                text: s.tails.get(lane).cloned().unwrap_or_default(),
            }))
        })?
    }

    fn remove(&self, lane: &str) -> Result<Option<Seen>> {
        self.with_state(|s| {
            ensure!(!s.runs.fail_remove, "fake Shed is silent");
            let Some(own) = s.own_run(lane) else {
                return Ok(None);
            };
            ensure!(!own.is_live(), "still running: {lane}");
            s.lanes.remove(lane);
            s.runs.ended.push(format!("remove {lane}"));
            let last = s.runs.last_end.clone();
            let seen = s.seen(own);
            Ok(Some(Seen {
                end: last.or(seen.end).filter(|_| !s.runs.forgets_end),
                ..seen
            }))
        })?
    }
}

impl FakeRuns {
    fn cut_off(&mut self, lane: &str) {
        self.ended.push(format!("cut {lane}"));
    }

    fn was_cut_off(&self, lane: &str) -> bool {
        self.ended.contains(&format!("cut {lane}"))
    }
}
