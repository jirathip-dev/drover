use serde::{Deserialize, Serialize};

/// Why a check runner is left out for one PR head, and until when (unix seconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerSkip {
    pub runner: crate::config::runners::RunnerName,
    pub head: String,
    pub until: i64,
    pub why: String,
}

/// The gates a remote runner passed at one PR head, body and base, and those it could not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePass {
    pub runner: crate::config::runners::RunnerName,
    pub machine: String,
    pub head: String,
    pub base: String,
    pub body_digest: String,
    pub passed: Vec<String>,
    /// Gates that already passed on this host.
    pub here: Vec<String>,
    /// Gates still to run on this host.
    pub left: Vec<String>,
}
