use crate::model::{
    evaluate_check_runs, CheckRunInfo, CheckState, HistoryBundle, HostComment, HostIssue, HostPr, ImportSummary,
    MergeDeferred, MergeRefused, PendingMerge,
};
use crate::RepoHost;
use anyhow::{anyhow, Result};
use drover_laws::merge::MayMerge;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

mod forward;
pub use crate::host_calls;

fn now_ts() -> i64 {
    i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())).unwrap_or(0)
}

fn drover_runs(state: Option<CheckState>) -> Vec<CheckRunInfo> {
    match state {
        None | Some(CheckState::None) => Vec::new(),
        Some(state) => vec![CheckRunInfo {
            name: "drover/checks".into(),
            state,
            conclusion: None,
            details_url: None,
        }],
    }
}

#[derive(Debug, Default)]
pub struct FakeState {
    pub next_number: u64,
    pub issues: BTreeMap<u64, HostIssue>,
    pub prs: BTreeMap<u64, HostPr>,
    pub diffs: BTreeMap<u64, String>,
    pub changed_files: BTreeMap<u64, Vec<String>>,
    pub checks: BTreeMap<String, CheckState>,
    pub check_runs: BTreeMap<String, Vec<CheckRunInfo>>,
    pub comments: Vec<(u64, String)>,
    pub comment_max_bytes: Option<usize>,
    pub fail_comment_issue: BTreeSet<u64>,
    pub refuse_comments_after: Option<usize>,
    pub issue_comments: BTreeMap<u64, Vec<HostComment>>,
    pub pr_comments: BTreeMap<u64, Vec<HostComment>>,
    pub merged_prs: Vec<(u64, String)>,
    pub fail_get_issue: BTreeSet<u64>,
    pub fail_get_pr: BTreeSet<u64>,
    pub cached_prs: BTreeMap<u64, HostPr>,
    pub on_get_pr: Option<fn(&mut FakeState, u64) -> Result<()>>,
    pub fail_close_issue: BTreeSet<u64>,
    pub fail_reopen_issue: BTreeSet<u64>,
    pub fail_create_issue: BTreeSet<String>,
    pub fail_issue_title: Option<String>,
    pub fail_list_prs: bool,
    pub fail_list_issues: bool,
    pub fail_edit_issue: BTreeSet<u64>,
    pub fail_update_pr: BTreeSet<u64>,
    pub busy_update_pr: u32,
    pub refuse_update_pr: bool,
    pub pr_edits: Vec<(u64, Option<String>, Option<String>)>,
    pub fail_mark_ready: BTreeSet<u64>,
    pub ignore_mark_ready: BTreeSet<u64>,
    pub marked_ready: Vec<u64>,
    pub closes_prs: bool,
    pub defer_merge: Option<String>,
    pub refuse_merge: Option<String>,
    pub stale_merge: Option<String>,
    pub merged_meanwhile: bool,
    pub merge_lands_on: Option<String>,
    pub merge_shows_late: bool,
    pub merge_calls: usize,
    pub lose_merge_response: bool,
    pub lose_create_response: bool,
    pub merge_commits: BTreeMap<u64, String>,
    pub fail_commit_status: bool,
    pub fail_merge: Option<String>,
    pub pr_checks_calls: usize,
    pub fail_pr_checks: bool,
    pub list_prs_limit: Option<usize>,
    pub fail_create_pr: bool,
    pub fail_comment_lists: bool,
    pub fail_changed_files: bool,
    pub no_import: bool,
    pub list_prs_calls: usize,
    pub list_open_prs_calls: usize,
    pub cache_invalidations: usize,
    pub origin: Option<PathBuf>,
    pub imported_bundles: Vec<HistoryBundle>,
}

