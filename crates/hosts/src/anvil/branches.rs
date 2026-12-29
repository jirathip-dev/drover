use super::AnvilHost;
use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Deserialize)]
struct Branch {
    name: String,
    sha: String,
}

impl AnvilHost {
    /// The commit `branch` points at, or `None` when the repo has no such branch.
    pub fn branch_sha(&self, branch: &str) -> Result<Option<String>> {
        let listed = self.request("GET", &format!("/repos/{}/branches", self.repo_name()), None)?;
        let branches: Vec<Branch> = serde_json::from_value(listed).context("parsing anvil branches JSON")?;
        Ok(branches.into_iter().find(|b| b.name == branch).map(|b| b.sha))
    }
}
