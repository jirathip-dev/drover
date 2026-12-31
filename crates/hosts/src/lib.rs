pub mod anvil;
pub mod azure;
pub mod cache;
mod comment;
pub mod fake;
pub mod fetch;
pub mod forgejo;
pub mod github;
pub mod http;
mod login;
pub mod model;
pub mod time;

use anyhow::Result;
pub use drover_laws::merge::MayMerge;
use model::{
    CheckRunInfo, CheckState, HistoryBundle, HostComment, HostConfig, HostIssue, HostPr, ImportSummary, PendingMerge,
    ProviderKind,
};
use serde_json::Value;

pub use cache::{invalidate_shared_cache, HostCache};
pub use http::{is_refused, is_temporary, may_have_arrived};
pub use model::{evaluate_check_runs, evaluate_drover_check_runs, evaluate_required_checks};
pub use time::{civil_date, days_from_civil, format_utc_timestamp, parse_rfc3339, parse_timestamp};

pub trait RepoHost: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>>;
    fn list_all_open_issues(&self) -> Result<Vec<HostIssue>> {
        self.list_issues(true)
    }
    fn list_all_issues(&self) -> Result<Vec<HostIssue>> {
        self.list_issues(false)
    }
    fn get_issue(&self, number: u64) -> Result<HostIssue>;
    fn list_issue_comments(&self, _number: u64) -> Result<Vec<HostComment>> {
        Ok(Vec::new())
    }
    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue>;
    fn comment_issue(&self, number: u64, body: &str) -> Result<()>;
    fn comment_max_bytes(&self) -> Option<usize> {
        None
    }
    fn comment_issue_in_parts(&self, number: u64, body: &str) -> Result<()> {
        comment::parts(body, self.comment_max_bytes())
            .iter()
            .try_for_each(|part| self.comment_issue(number, part))
    }
    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()>;
    fn close_issue(&self, number: u64) -> Result<()>;
    fn reopen_issue(&self, number: u64) -> Result<()> {
        anyhow::bail!("{} cannot reopen issue #{number}", self.provider_name())
    }
    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()>;

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>>;
    fn list_open_prs(&self) -> Result<Vec<HostPr>> {
        self.list_prs(true)
    }
    fn list_all_prs(&self) -> Result<Vec<HostPr>> {
        self.list_prs(false)
    }
    fn get_pr(&self, number: u64) -> Result<HostPr>;
    fn get_pr_fresh(&self, number: u64) -> Result<HostPr> {
        self.invalidate_cache();
        self.get_pr(number)
    }
    fn list_pr_comments(&self, _number: u64) -> Result<Vec<HostComment>> {
        Ok(Vec::new())
    }
    fn unread_history(&self) -> &'static [&'static str] {
        &[]
    }
    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr>;
    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()>;
    fn mark_pr_ready(&self, pr_number: u64) -> Result<()>;
    fn close_pr(&self, _pr_number: u64) -> Result<bool> {
        Ok(false)
    }
    fn pr_diff(&self, number: u64) -> Result<String>;
    fn pr_changed_files(&self, number: u64) -> Result<Vec<String>> {
        anyhow::bail!("{} cannot list the files of PR #{number}", self.provider_name())
    }
    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState>;
    fn pr_check_runs(&self, pr: &HostPr) -> Result<Vec<CheckRunInfo>> {
        if let Some(runs) = &pr.checks {
            return Ok(runs.clone());
        }
        let state = self.pr_checks(pr)?;
        if state == CheckState::None {
            return Ok(Vec::new());
        }
        Ok(vec![CheckRunInfo {
            name: "host/checks".into(),
            state,
            conclusion: None,
            details_url: None,
        }])
    }
    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()>;
    fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()>;
    fn merge_commit(&self, _pr_number: u64) -> Result<Option<String>> {
        Ok(None)
    }
    fn confirmed_merge_commit(&self, _target: &PendingMerge) -> Result<Option<String>> {
        Ok(None)
    }
    fn invalidate_cache(&self) {}
    fn import_history(&self, _bundle: &HistoryBundle, _skip_existing: bool) -> Result<Option<ImportSummary>> {
        Ok(None)
    }
}

