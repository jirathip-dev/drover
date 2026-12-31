use super::{HostPr, UpdateConflict, WorkflowState, BODY_ASK_KIND};
use serde::{Deserialize, Serialize};

pub const MERGE_ASK_KIND: &str = "merge-stuck";
pub const RETRY_STUCK_MERGE_OPTION: &str = "Retry the merge";
pub const EMPTY_PR_ASK_KIND: &str = "pr-empty";
pub const CLOSE_EMPTY_PR_AS_DONE: &str = "Close the PR and the issue as done";
pub const CLOSE_EMPTY_PR_AND_REQUEUE: &str = "Close only the PR and queue the issue again";
pub const KEEP_EMPTY_PR: &str = "Keep the PR and park the issue";

/// An open PR whose merge would change nothing, and what the owner wants done with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmptyPr {
    pub pr: u64,
    pub head: String,
    /// The issue the host linked to the PR when Drover asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    /// The digest of the PR's title and text then. They say which issue it belongs to, and on some hosts nothing else does.
    pub text: String,
    /// The tip of the integration branch the question was about, when Drover could read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The commit of the integration branch that brought its work, when Drover found one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// `None` until the owner chooses to close the PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<CloseEmptyPr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CloseEmptyPr {
    Done,
    Requeue,
}

/// The branch of an empty PR the owner closed to start over: no later impl lane works on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftBranch {
    pub name: String,
    /// Until the first impl lane started, its checkout must hold nothing but the integration branch.
    #[serde(default)]
    pub started: bool,
}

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
    /// The check right before the merge failed, so the PR needs a fix round and not another try.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fix: bool,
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
    pub fn ask_answered(&mut self, kind: &str, answer: &str) {
        self.host_errors = None;
        match kind {
            MERGE_ASK_KIND => self.merge_retry = None,
            BODY_ASK_KIND => self.body_gate = None,
            EMPTY_PR_ASK_KIND => {
                let is = |option: &str| answer.trim().eq_ignore_ascii_case(option);
                let close = if is(CLOSE_EMPTY_PR_AS_DONE) {
                    Some(CloseEmptyPr::Done)
                } else {
                    is(CLOSE_EMPTY_PR_AND_REQUEUE).then_some(CloseEmptyPr::Requeue)
                };
                self.empty_pr = self.empty_pr.take().filter(|_| close.is_some());
                if let Some(empty) = self.empty_pr.as_mut() {
                    empty.close = close;
                }
            }
            _ => {}
        }
    }

    /// Drops what was learned about a PR or head that the entry no longer tracks.
    pub fn head_replaced(&mut self) {
        self.verify = None;
        self.update_conflict = None;
        self.empty_pr = None;
    }

    pub fn left(&self, branch: &str) -> bool {
        self.left_branch.as_ref().is_some_and(|l| l.name == branch)
    }

    pub fn impl_started(&mut self, now: i64) {
        self.impl_started_at = Some(now);
        self.impl_retry_after = None;
        if let Some(left) = self.left_branch.as_mut() {
            left.started = true;
        }
    }

    pub fn merge_landed(&mut self) {
        self.pending_merge = None;
        self.merge_retry = None;
        self.merge_turn = None;
        self.heavy_bypasses = 0;
    }

    pub fn conflicted(&mut self, conflict: UpdateConflict) {
        self.update_conflict = Some(conflict);
        self.merge_turn = None;
    }

    /// Why this PR head must be fixed before it can land, when its batch or the check right before the merge failed.
    pub fn failed_landing(&self, pr: &HostPr) -> Option<String> {
        let batch = self.batch_mark.as_ref().and_then(|m| m.failed_at(&pr.head_sha));
        let retry = self.merge_retry.as_ref().filter(|r| r.fix && r.is_for(pr));
        batch
            .map(|batch| format!("checks failed in batch {batch}"))
            .or_else(|| retry.map(|r| r.reason.clone()))
    }
}
