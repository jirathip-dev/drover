use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriveReport {
    pub repo: String,
    pub actions: Vec<String>,
    pub recovery_active: bool,
    pub effective_cap: usize,
    pub in_flight: usize,
    /// The issues for which `auto_recovery` holds new starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_issues: Vec<u64>,
    /// An issue of the repo is paused because its checkout or lane could not be started.
    #[serde(skip)]
    pub lane_failed: bool,
    #[serde(skip)]
    pub merged: Vec<Merged>,
}

#[derive(Debug, Clone)]
pub struct Merged {
    pub issue: u64,
    pub summary: String,
}

impl DriveReport {
    pub fn landed(&mut self, issue: u64, summary: String) {
        self.actions.push(summary.clone());
        self.merged.push(Merged { issue, summary });
    }
}
