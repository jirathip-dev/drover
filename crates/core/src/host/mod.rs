pub mod anvil;
pub mod fake;
pub mod forgejo;
pub mod github;

use crate::config::{ProviderKind, RepoConfig};
use crate::model::{CheckState, HostIssue, HostPr};
use anyhow::Result;
use drover_laws::merge::MayMerge;

pub trait RepoHost: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>>;
    fn get_issue(&self, number: u64) -> Result<HostIssue>;
    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue>;
    fn comment_issue(&self, number: u64, body: &str) -> Result<()>;
    fn close_issue(&self, number: u64) -> Result<()>;

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>>;
    fn get_pr(&self, number: u64) -> Result<HostPr>;
    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr>;
    fn pr_diff(&self, number: u64) -> Result<String>;
    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState>;
    fn post_commit_status(
        &self,
        sha: &str,
        state: &str,
        context: &str,
        description: &str,
    ) -> Result<()>;
    fn merge_pr(&self, pr_number: u64, grant: &MayMerge) -> Result<()>;
}

pub fn build_host(cfg: &RepoConfig) -> Result<Box<dyn RepoHost>> {
    match cfg.provider {
        ProviderKind::Anvil => Ok(Box::new(anvil::AnvilHost::from_config(cfg)?)),
        ProviderKind::Forgejo => Ok(Box::new(forgejo::ForgejoHost::from_config(cfg)?)),
        ProviderKind::Github => Ok(Box::new(github::GithubHost::from_config(cfg)?)),
    }
}