impl FakeState {
    fn read_heads(&mut self) {
        let Some(origin) = &self.origin else { return };
        for pr in self.prs.values_mut() {
            let branch = Path::new("refs/heads").join(&pr.head_branch);
            if let Ok(head) = std::fs::read_to_string(origin.join(branch)) {
                pr.head_sha = head.trim().to_string();
            }
        }
    }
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
            if s.fail_list_issues {
                return Err(anyhow!("host unavailable listing issues"));
            }
            Ok(s.issues
                .values()
                .filter(|i| !open_only || i.state == "open")
                .cloned()
                .collect())
        })?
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

    fn list_issue_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        self.with_state(|s| {
            if s.fail_comment_lists {
                return Err(anyhow!("host unavailable listing comments of #{number}"));
            }
            Ok(s.issue_comments.get(&number).cloned().unwrap_or_default())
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
                created_at: now_ts(),
                updated_at: now_ts(),
                closed_at: None,
                author: Some("owner".into()),
            };
            s.issues.insert(n, issue.clone());
            if s.lose_create_response {
                return Err(anyhow!("fake host: lost the create_issue response"));
            }
            Ok(issue)
        })?
    }

    fn comment_max_bytes(&self) -> Option<usize> {
        self.with_state(|s| s.comment_max_bytes).ok().flatten()
    }

    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        self.with_state(|s| {
            let full = s.refuse_comments_after.is_some_and(|max| s.comments.len() >= max);
            let long = s.comment_max_bytes.is_some_and(|max| body.len() > max);
            if full || long || s.fail_comment_issue.contains(&number) {
                return Err(anyhow!("fake host: refused the comment on #{number}"));
            }
            s.comments.push((number, body.to_string()));
            let entry = s.issue_comments.entry(number).or_default();
            let id = u64::try_from(entry.len() + 1).unwrap_or(1);
            entry.push(HostComment {
                id,
                author: "drover".into(),
                body: body.to_string(),
                created_at: now_ts(),
            });
            Ok(())
        })?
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
                i.closed_at = Some(now_ts());
            }
            Ok(())
        })?
    }

    fn reopen_issue(&self, number: u64) -> Result<()> {
        self.with_state(|s| {
            if s.fail_reopen_issue.contains(&number) {
                return Err(anyhow!("host unavailable reopening issue #{number}"));
            }
            if let Some(i) = s.issues.get_mut(&number) {
                i.state = "open".into();
                i.closed_at = None;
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
            s.read_heads();
            s.prs
                .values()
                .filter(|p| p.state.eq_ignore_ascii_case("open"))
                .cloned()
                .collect()
        })
    }

    fn get_pr(&self, number: u64) -> Result<HostPr> {
        self.with_state(|s| {
            if let Some(seen) = s.cached_prs.get(&number) {
                return Ok(seen.clone());
            }
            if let Some(run) = s.on_get_pr {
                run(s, number)?;
            }
            if s.fail_get_pr.contains(&number) {
                return Err(anyhow!("host unavailable fetching PR #{number}"));
            }
            s.read_heads();
            s.prs
                .get(&number)
                .cloned()
                .ok_or_else(|| anyhow!("PR #{number} not found"))
        })?
    }

    fn list_pr_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        self.with_state(|s| s.pr_comments.get(&number).cloned().unwrap_or_default())
    }

    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        self.with_state(|s| {
            if s.fail_create_pr {
                return Err(anyhow!("host unavailable creating a PR"));
            }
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
                author: Some("owner".into()),
                own_login: true,
                created_at: now_ts(),
                updated_at: now_ts(),
                merged_at: None,
                labels: Vec::new(),
                checks: None,
            };
            s.prs.insert(n, pr.clone());
            Ok(pr)
        })?
    }

    fn invalidate_cache(&self) {
        drop(self.with_state(|s| {
            s.cache_invalidations += 1;
            s.cached_prs.clear();
        }));
    }

    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        self.with_state(|s| {
            if s.fail_update_pr.contains(&pr_number) {
                return Err(anyhow!("host refused editing PR #{pr_number}"));
            }
            if s.refuse_update_pr {
                return Err(anyhow!(
                    "anvil HTTP 422 on PATCH /repos/demo/prs/{pr_number}: not this text"
                ));
            }
            if s.busy_update_pr > 0 {
                s.busy_update_pr -= 1;
                return Err(anyhow!("anvil HTTP 503 on PATCH /repos/demo/prs/{pr_number}: busy"));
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
                pr.updated_at = now_ts();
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

    fn pr_changed_files(&self, number: u64) -> Result<Vec<String>> {
        self.with_state(|s| {
            if s.fail_changed_files {
                return Err(anyhow!("host unavailable listing files of PR #{number}"));
            }
            Ok(s.changed_files.get(&number).cloned().unwrap_or_default())
        })?
    }

    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState> {
        self.with_state(|s| {
            s.pr_checks_calls += 1;
            if let Some(runs) = s.check_runs.get(&pr.head_sha) {
                return evaluate_check_runs(runs);
            }
            s.checks.get(&pr.head_sha).copied().unwrap_or(CheckState::None)
        })
    }

    fn pr_check_runs(&self, pr: &HostPr) -> Result<Vec<CheckRunInfo>> {
        self.with_state(|s| {
            s.pr_checks_calls += 1;
            if s.fail_pr_checks {
                return Err(anyhow!("host unavailable reading the checks of PR #{}", pr.number));
            }
            if let Some(runs) = s.check_runs.get(&pr.head_sha) {
                return Ok(runs.clone());
            }
            if let Some(runs) = &pr.checks {
                return Ok(runs.clone());
            }
            Ok(drover_runs(s.checks.get(&pr.head_sha).copied()))
        })?
    }

    fn post_commit_status(&self, sha: &str, state: &str, context: &str, _description: &str) -> Result<()> {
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
            let earlier = s.checks.insert(sha.to_string(), cs);
            if context != "drover/checks" || s.check_runs.contains_key(sha) {
                let runs = s
                    .check_runs
                    .entry(sha.to_string())
                    .or_insert_with(|| drover_runs(earlier));
                runs.retain(|r| r.name != context);
                runs.push(CheckRunInfo {
                    name: context.to_string(),
                    state: cs,
                    conclusion: Some(state.to_string()),
                    details_url: None,
                });
            }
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
            return Err(MergeDeferred(reason).into());
        }
        let meanwhile = self.with_state(|s| {
            let pr = s.prs.get_mut(&pr_number).filter(|_| s.merged_meanwhile)?;
            pr.state = "merged".into();
            Some(format!("PR #{pr_number} is not open (state=merged)"))
        })?;
        if let Some(reason) = meanwhile {
            return Err(MergeRefused::new(reason, false).into());
        }
        if let Some(reason) = self.with_state(|s| s.refuse_merge.clone())? {
            return Err(MergeRefused::new(reason, false).into());
        }
        if let Some(reason) = self.with_state(|s| s.stale_merge.clone())? {
            return Err(MergeRefused::new(reason, true).into());
        }
        if let Some(err) = self.with_state(|s| s.fail_merge.clone())? {
            return Err(anyhow!("{err}"));
        }
        self.with_state(|s| {
            if let (Some(origin), Some(commit)) = (&s.origin, s.merge_commits.get(&pr_number)) {
                let base = origin.join("refs/heads").join(&target.base);
                std::fs::write(base, format!("{commit}\n"))?;
            }
            if let Some(pr) = s.prs.get_mut(&pr_number).filter(|_| !s.merge_shows_late) {
                pr.state = "merged".into();
                if let Some(base) = s.merge_lands_on.clone() {
                    pr.base_branch = base;
                }
            }
            s.merged_prs.push((pr_number, grant.head().to_string()));
            if s.lose_merge_response {
                return Err(MergeDeferred("lost merge response".into()).into());
            }
            Ok(())
        })?
    }

    fn confirmed_merge_commit(&self, target: &PendingMerge) -> Result<Option<String>> {
        self.with_state(|s| s.merge_commits.get(&target.pr).cloned())
    }

    fn import_history(&self, bundle: &HistoryBundle, _skip_existing: bool) -> Result<Option<ImportSummary>> {
        self.with_state(|s| {
            if s.no_import {
                return None;
            }
            let summary = ImportSummary {
                issues_imported: bundle.issues.len(),
                issues_skipped: 0,
                prs_imported: bundle.prs.len(),
                prs_skipped: 0,
                comments_imported: bundle.issues.iter().map(|i| i.comments.len()).sum::<usize>()
                    + bundle.prs.iter().map(|p| p.comments.len()).sum::<usize>(),
            };
            s.imported_bundles.push(bundle.clone());
            Some(summary)
        })
    }
}