pub fn build_host(cfg: &HostConfig) -> Result<Box<dyn RepoHost>> {
    match cfg.provider {
        ProviderKind::Anvil => Ok(Box::new(anvil::AnvilHost::from_config(cfg)?)),
        ProviderKind::Forgejo => Ok(Box::new(forgejo::ForgejoHost::from_config(cfg)?)),
        ProviderKind::Github => Ok(Box::new(github::GithubHost::from_config(cfg)?)),
        ProviderKind::Azure => Ok(Box::new(azure::AzureHost::from_config(cfg)?)),
    }
}

/// Prefetch `list_open_prs` concurrently across multiple remote hosts so the serial drive loop hits warm caches in <1 ms.
pub fn prefetch_open_prs(configs: &[HostConfig], max_parallel: usize) {
    if configs.is_empty() {
        return;
    }
    let limit = max_parallel.clamp(1, 8);
    let mut handles = Vec::new();
    for chunk in configs.chunks(limit) {
        for cfg in chunk {
            let cfg = cfg.clone();
            handles.push(std::thread::spawn(move || {
                if let Ok(host) = build_host(&cfg) {
                    drop(host.list_open_prs());
                }
            }));
        }
        for h in handles.drain(..) {
            drop(h.join());
        }
    }
}

pub(crate) fn pr_edit_payload(title: Option<&str>, body: Option<&str>) -> Value {
    let mut obj = serde_json::Map::new();
    if let Some(b) = body {
        obj.insert("body".into(), Value::from(b));
    }
    if let Some(t) = title {
        obj.insert("title".into(), Value::from(t));
    }
    Value::Object(obj)
}

pub(crate) fn map_rest_comment(id: u64, author: Option<String>, body: Option<String>, created_at: &str) -> HostComment {
    HostComment {
        id,
        author: author.unwrap_or_default(),
        body: body.unwrap_or_default(),
        created_at: parse_rfc3339(created_at).unwrap_or(0),
    }
}

pub fn collect_pages<T>(key: impl Fn(&T) -> u64, mut fetch: impl FnMut(u32) -> Result<Vec<T>>) -> Result<Vec<T>> {
    let mut out: Vec<T> = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut page = 1u32;
    loop {
        let items = fetch(page)?;
        let fresh: Vec<T> = items.into_iter().filter(|i| seen.insert(key(i))).collect();
        if fresh.is_empty() {
            return Ok(out);
        }
        out.extend(fresh);
        page = page
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("host listing has too many pages"))?;
    }
}

#[cfg(test)]
mod test_http;

#[cfg(test)]
mod tests {
    use super::model::{HostConfig, MergeDeferred, MergeRefused, ProviderKind};
    use super::test_http::{merge_of, serve, NO_ANSWER};
    use super::{build_host, collect_pages, is_refused, is_temporary, pr_edit_payload, RepoHost};
    use anyhow::{Context, Result};
    use serde_json::json;

    fn host_at(provider: ProviderKind, base: String) -> Result<Box<dyn RepoHost>> {
        build_host(&HostConfig {
            provider,
            slug: "o/r".into(),
            api_url: Some(base),
            web_base: "https://example.com/o/r".into(),
            token: Some("test-token".into()),
            poll_ttl_secs: 60,
            timeout_secs: 5,
        })
    }

