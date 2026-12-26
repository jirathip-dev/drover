use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriveReport {
    pub repo: String,
    pub actions: Vec<String>,
    pub recovery_active: bool,
    pub effective_cap: usize,
    pub in_flight: usize,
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
