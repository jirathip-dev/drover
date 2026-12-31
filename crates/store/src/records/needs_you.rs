use super::mirror::PushReason;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NeedKind {
    Ask,
    StuckLane,
    Mirror,
    Backup,
}

impl NeedKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::StuckLane => "stuck-lane",
            Self::Mirror => "mirror",
            Self::Backup => "backup",
        }
    }
}

/// One thing that waits for the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedItem {
    /// Stays the same while the problem lasts.
    pub id: String,
    pub kind: NeedKind,
    /// The repo, or [`FLEET_SCOPE`](crate::model::FLEET_SCOPE) for a full disk or a failing backup.
    pub repo: String,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
    pub title: String,
    /// When the problem began, in Unix seconds.
    pub since: i64,
    /// The agent that works on it, when there is one.
    pub agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneProgress {
    pub fingerprint: String,
    pub since: i64,
    pub seen_at: i64,
    pub prodded_at: Option<i64>,
}

impl LaneProgress {
    pub fn moved(&self, fingerprint: &str, now: i64, stall_secs: i64) -> bool {
        let prodded = self.prodded_at.is_some_and(|at| now.saturating_sub(at) < stall_secs);
        self.fingerprint != fingerprint && !prodded
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushFailure {
    pub seq: i64,
    pub at: i64,
    pub sha: Option<String>,
    pub reason: PushReason,
    /// `no` or `unknown` when the push got no answer: whether the mirror was read afterwards and lacked the commit.
    pub landed: Option<String>,
}

impl PushFailure {
    pub fn is_leak_refusal(&self) -> bool {
        self.reason == PushReason::LeakRefused
    }

    pub fn is_unconfirmed(&self) -> bool {
        match self.landed.as_deref() {
            Some(landed) => landed == "unknown",
            None => self.reason == PushReason::NoAnswer,
        }
    }
}
