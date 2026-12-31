use crate::model::cloud::run::CloudEnd;
use crate::model::LaneInfo;
use crate::shed::SpawnSpec;
use anyhow::Result;
use shed_client::proto::{CloudBranch, CloudInfo};

/// Why a start gave no lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoLane {
    Full(String),
    Refused(String),
    Silent(String),
}

impl NoLane {
    /// The machine that Shed could not delete after the failed start, by the name in its text.
    pub fn left_machine(why: &str) -> Option<&str> {
        let (before, _) = why.split_once(" still needs deletion")?;
        before.split_whitespace().next_back()
    }
}

/// What Shed knows about the lane of a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    pub lane: LaneInfo,
    /// Shed's name for the machine.
    pub machine: String,
    /// What Shed told people about the machine's end.
    pub told: Option<String>,
    pub end: Option<CloudEnd>,
}

/// The last turn of a run's lane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LastTurn {
    pub finished: bool,
    /// Its final message.
    pub text: String,
}

/// Shed's side of a cloud fix. The id of the run is in the lane's name, and a lane with another id is never touched. Shed sends the commit that the folder is at and the ref `upstream`, nothing else.
pub trait CloudRuns: Send + Sync {
    fn start(&self, spec: &SpawnSpec, upstream: &str) -> Result<Seen, NoLane>;

    fn prompt(&self, lane: &str, text: &str) -> Result<()>;

    fn look(&self, lane: &str) -> Result<Option<Seen>>;

    fn stop(&self, lane: &str) -> Result<Option<Seen>>;

    fn last_turn(&self, lane: &str) -> Result<Option<LastTurn>>;

    fn remove(&self, lane: &str) -> Result<Option<Seen>>;
}

pub(crate) fn end_of(cloud: &CloudInfo) -> Option<CloudEnd> {
    let ended = cloud.ended.as_ref()?;
    let head = ended.commit.clone().filter(|commit| crate::git::valid_oid(commit));
    Some(CloudEnd {
        landed: head.is_some() && ended.branch == Some(CloudBranch::At),
        kept: ended.kept.clone().filter(|name| name.starts_with("refs/")),
        unsaved_lost: ended.unsaved_lost,
        gone: ended.deleted,
        head,
    })
}

#[cfg(test)]
mod tests;
