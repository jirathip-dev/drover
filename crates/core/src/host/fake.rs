use crate::host::RepoHost;
use crate::model::{CheckState, HostIssue, HostPr, PendingMerge};
use anyhow::{anyhow, Result};
use drover_laws::merge::MayMerge;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

#[derive(Debug, Default)]
pub struct FakeState {
    pub next_number: u64,
    pub issues: BTreeMap<u64, HostIssue>,
    pub prs: BTreeMap<u64, HostPr>,
    pub diffs: BTreeMap<u64, String>,
    pub checks: BTreeMap<String, CheckState>,
    pub comments: Vec<(u64, String)>,
    pub merged_prs: Vec<(u64, String)>,
    /// Issues whose `get_issue` fails, as a host outage would.
    pub fail_get_issue: BTreeSet<u64>,
    /// PRs whose `get_pr` fails, as a host outage would.
    pub fail_get_pr: BTreeSet<u64>,
    /// Issues whose `close_issue` fails, as a host outage would.
    pub fail_close_issue: BTreeSet<u64>,
    /// Titles whose `create_issue` fails, as a host outage would.
    pub fail_create_issue: BTreeSet<String>,
    /// `create_issue` fails for titles containing this.
    pub fail_issue_title: Option<String>,
    /// When set, `list_prs` fails, as a host outage would.
    pub fail_list_prs: bool,
    /// Issues whose `edit_issue_body` fails, as a host outage would.
    pub fail_edit_issue: BTreeSet<u64>,
    /// PRs whose `edit_pr` fails, as an Anvil without PR edit would.
    pub fail_update_pr: BTreeSet<u64>,
    /// Every PR edit, in order: PR number, new title and new body (each if given).
    pub pr_edits: Vec<(u64, Option<String>, Option<String>)>,
    /// PRs whose `mark_pr_ready` fails, as a host error or unsupported endpoint would.
    pub fail_mark_ready: BTreeSet<u64>,
    /// PRs whose `mark_pr_ready` returns `Ok(())` without clearing `draft`, simulating a host that quietly ignores it.
    pub ignore_mark_ready: BTreeSet<u64>,
    /// PR numbers marked ready for review via `mark_pr_ready`, in order.
    pub marked_ready: Vec<u64>,
    /// The host can close a PR without merging it.
    pub closes_prs: bool,
    pub defer_merge: Option<String>,
    pub refuse_merge: Option<String>,
    /// `merge_pr` answers like a stale PR head: the PR needs the integration branch first.
    pub stale_merge: Option<String>,
    /// Number of `merge_pr` calls observed.
    pub merge_calls: usize,
    pub lose_merge_response: bool,
    /// When set, `create_issue` files the issue and then fails, as a lost response would.
    pub lose_create_response: bool,
    /// The commit each merged PR landed as.
    pub merge_commits: BTreeMap<u64, String>,
    /// When set, `post_commit_status` fails, as a host outage would.
    pub fail_commit_status: bool,
    /// When set, `merge_pr` fails with this error, as a merge conflict would.
    pub fail_merge: Option<String>,
    /// Number of `pr_checks` calls observed.
    pub pr_checks_calls: usize,
    /// Optional cap on the number of most-recent PRs returned by `list_prs`, simulating a bounded host page.
    pub list_prs_limit: Option<usize>,
    /// Number of times `list_prs` was invoked on this fake host.
    pub list_prs_calls: usize,
    /// Number of times `list_open_prs` was invoked on this fake host.
    pub list_open_prs_calls: usize,
}

#[derive(Clone, Default)]
pub struct FakeHost {
    pub state: Arc<Mutex<FakeState>>,
}

impl FakeHost {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                next_number: 1,
                ..FakeState::default()
            })),
        }
    }

    pub fn with_state<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> Result<R> {
        let mut guard = self.state.lock().map_err(|_| anyhow!("fake host lock poisoned"))?;
        Ok(f(&mut guard))
    }
}

