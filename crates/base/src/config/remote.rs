use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteHostConfig {
    /// Explicit host check names that must pass before merging on host-CI repos (GitHub/Azure).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_checks: Vec<String>,
    /// Let a `required_checks` entry count as passed when the host skipped it (default: false).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_skipped_checks: bool,
    /// Extra repo-relative CI/policy paths that require owner approval before merging on host-CI repos.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_ci_paths: Vec<String>,
    /// Authors whose PRs Drover may adopt on remote hosts (in addition to repo slug owner and agent).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_authors: Vec<String>,
    /// Have Drover leak-scan, push, and open PRs after impl/fix lanes finish (default: true on GitHub/Azure, false on Anvil/Forgejo).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drover_push: Option<bool>,
    /// Seconds to cache remote host GET/GraphQL reads before revalidating with `ETag` (default: 15).
    #[serde(default = "default_poll_ttl_secs")]
    pub poll_ttl_secs: u64,
    /// Per-request HTTP timeout in seconds when talking to this repo's host (default: 15).
    #[serde(default = "default_host_timeout_secs")]
    pub host_timeout_secs: u64,
    /// Long commands of this repo's lanes that `runners` may run on another machine, such as `nextest` or `cargo test` (default: none). Needs `heavy_commands` and `[check_runner.runners]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub heavy_remote: Vec<String>,
}

impl Default for RemoteHostConfig {
    fn default() -> Self {
        Self {
            required_checks: Vec::new(),
            allow_skipped_checks: false,
            protected_ci_paths: Vec::new(),
            trusted_authors: Vec::new(),
            drover_push: None,
            poll_ttl_secs: default_poll_ttl_secs(),
            host_timeout_secs: default_host_timeout_secs(),
            heavy_remote: Vec::new(),
        }
    }
}

fn default_poll_ttl_secs() -> u64 {
    15
}

fn default_host_timeout_secs() -> u64 {
    15
}
