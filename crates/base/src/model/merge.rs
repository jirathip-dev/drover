use super::{HostPr, UpdateConflict, WorkflowState};
use serde::{Deserialize, Serialize};

/// Why the merge of one PR head keeps failing, and what Drover does before the next try.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRetry {
    pub pr: u64,
    pub head: String,
    pub tries: u32,
    /// Unix timestamp (seconds) before which no new merge is requested.
    pub retry_at: i64,
    pub reason: String,
    /// The host never answered the last request, so that merge may still be running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unconfirmed: bool,
    /// The integration branch must be merged into the PR before the next try.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh: bool,
    /// Why the last such update failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_error: Option<String>,
}

impl MergeRetry {
    pub fn is_for(&self, pr: &HostPr) -> bool {
        self.pr == pr.number && self.head == pr.head_sha
    }

    pub fn note(&self) -> String {
        self.update_error.as_ref().map_or_else(
            || self.reason.clone(),
            |why| format!("{} (updating the PR failed: {why})", self.reason),
        )
    }
}

/// A PR's place in the order of merges, and when it got it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeTurn {
    /// Only an order within one repo: a lower place merges first.
    pub place: u64,
    /// Unix timestamp (seconds) from which `merge_turn_secs` counts.
    pub since: i64,
}

impl WorkflowState {
    pub fn conflicted(&mut self, conflict: UpdateConflict) {
        self.update_conflict = Some(conflict);
        self.merge_turn = None;
    }
}