    #[test]
    fn only_a_passing_error_on_a_pr_edit_is_temporary_on_every_host() -> Result<()> {
        for provider in [
            ProviderKind::Anvil,
            ProviderKind::Forgejo,
            ProviderKind::Github,
            ProviderKind::Azure,
        ] {
            for (status, body, temporary) in [
                (NO_ANSWER, "", true),
                (429, "slow down", true),
                (503, "the upstream failed (HTTP 404)", true),
                (422, "HTTP 503: the timeout field timed out", false),
                (403, "not permitted", false),
            ] {
                let (base, _) = serve(move |_| (status, body.to_string()))?;
                let edited = host_at(provider, base)?.edit_pr(7, None, Some("new"));
                let error = edited.err().context("the edit was believed")?;
                assert_eq!(is_temporary(&error), temporary, "{provider:?} HTTP {status}: {error:#}");
                assert_eq!(is_refused(&error), !temporary, "{provider:?} HTTP {status}: {error:#}");
            }
        }
        let limited = anyhow::anyhow!("GitHub rate-limited (HTTP 403): wait");
        assert!(is_temporary(&limited));
        let unclear = anyhow::anyhow!("host refused editing PR #2");
        assert!(!is_temporary(&unclear) && !is_refused(&unclear) && !is_refused(&limited));
        for clear in [404, 410] {
            assert!(is_refused(&anyhow::anyhow!(
                "anvil HTTP {clear} on GET /prs/2: no such PR"
            )));
        }
        Ok(())
    }

    #[test]
    fn a_merge_with_no_clear_answer_is_unconfirmed_on_every_remote_host() -> Result<()> {
        let (target, grant) = merge_of(7, &"b".repeat(40))?;
        for provider in [ProviderKind::Github, ProviderKind::Azure, ProviderKind::Forgejo] {
            for (status, body) in [(NO_ANSWER, ""), (429, "slow down"), (502, "bad gateway")] {
                let (base, seen) = serve(move |_| (status, body.to_string()))?;
                let host = host_at(provider, base)?;
                let error = host.merge_pr(&target, &grant).err().context("the merge was believed")?;
                assert!(error.is::<MergeDeferred>(), "{provider:?} HTTP {status}: {error:#}");
                assert_eq!(seen.count("/7"), 1, "{provider:?} sent the merge again");
            }
        }
        Ok(())
    }

    #[test]
    fn bug_354_only_a_busy_anvil_pr_leaves_the_merge_outcome_open() -> Result<()> {
        let (target, grant) = merge_of(7, &"b".repeat(40))?;
        for (detail, open) in [
            ("PR demo #7 is busy: timed out after 5000ms waiting for PR lock", true),
            ("PR demo #7 is busy: lock is already held by an enclosing merge", true),
            ("PR head changed since review or checks, refresh before merging", false),
            ("base branch moved or was deleted during the merge, retry", false),
        ] {
            let (base, _) = serve(move |_| (409, json!({ "error": detail }).to_string()))?;
            let host = host_at(ProviderKind::Anvil, base)?;
            let error = host.merge_pr(&target, &grant).err().context("the merge was believed")?;
            assert_eq!(error.is::<MergeDeferred>(), open, "{detail}: {error:#}");
            assert_eq!(error.is::<MergeRefused>(), !open, "{detail}: {error:#}");
        }
        Ok(())
    }

    #[test]
    fn bug_361_anvil_says_when_a_pr_has_nothing_to_merge() -> Result<()> {
        let (target, grant) = merge_of(7, &"b".repeat(40))?;
        for (detail, empty) in [
            ("squashing `drover/issue-12` into staging: no changes to squash", true),
            ("required check drover/checks failed", false),
        ] {
            let (base, _) = serve(move |_| (400, json!({ "error": detail }).to_string()))?;
            let refused = host_at(ProviderKind::Anvil, base)?.merge_pr(&target, &grant).err();
            let refused = refused.as_ref().and_then(|e| e.downcast_ref::<MergeRefused>());
            assert_eq!(refused.map(|r| r.empty), Some(empty), "{detail}");
        }
        Ok(())
    }

