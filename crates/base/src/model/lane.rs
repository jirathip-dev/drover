use super::WorkflowState;
use serde::{Deserialize, Serialize};

/// The step that failed when Drover could not start a lane or a check of one issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaneStep {
    Worktree,
    Lane,
}

/// How often one step failed in a row, the newest error, and when Drover tries again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneError {
    pub error: String,
    pub tries: u32,
    pub pause_secs: i64,
    /// Unix timestamp (seconds) before which Drover does not try again.
    pub retry_at: i64,
}

impl LaneError {
    pub fn note(&self, step: LaneStep) -> String {
        let what = match step {
            LaneStep::Worktree => "preparing the checkout",
            LaneStep::Lane => "starting a lane",
        };
        format!(
            "{what} failed (try {}, next after {}s): {}",
            self.tries, self.pause_secs, self.error
        )
    }
}

impl WorkflowState {
    pub fn lane_started(&mut self, cloud: bool) {
        self.stall_retry = None;
        self.lane_errors.clear();
        self.cloud_lane = cloud;
        self.cloud_tried |= cloud;
        self.cloud_late &= !cloud;
        self.cloud_unclosed = None;
        self.stopping = None;
    }

    pub fn clear_impl_retry(&mut self) {
        self.impl_attempts = 0;
        self.impl_retry_after = None;
        self.impl_started_at = None;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneInfo {
    pub name: String,
    pub repo: Option<String>,
    pub issue: Option<u64>,
    pub role: Option<String>,
    pub state: String,
    pub cwd: String,
    pub exit: Option<i32>,
    pub acp: Option<String>,
    /// The Shed account the lane runs on, when it was started on one by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The active ACP model id/name reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The name of `model` on the agent's own model menu, exactly as Shed reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    /// The active ACP reasoning/thinking effort reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// When the lane started or entered its current state, unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    /// Output tokens per generating second reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tok_s: Option<u64>,
    /// Process tree resident memory in bytes reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_bytes: Option<u64>,
    /// Process tree CPU usage in percent of one core reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<u64>,
    /// Git branch the lane is working on, from its queue row or spawn event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Pull request number linked to this lane, from its queue row or spawn event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    /// The lane's turn ended while a task it started still runs, so it stays live for a limited time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// The lane runs on a throwaway cloud VM instead of this host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloud: bool,
    /// The machine a live lane runs on. Filled in status only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_on: Option<super::RunsOn>,
    /// Why the agent's last turn did not finish, such as a provider error. Its result is not complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_error: Option<String>,
}

impl LaneInfo {
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(
            self.state.as_str(),
            "starting" | "running" | "working" | "blocked" | "waiting-approval" | "rate-limited"
        )
    }

    #[must_use]
    pub fn turn_failure(&self) -> Option<&str> {
        let errored = (self.state == "error").then_some("the lane reported an error");
        self.turn_error.as_deref().or(errored)
    }
}
