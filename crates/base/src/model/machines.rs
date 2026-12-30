use crate::config::runners::RunnerName;
use serde::{Deserialize, Serialize};

/// Where a machine is: `host` is the machine Drover runs on, `cloud` is any other one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    Host,
    Cloud,
}

/// The machine of a lane or check. `name` is text to show, from `[check_runner.<name>] label`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunsOn {
    pub place: Place,
    pub name: String,
}

impl Default for RunsOn {
    fn default() -> Self {
        Self {
            place: Place::Host,
            name: "Host".into(),
        }
    }
}

/// A check that runs now, and since when (unix seconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub runs_on: RunsOn,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
}

/// The check slots of one machine: checks that run, checks that may run at once, and checks that wait for a slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSlots {
    pub runs_on: RunsOn,
    pub active: usize,
    pub max: usize,
    pub waiting: usize,
}

/// What the waiting check of a pull request needs, to tell from the slots in use which full check runner it waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotNeed {
    pub head: String,
    pub plain_gate: bool,
    pub finishing: bool,
}

impl SlotNeed {
    pub fn local(head: &str) -> Self {
        Self {
            head: head.into(),
            plain_gate: true,
            finishing: true,
        }
    }
}

/// One check that runs in the server. A batch names its first issue and has no `pr`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningCheck {
    pub repo: String,
    pub issue: u64,
    pub pr: Option<u64>,
    pub head_sha: String,
    pub runner: RunnerName,
}
