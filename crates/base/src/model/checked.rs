use super::HostPr;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedInput {
    pub pr: u64,
    pub head: String,
    pub branch: String,
    pub base: String,
    pub body_digest: String,
    pub command_digest: Option<String>,
    #[serde(default)]
    pub retried_unchanged: bool,
    /// A new check of this failed input has started, and none has ended with a result yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recheck_due: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
}

impl FailedInput {
    pub fn matches(&self, pr: &HostPr) -> bool {
        self.pr == pr.number && self.head == pr.head_sha && self.branch == pr.head_branch && self.base == pr.base_branch
    }

    pub fn owes_check(&self, live: &str) -> bool {
        self.recheck_due || self.body_digest != live
    }

    pub fn tried(&self, digest: &str, fingerprint: &str) -> bool {
        self.body_digest == digest || self.refused.iter().any(|f| f == fingerprint)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostErrors {
    pub head: String,
    pub tries: u32,
    /// Unix timestamp (seconds) before which Drover does not run the check again.
    pub retry_at: i64,
    pub why: String,
}