    #[test]
    fn bug_354_forgejo_names_the_head_branch_of_a_pr_after_the_branch_is_deleted() -> Result<()> {
        for (shown, label, branch) in [
            ("refs/pull/7/head", "drover/batch-1", "drover/batch-1"),
            ("refs/pull/7/head", "", "refs/pull/7/head"),
            ("drover/batch-1", "o:drover/batch-1", "drover/batch-1"),
        ] {
            let pr = json!({
                "number": 7, "title": "batch", "body": "", "state": "closed", "merged": true,
                "head": { "ref": shown, "label": label, "sha": "aaaa", "repo_id": 1 },
                "base": { "ref": "staging", "sha": "bbbb", "repo_id": 1 }
            });
            let (base, _) = serve(move |_| (200, pr.to_string()))?;
            let pr = host_at(ProviderKind::Forgejo, base)?.get_pr(7)?;
            assert_eq!((pr.head_branch.as_str(), pr.state.as_str()), (branch, "merged"));
            assert!(pr.same_repo);
        }
        Ok(())
    }

    #[test]
    fn a_fresh_pr_read_skips_the_cached_answer_on_every_remote_host() -> Result<()> {
        for provider in [ProviderKind::Github, ProviderKind::Azure, ProviderKind::Forgejo] {
            let (base, seen) = serve({
                let asked = std::sync::atomic::AtomicUsize::new(0);
                move |_| {
                    let asked = asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(head) = ["old", "new"].get(asked) else {
                        return (502, "down".into());
                    };
                    let pr = json!({
                        "number": 7, "title": "t", "body": "", "state": "open",
                        "head": { "ref": "b", "label": "", "sha": head }, "base": { "ref": "staging", "sha": "c" },
                        "pullRequestId": 7, "status": "active", "lastMergeSourceCommit": { "commitId": head }
                    });
                    (200, pr.to_string())
                }
            })?;
            let host = host_at(provider, base)?;
            let heads = [host.get_pr(7)?, host.get_pr(7)?, host.get_pr_fresh(7)?].map(|pr| pr.head_sha);
            assert_eq!(heads, ["old", "old", "new"], "{provider:?}");
            assert!(
                host.get_pr_fresh(7).is_err(),
                "{provider:?}: an old answer for a failed read"
            );
            assert_eq!(seen.count("GET "), 3, "{provider:?}");
        }
        Ok(())
    }

    #[test]
    fn a_merge_deletes_its_head_branch_unless_it_is_protected() -> Result<()> {
        let (mut target, grant) = merge_of(7, &"b".repeat(40))?;
        for (branch, deleted) in [("drover/issue-12", 1), ("main", 0), ("master", 0), ("promote/abc", 0)] {
            target.branch = branch.into();
            for (provider, sign) in [
                (ProviderKind::Github, "DELETE "),
                (ProviderKind::Azure, r#""deleteSourceBranch":true"#),
                (ProviderKind::Forgejo, r#""delete_branch_after_merge":true"#),
            ] {
                let (base, seen) = serve(|_| (200, r#"{"merged":true}"#.into()))?;
                drop(host_at(provider, base)?.merge_pr(&target, &grant));
                assert_eq!(seen.count("/7"), if provider == ProviderKind::Azure { 2 } else { 1 });
                assert_eq!(seen.count(sign), deleted, "{provider:?} {branch}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_pr_edit_sends_the_title_only_when_given() {
        assert_eq!(pr_edit_payload(None, Some("b")), json!({ "body": "b" }));
        assert_eq!(
            pr_edit_payload(Some("t"), Some("")),
            json!({ "body": "", "title": "t" })
        );
        assert_eq!(pr_edit_payload(Some("t"), None), json!({ "title": "t" }));
    }

    #[test]
    fn collects_every_page_past_the_first_hundred() -> Result<()> {
        let all: Vec<u32> = (1..=230).collect();
        let pages = |page: u32| -> Result<Vec<u32>> {
            let start = usize::try_from(page.saturating_sub(1))?.saturating_mul(50);
            Ok(all.iter().skip(start).take(50).copied().collect())
        };
        let key = |n: &u32| u64::from(*n);
        assert_eq!(collect_pages(key, pages)?, all);
        assert_eq!(collect_pages(key, |_| Ok(vec![1, 2, 3]))?, vec![1, 2, 3]);
        assert!(collect_pages(key, |_| -> Result<Vec<u32>> { Err(anyhow::anyhow!("down")) }).is_err());
        Ok(())
    }
}