impl RepoHost for FakeHost {
    fn provider_name(&self) -> &'static str {
        "fake"
    }

    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>> {
        self.with_state(|s| {
            s.issues
                .values()
                .filter(|i| !open_only || i.state == "open")
                .cloned()
                .collect()
        })
    }

    fn get_issue(&self, number: u64) -> Result<HostIssue> {
        self.with_state(|s| {
            if s.fail_get_issue.contains(&number) {
                return Err(anyhow!("host unavailable fetching issue #{number}"));
            }
            s.issues
                .get(&number)
                .cloned()
                .ok_or_else(|| anyhow!("issue #{number} not found"))
        })?
    }

    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue> {
        self.with_state(|s| {
            if s.fail_create_issue.contains(title) {
                return Err(anyhow!("fake host: create_issue {title} failed"));
            }
            if s.fail_issue_title.as_deref().is_some_and(|f| title.contains(f)) {
                return Err(anyhow!("fake create_issue failure for `{title}`"));
            }
            let n = s.next_number.max(1);
            s.next_number = n + 1;
            let issue = HostIssue {
                number: n,
                title: title.to_string(),
                body: body.to_string(),
                state: "open".into(),
                labels: labels.to_vec(),
                url: format!("https://fake.local/repo/issues/{n}"),
                created_at: crate::db::Store::now_ts(),
            };
            s.issues.insert(n, issue.clone());
            if s.lose_create_response {
                return Err(anyhow!("fake host: lost the create_issue response"));
            }
            Ok(issue)
        })?
    }

    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        self.with_state(|s| {
            s.comments.push((number, body.to_string()));
        })
    }

    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
        self.with_state(|s| {
            if s.fail_edit_issue.contains(&number) {
                return Err(anyhow!("host unavailable editing issue #{number}"));
            }
            if let Some(i) = s.issues.get_mut(&number) {
                i.body = body.to_string();
            }
            Ok(())
        })?
    }

    fn close_issue(&self, number: u64) -> Result<()> {
        self.with_state(|s| {
            if s.fail_close_issue.contains(&number) {
                return Err(anyhow!("host unavailable closing issue #{number}"));
            }
            if let Some(i) = s.issues.get_mut(&number) {
                i.state = "closed".into();
            }
            Ok(())
        })?
    }

    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
        self.with_state(|s| {
            let issue = s
                .issues
                .get_mut(&number)
                .ok_or_else(|| anyhow!("issue #{number} not found"))?;
            for l in labels {
                if !issue.labels.contains(l) {
                    issue.labels.push(l.clone());
                }
            }
            Ok(())
        })?
    }

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
        let failed = self.with_state(|s| {
            s.list_prs_calls += 1;
            s.fail_list_prs
        })?;
        if failed {
            return Err(anyhow!("fake PR listing failed"));
        }
        self.with_state(|s| {
            let mut prs: Vec<HostPr> = s
                .prs
                .values()
                .filter(|p| !open_only || p.state == "open")
                .cloned()
                .collect();
            if let Some(limit) = s.list_prs_limit {
                if prs.len() > limit {
                    let keep_from = prs.len().saturating_sub(limit);
                    prs = prs.split_off(keep_from);
                }
            }
            prs
        })
    }

    fn list_open_prs(&self) -> Result<Vec<HostPr>> {
        let failed = self.with_state(|s| {
            s.list_open_prs_calls += 1;
            s.fail_list_prs
        })?;
        if failed {
            return Err(anyhow!("fake PR listing failed"));
        }
        self.with_state(|s| {
            s.prs
                .values()
                .filter(|p| p.state.eq_ignore_ascii_case("open"))
                .cloned()
                .collect()
        })
    }

    fn get_pr(&self, number: u64) -> Result<HostPr> {
        self.with_state(|s| {
            if s.fail_get_pr.contains(&number) {
                return Err(anyhow!("host unavailable fetching PR #{number}"));
            }
            s.prs
                .get(&number)
                .cloned()
                .ok_or_else(|| anyhow!("PR #{number} not found"))
        })?
    }

    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        self.with_state(|s| {
            let n = s.next_number.max(1);
            s.next_number = n + 1;
            let sha = format!("{n:040x}");
            let pr = HostPr {
                number: n,
                issue: None,
                title: title.to_string(),
                body: body.to_string(),
                state: "open".into(),
                head_branch: head.to_string(),
                head_sha: sha,
                base_branch: base.to_string(),
                same_repo: true,
                mergeable: true,
                draft: false,
                url: format!("https://fake.local/repo/pulls/{n}"),
                author: None,
                updated_at: crate::db::Store::now_ts(),
            };
            s.prs.insert(n, pr.clone());
            pr
        })
    }

    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        self.with_state(|s| {
            if s.fail_update_pr.contains(&pr_number) {
                return Err(anyhow!("host refused editing PR #{pr_number}"));
            }
            let pr = s
                .prs
                .get_mut(&pr_number)
                .ok_or_else(|| anyhow!("PR #{pr_number} not found"))?;
            if let Some(b) = body {
                pr.body = b.to_string();
            }
            if let Some(t) = title {
                pr.title = t.to_string();
            }
            s.pr_edits
                .push((pr_number, title.map(String::from), body.map(String::from)));
            Ok(())
        })?
    }

    fn mark_pr_ready(&self, pr_number: u64) -> Result<()> {
        self.with_state(|s| {
            if s.fail_mark_ready.contains(&pr_number) {
                return Err(anyhow!("host refused marking PR #{pr_number} ready"));
            }
            let ignore = s.ignore_mark_ready.contains(&pr_number);
            let pr = s
                .prs
                .get_mut(&pr_number)
                .ok_or_else(|| anyhow!("PR #{pr_number} not found"))?;
            if !ignore {
                pr.draft = false;
                pr.updated_at = crate::db::Store::now_ts();
            }
            s.marked_ready.push(pr_number);
            Ok(())
        })?
    }

    fn close_pr(&self, pr_number: u64) -> Result<bool> {
        self.with_state(|s| {
            let closes = s.closes_prs;
            if let Some(pr) = s.prs.get_mut(&pr_number).filter(|_| closes) {
                pr.state = "closed".into();
            }
            closes
        })
    }

    fn pr_diff(&self, number: u64) -> Result<String> {
        self.with_state(|s| {
            s.diffs
                .get(&number)
                .cloned()
                .unwrap_or_else(|| format!("diff --git a/file.rs b/file.rs\n+// pr #{number}\n"))
        })
    }

    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState> {
        self.with_state(|s| {
            s.pr_checks_calls += 1;
            s.checks.get(&pr.head_sha).copied().unwrap_or(CheckState::None)
        })
    }

    fn post_commit_status(&self, sha: &str, state: &str, _context: &str, _description: &str) -> Result<()> {
        let cs = match state {
            "success" => CheckState::Pass,
            "failure" | "error" => CheckState::Fail,
            "pending" => CheckState::Pending,
            _ => CheckState::None,
        };
        self.with_state(|s| {
            if s.fail_commit_status {
                return Err(anyhow!("commit status rejected"));
            }
            s.checks.insert(sha.to_string(), cs);
            Ok(())
        })?
    }

    fn merge_commit(&self, pr_number: u64) -> Result<Option<String>> {
        self.with_state(|s| s.merge_commits.get(&pr_number).cloned())
    }

    fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()> {
        let pr_number = target.pr;
        self.with_state(|s| s.merge_calls += 1)?;
        if let Some(reason) = self.with_state(|s| s.defer_merge.clone())? {
            return Err(super::MergeDeferred(reason).into());
        }
        if let Some(reason) = self.with_state(|s| s.refuse_merge.clone())? {
            return Err(super::MergeRefused { reason, refresh: false }.into());
        }
        if let Some(reason) = self.with_state(|s| s.stale_merge.clone())? {
            return Err(super::MergeRefused { reason, refresh: true }.into());
        }
        if let Some(err) = self.with_state(|s| s.fail_merge.clone())? {
            return Err(anyhow!("{err}"));
        }
        self.with_state(|s| {
            if let Some(pr) = s.prs.get_mut(&pr_number) {
                pr.state = "merged".into();
            }
            s.merged_prs.push((pr_number, grant.head().to_string()));
            if s.lose_merge_response {
                return Err(super::MergeDeferred("lost merge response".into()).into());
            }
            Ok(())
        })?
    }

    fn confirmed_merge_commit(&self, target: &PendingMerge) -> Result<Option<String>> {
        self.with_state(|s| s.merge_commits.get(&target.pr).cloned())
    }
}
