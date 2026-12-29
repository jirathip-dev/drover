use super::RepoConfig;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

/// What `resolve_cmd` may take and which files it rebuilds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebuildConfig {
    /// Seconds one `resolve_cmd` run may take before it counts as failed (default: 300).
    #[serde(default = "default_resolve_timeout_secs")]
    pub resolve_timeout_secs: u64,
    /// Files `resolve_cmd` rebuilds, as paths from the top of the repo. Two PRs that conflict only in these do not hold each other.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolve_files: Vec<String>,
}

impl Default for RebuildConfig {
    fn default() -> Self {
        Self {
            resolve_timeout_secs: default_resolve_timeout_secs(),
            resolve_files: Vec::new(),
        }
    }
}

fn default_resolve_timeout_secs() -> u64 {
    300
}

pub(super) fn validate(name: &str, repo: &RepoConfig) -> Result<()> {
    ensure!(
        repo.resolve_cmd.as_ref().is_none_or(|cmd| !cmd.trim().is_empty()),
        "repo.{name}.resolve_cmd is empty; remove it to send conflicts to a fix lane"
    );
    ensure!(
        repo.rebuild.resolve_timeout_secs > 0,
        "repo.{name}.resolve_timeout_secs must be greater than 0"
    );
    ensure!(
        repo.rebuild.resolve_files.is_empty() || repo.resolve_cmd.is_some(),
        "repo.{name}.resolve_files needs resolve_cmd, the command that rebuilds them"
    );
    for file in &repo.rebuild.resolve_files {
        ensure!(
            file.split('/').all(|part| !matches!(part, "" | "." | "..")),
            "repo.{name}.resolve_files: `{file}` must be a path from the top of the repo, such as `gen/list.txt`"
        );
    }
    Ok(())
}
