use super::{CheckRunInfo, CheckState, HistoryBundle, HostComment, HostIssue, HostPr, ImportSummary, PendingMerge};
use crate::config::RepoConfig;
use anyhow::{ensure, Result};
use drover_hosts::{MayMerge, RepoHost};
use std::sync::Arc;

struct PublicTracker {
    host: Arc<dyn RepoHost>,
    cfg: RepoConfig,
}

/// `host` as Drover may write to it: a public tracker gets every text without the private names of `cfg`, and nothing while these cannot be read.
pub fn without_private_names(host: Arc<dyn RepoHost>, cfg: &RepoConfig) -> Arc<dyn RepoHost> {
    if !cfg.has_public_tracker() {
        return host;
    }
    Arc::new(PublicTracker { host, cfg: cfg.clone() })
}

impl PublicTracker {
    fn mask(&self, text: &str) -> Result<String> {
        self.cfg.mask_for_tracker(text)
    }

    fn check_labels(&self, labels: &[String]) -> Result<()> {
        for label in labels {
            ensure!(
                self.mask(label)? == *label,
                "a label holds a private name and the tracker is public, so nothing was sent"
            );
        }
        Ok(())
    }
}

macro_rules! pass_on {
    ($(fn $call:ident(&$me:ident $(, $arg:ident: $kind:ty)*) -> $out:ty;)+) => {
        $(fn $call(&$me $(, $arg: $kind)*) -> $out { $me.host.$call($($arg),*) })+
    };
}

impl RepoHost for PublicTracker {
    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue> {
        self.check_labels(labels)?;
        self.host.create_issue(&self.mask(title)?, &self.mask(body)?, labels)
    }

    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        self.host.comment_issue(number, &self.mask(body)?)
    }

    fn comment_issue_in_parts(&self, number: u64, body: &str) -> Result<()> {
        self.host.comment_issue_in_parts(number, &self.mask(body)?)
    }

    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
        self.host.edit_issue_body(number, &self.mask(body)?)
    }

    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
        self.check_labels(labels)?;
        self.host.add_labels(number, labels)
    }

    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        self.host.create_pr(&self.mask(title)?, &self.mask(body)?, head, base)
    }

    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        let title = title.map(|t| self.mask(t)).transpose()?;
        let body = body.map(|b| self.mask(b)).transpose()?;
        self.host.edit_pr(pr_number, title.as_deref(), body.as_deref())
    }

    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()> {
        self.host
            .post_commit_status(sha, state, context, &self.mask(description)?)
    }

    pass_on! {
        fn provider_name(&self) -> &'static str;
        fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>>;
        fn list_all_open_issues(&self) -> Result<Vec<HostIssue>>;
        fn list_all_issues(&self) -> Result<Vec<HostIssue>>;
        fn get_issue(&self, number: u64) -> Result<HostIssue>;
        fn list_issue_comments(&self, number: u64) -> Result<Vec<HostComment>>;
        fn comment_max_bytes(&self) -> Option<usize>;
        fn close_issue(&self, number: u64) -> Result<()>;
        fn reopen_issue(&self, number: u64) -> Result<()>;
        fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>>;
        fn list_open_prs(&self) -> Result<Vec<HostPr>>;
        fn list_all_prs(&self) -> Result<Vec<HostPr>>;
        fn get_pr(&self, number: u64) -> Result<HostPr>;
        fn get_pr_fresh(&self, number: u64) -> Result<HostPr>;
        fn list_pr_comments(&self, number: u64) -> Result<Vec<HostComment>>;
        fn unread_history(&self) -> &'static [&'static str];
        fn mark_pr_ready(&self, pr_number: u64) -> Result<()>;
        fn close_pr(&self, pr_number: u64) -> Result<bool>;
        fn pr_diff(&self, number: u64) -> Result<String>;
        fn pr_changed_files(&self, number: u64) -> Result<Vec<String>>;
        fn pr_checks(&self, pr: &HostPr) -> Result<CheckState>;
        fn pr_check_runs(&self, pr: &HostPr) -> Result<Vec<CheckRunInfo>>;
        fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()>;
        fn merge_commit(&self, pr_number: u64) -> Result<Option<String>>;
        fn confirmed_merge_commit(&self, target: &PendingMerge) -> Result<Option<String>>;
        fn import_history(&self, bundle: &HistoryBundle, skip_existing: bool) -> Result<Option<ImportSummary>>;
    }

    fn invalidate_cache(&self) {
        self.host.invalidate_cache();
    }
}

#[cfg(test)]
mod tests;
