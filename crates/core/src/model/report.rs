use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriveReport {
    pub repo: String,
    pub actions: Vec<String>,
    pub recovery_active: bool,
    pub effective_cap: usize,
    pub in_flight: usize,
    #[serde(skip)]
    pub(crate) merged: Vec<Merged>,
}

#[derive(Debug, Clone)]
pub(crate) struct Merged {
    pub(crate) issue: u64,
    pub(crate) summary: String,
}

impl DriveReport {
    pub(crate) fn landed(&mut self, issue: u64, summary: String) {
        self.actions.push(summary.clone());
        self.merged.push(Merged { issue, summary });
    }
}
