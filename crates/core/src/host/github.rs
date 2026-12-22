use crate::config::RepoConfig;
use crate::host::RepoHost;
use crate::model::{CheckState, HostIssue, HostPr, PendingMerge};
use anyhow::{anyhow, Context, Result};
use drover_laws::merge::MayMerge;
use serde::Deserialize;
use std::process::Command;

/// A failed `gh` run: the full error, and its stderr alone.
struct GhFailure {
    error: anyhow::Error,
    stderr: String,
}

/// Whether `gh issue create` failed because a `--label` doesn't exist (`could not add label: 'x' not found`).
fn is_missing_label(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("label") && s.contains("not found")
}

pub struct GithubHost {
    slug: String,
    web_base: String,
}

impl GithubHost {
    pub fn from_config(cfg: &RepoConfig) -> Result<Self> {
        Ok(Self {
            slug: cfg.slug.clone(),
            web_base: cfg.web_base(),
        })
    }

    fn gh(args: &[&str]) -> Result<String> {
        Self::gh_output(args)?.map_err(|e| e.error)
    }

    /// Run `gh`: `Ok(stdout)`, or the failure with its bare stderr (kept apart from the args, which may echo it).
    fn gh_output(args: &[&str]) -> Result<std::result::Result<String, GhFailure>> {
        let out = Command::new("gh").args(args).output().context("running gh CLI")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Ok(Err(GhFailure {
                error: anyhow!("gh {} failed ({}): {stderr}", args.join(" "), out.status),
                stderr,
            }));
        }
        Ok(Ok(String::from_utf8_lossy(&out.stdout).into_owned()))
    }

    fn map_issue(&self, i: GhIssue) -> HostIssue {
        let url = if i.url.is_empty() {
            format!("{}/issues/{}", self.web_base, i.number)
        } else {
            i.url
        };
        HostIssue {
            number: i.number,
            title: i.title,
            body: i.body.unwrap_or_default(),
            state: i.state.to_ascii_lowercase(),
            labels: i.labels.into_iter().map(|l| l.name).collect(),
            url,
            created_at: super::parse_rfc3339(&i.created_at).unwrap_or(0),
        }
    }

    fn map_pr(&self, p: GhPr) -> HostPr {
        let expected_slug = slug_from_pr_url(&p.url);
        let expected = expected_slug.as_deref().unwrap_or(&self.slug);
        let url = if p.url.is_empty() {
            format!("{}/pull/{}", self.web_base, p.number)
        } else {
            p.url
        };
        let mergeable = !matches!(p.mergeable.as_deref(), Some("CONFLICTING"));
        let same_repo = p.is_cross_repository == Some(false)
            && p.head_repository_owner
                .as_ref()
                .zip(p.head_repository.as_ref())
                .is_some_and(|(owner, repo)| {
                    let owner = owner.login.trim();
                    let name = repo.name.trim();
                    !owner.is_empty() && !name.is_empty() && format!("{owner}/{name}").eq_ignore_ascii_case(expected)
                });
        HostPr {
            number: p.number,
            issue: None,
            title: p.title,
            body: p.body.unwrap_or_default(),
            state: p.state.to_ascii_lowercase(),
            head_branch: p.head_ref_name,
            head_sha: p.head_ref_oid,
            base_branch: p.base_ref_name,
            same_repo,
            mergeable,
            draft: p.is_draft,
            url,
            author: p.author.map(|a| a.login).filter(|s| !s.is_empty()),
            updated_at: super::parse_rfc3339(&p.updated_at).unwrap_or(0),
        }
    }
}

/// `--json` fields requested from `gh pr list` and `gh pr view`.
const GH_PR_JSON_FIELDS: &str = "number,title,body,state,headRefName,headRefOid,baseRefName,mergeable,isDraft,isCrossRepository,headRepository,headRepositoryOwner,url,author,updatedAt";

/// `--limit` of a bounded `gh issue/pr list`: one page, for the per-tick callers.
const GH_PAGE_LIMIT: &str = "100";
/// `--limit` of [`RepoHost::list_all_issues`]: gh pages through the API itself up to this many, so it is set far
/// past any real repo to list the whole history (a listing cut at 100 drops old issues the rethink job must see).
const GH_ALL_LIMIT: &str = "1000000";

impl GithubHost {
    fn issue_list(&self, state: &str, limit: &str) -> Result<Vec<HostIssue>> {
        let raw = Self::gh(&[
            "issue",
            "list",
            "-R",
            &self.slug,
            "--state",
            state,
            "--limit",
            limit,
            "--json",
            "number,title,body,state,labels,url,createdAt",
        ])?;
        let items: Vec<GhIssue> = serde_json::from_str(&raw)?;
        Ok(items.into_iter().map(|i| self.map_issue(i)).collect())
    }

    fn pr_list(&self, state: &str, limit: &str) -> Result<Vec<HostPr>> {
        let args = pr_list_args(&self.slug, state, limit);
        let raw = Self::gh(&args)?;
        let items: Vec<GhPr> = serde_json::from_str(&raw)?;
        Ok(items.into_iter().map(|p| self.map_pr(p)).collect())
    }
}

impl RepoHost for GithubHost {
    fn provider_name(&self) -> &'static str {
        "github"
    }

    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>> {
        self.issue_list(if open_only { "open" } else { "all" }, GH_PAGE_LIMIT)
    }

    fn list_all_issues(&self) -> Result<Vec<HostIssue>> {
        self.issue_list("all", GH_ALL_LIMIT)
    }

    fn get_issue(&self, number: u64) -> Result<HostIssue> {
        let n = number.to_string();
        let raw = Self::gh(&[
            "issue",
            "view",
            &n,
            "-R",
            &self.slug,
            "--json",
            "number,title,body,state,labels,url,createdAt",
        ])?;
        let item: GhIssue = serde_json::from_str(&raw)?;
        Ok(self.map_issue(item))
    }

    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue> {
        let mut args = vec![
            "issue".to_string(),
            "create".to_string(),
            "-R".to_string(),
            self.slug.clone(),
            "--title".to_string(),
            title.to_string(),
            "--body".to_string(),
            body.to_string(),
        ];
        for l in labels {
            args.push("--label".into());
            args.push(l.clone());
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let url = match Self::gh_output(&arg_refs)? {
            Ok(url) => url,
            // `gh issue create --label` refuses a label the repo lacks: create the missing ones once, then retry.
            Err(f) if !labels.is_empty() && is_missing_label(&f.stderr) => {
                for l in labels {
                    // An existing label fails here harmlessly; any real fault resurfaces on the retry.
                    drop(Self::gh(&["label", "create", l, "-R", &self.slug]));
                }
                Self::gh(&arg_refs)?
            }
            Err(f) => return Err(f.error),
        };
        let url = url.trim().to_string();
        let number = url
            .rsplit('/')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| anyhow!("could not parse issue number from `{url}`"))?;
        self.get_issue(number)
    }

    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        let n = number.to_string();
        let _ = Self::gh(&["issue", "comment", &n, "-R", &self.slug, "--body", body])?;
        Ok(())
    }

    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
        let n = number.to_string();
        let _ = Self::gh(&["issue", "edit", &n, "-R", &self.slug, "--body", body])?;
        Ok(())
    }

    fn close_issue(&self, number: u64) -> Result<()> {
        let n = number.to_string();
        let _ = Self::gh(&["issue", "close", &n, "-R", &self.slug])?;
        Ok(())
    }

    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
        let args = add_labels_args(&self.slug, number, labels);
        let _ = Self::gh(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        Ok(())
    }

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
        self.pr_list(if open_only { "open" } else { "all" }, GH_PAGE_LIMIT)
    }

    fn list_open_prs(&self) -> Result<Vec<HostPr>> {
        self.pr_list("open", GH_ALL_LIMIT)
    }

    fn get_pr(&self, number: u64) -> Result<HostPr> {
        let n = number.to_string();
        let raw = Self::gh(&["pr", "view", &n, "-R", &self.slug, "--json", GH_PR_JSON_FIELDS])?;
        let item: GhPr = serde_json::from_str(&raw)?;
        Ok(self.map_pr(item))
    }

    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        let url = Self::gh(&[
            "pr", "create", "-R", &self.slug, "--title", title, "--body", body, "--head", head, "--base", base,
        ])?
        .trim()
        .to_string();
        let number = url
            .rsplit('/')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| anyhow!("could not parse PR number from `{url}`"))?;
        self.get_pr(number)
    }

    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        let args = pr_edit_args(&self.slug, pr_number, title, body);
        let _ = Self::gh(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        Ok(())
    }

    fn mark_pr_ready(&self, pr_number: u64) -> Result<()> {
        let n = pr_number.to_string();
        let _ = Self::gh(&["pr", "ready", &n, "-R", &self.slug])?;
        Ok(())
    }

    fn pr_diff(&self, number: u64) -> Result<String> {
        let n = number.to_string();
        Self::gh(&["pr", "diff", &n, "-R", &self.slug])
    }

    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState> {
        let n = pr.number.to_string();
        let raw = Self::gh(&["pr", "view", &n, "-R", &self.slug, "--json", "statusCheckRollup"])?;
        let parsed: GhRollup = serde_json::from_str(&raw)?;
        if parsed.status_check_rollup.is_empty() {
            return Ok(CheckState::None);
        }
        let mut any_pending = false;
        for c in &parsed.status_check_rollup {
            let conclusion = c.conclusion.as_deref().unwrap_or("");
            let state = c.state.as_deref().unwrap_or("");
            let status = c.status.as_deref().unwrap_or("");
            if matches!(
                conclusion,
                "FAILURE" | "TIMED_OUT" | "CANCELLED" | "ERROR" | "ACTION_REQUIRED"
            ) || matches!(state, "FAILURE" | "ERROR")
            {
                return Ok(CheckState::Fail);
            }
            if matches!(status, "QUEUED" | "IN_PROGRESS" | "PENDING")
                || matches!(state, "PENDING" | "EXPECTED")
                || (conclusion.is_empty() && state.is_empty())
            {
                any_pending = true;
            }
        }
        if any_pending {
            Ok(CheckState::Pending)
        } else {
            Ok(CheckState::Pass)
        }
    }

    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()> {
        let endpoint = format!("repos/{}/statuses/{sha}", self.slug);
        let _ = Self::gh(&[
            "api",
            &endpoint,
            "-f",
            &format!("state={state}"),
            "-f",
            &format!("context={context}"),
            "-f",
            &format!("description={description}"),
        ])?;
        Ok(())
    }

    fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()> {
        let n = target.pr.to_string();
        let sha = grant.head().to_string();
        let _ = Self::gh(&[
            "pr",
            "merge",
            &n,
            "-R",
            &self.slug,
            "--squash",
            "--delete-branch",
            "--match-head-commit",
            &sha,
        ])?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct GhLabel {
    name: String,
}

#[derive(Deserialize)]
struct GhAuthor {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize)]
struct GhRepo {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhIssue {
    number: u64,
    title: String,
    body: Option<String>,
    state: String,
    #[serde(default)]
    labels: Vec<GhLabel>,
    #[serde(default)]
    url: String,
    #[serde(default)]
    created_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    number: u64,
    title: String,
    body: Option<String>,
    state: String,
    head_ref_name: String,
    head_ref_oid: String,
    base_ref_name: String,
    mergeable: Option<String>,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    is_cross_repository: Option<bool>,
    #[serde(default)]
    head_repository: Option<GhRepo>,
    #[serde(default)]
    head_repository_owner: Option<GhAuthor>,
    #[serde(default)]
    url: String,
    #[serde(default)]
    author: Option<GhAuthor>,
    #[serde(default)]
    updated_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhRollup {
    #[serde(default)]
    status_check_rollup: Vec<GhCheck>,
}

#[derive(Deserialize)]
struct GhCheck {
    status: Option<String>,
    conclusion: Option<String>,
    state: Option<String>,
}

/// `gh` args adding `labels` to issue `number`. The REST labels endpoint adds without replacing (so a concurrent
/// writer's labels survive), and each label is its own `labels[]` field: `gh issue edit --add-label` splits its value
/// on commas, which breaks a label whose name has one.
fn add_labels_args(slug: &str, number: u64, labels: &[String]) -> Vec<String> {
    let mut args = vec![
        "api".to_string(),
        "-X".to_string(),
        "POST".to_string(),
        format!("repos/{slug}/issues/{number}/labels"),
    ];
    for l in labels {
        args.push("-f".to_string());
        args.push(format!("labels[]={l}"));
    }
    args
}

/// `gh pr edit` args setting PR `number`'s body and title, each only when given.
fn pr_edit_args(slug: &str, number: u64, title: Option<&str>, body: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "pr".to_string(),
        "edit".to_string(),
        number.to_string(),
        "-R".to_string(),
        slug.to_string(),
    ];
    if let Some(b) = body {
        args.push("--body".to_string());
        args.push(b.to_string());
    }
    if let Some(t) = title {
        args.push("--title".to_string());
        args.push(t.to_string());
    }
    args
}

/// `gh pr list` args for `slug`, `state` (`"open"` / `"all"`), and `--limit`.
fn pr_list_args<'a>(slug: &'a str, state: &'a str, limit: &'a str) -> [&'a str; 10] {
    [
        "pr",
        "list",
        "-R",
        slug,
        "--state",
        state,
        "--limit",
        limit,
        "--json",
        GH_PR_JSON_FIELDS,
    ]
}

/// Extract canonical `owner/repo` from a GitHub pull request URL (`https://<host>/<owner>/<repo>/pull/<n>`).
fn slug_from_pr_url(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let mut parts = rest.split('/').filter(|s| !s.is_empty());
    let _host = parts.next()?;
    let owner = parts.next()?;
    let repo = parts.next()?;
    let kind = parts.next()?;
    (kind == "pull").then(|| format!("{owner}/{repo}"))
}

#[cfg(test)]
mod tests {
    use super::{
        add_labels_args, is_missing_label, pr_edit_args, pr_list_args, GhIssue, GhPr, GithubHost, GH_ALL_LIMIT,
        GH_PAGE_LIMIT,
    };
    use anyhow::Result;

    #[test]
    fn pr_list_args_uses_unbounded_open_state_for_discovery() {
        let open_all = pr_list_args("o/r", "open", GH_ALL_LIMIT);
        assert_eq!(
            open_all.get(4..8),
            Some(["--state", "open", "--limit", "1000000"].as_slice())
        );
        let bounded = pr_list_args("o/r", "all", GH_PAGE_LIMIT);
        assert_eq!(bounded.get(4..8), Some(["--state", "all", "--limit", "100"].as_slice()));
    }

    #[test]
    fn a_pr_edit_passes_the_body_and_an_optional_title() {
        let base = ["pr", "edit", "9", "-R", "o/r", "--body", "## For humans\nx"];
        assert_eq!(
            pr_edit_args("o/r", 9, None, Some("## For humans\nx")),
            base.map(String::from).to_vec()
        );
        let titled = pr_edit_args("o/r", 9, Some("t, with comma"), Some("b"));
        assert_eq!(
            titled.get(7..),
            Some(["--title".to_string(), "t, with comma".to_string()].as_slice())
        );
        let title_only = pr_edit_args("o/r", 9, Some("t"), None);
        assert_eq!(
            title_only.get(5..),
            Some(["--title".to_string(), "t".to_string()].as_slice())
        );
    }

    #[test]
    fn labels_are_added_one_field_each_so_commas_survive() {
        let args = add_labels_args("o/r", 7, &["needs info, please".to_string(), "stale?".to_string()]);
        assert_eq!(
            args,
            [
                "api",
                "-X",
                "POST",
                "repos/o/r/issues/7/labels",
                "-f",
                "labels[]=needs info, please",
                "-f",
                "labels[]=stale?"
            ]
        );
    }

    #[test]
    fn a_missing_label_is_told_apart_from_other_create_failures() {
        assert!(is_missing_label("could not add label: 'architect' not found"));
        assert!(!is_missing_label("HTTP 401: Bad credentials"));
        assert!(!is_missing_label(
            "GraphQL: Could not resolve to a Repository (repository)"
        ));
    }

    #[test]
    fn gh_issue_json_keeps_created_at() -> Result<()> {
        // Shape of `gh issue list --json number,title,body,state,labels,url,createdAt`.
        let raw = r#"[{"number":7,"title":"t","body":"b","state":"OPEN","labels":[{"name":"bug"}],
            "url":"https://github.com/o/r/issues/7","createdAt":"2026-12-01T10:00:00Z"}]"#;
        let items: Vec<GhIssue> = serde_json::from_str(raw)?;
        let host = GithubHost {
            slug: "o/r".to_string(),
            web_base: "https://github.com/o/r".to_string(),
        };
        let issues: Vec<_> = items.into_iter().map(|i| host.map_issue(i)).collect();
        let created: Vec<i64> = issues.iter().map(|i| i.created_at).collect();
        assert_eq!(created, vec![1_796_119_200]);
        Ok(())
    }

    #[test]
    fn gh_pr_json_verifies_same_repo_and_rejects_forks_or_missing_identity() -> Result<()> {
        let host = GithubHost {
            slug: "o/r".to_string(),
            web_base: "https://github.com/o/r".to_string(),
        };
        let same_raw = r#"{"number":1,"title":"Same","body":"Fixes #1","state":"OPEN","headRefName":"feat/1",
            "headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","baseRefName":"staging",
            "isCrossRepository":false,"headRepository":{"name":"r"},"headRepositoryOwner":{"login":"o"}}"#;
        let fork_raw = r#"{"number":2,"title":"Fork","body":"Fixes #1","state":"OPEN","headRefName":"feat/1",
            "headRefOid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","baseRefName":"staging",
            "isCrossRepository":true,"headRepository":{"name":"r"},"headRepositoryOwner":{"login":"forker"}}"#;
        let deleted_fork_raw = r#"{"number":3,"title":"Deleted","body":"Fixes #1","state":"OPEN","headRefName":"feat/1",
            "headRefOid":"cccccccccccccccccccccccccccccccccccccccc","baseRefName":"staging",
            "isCrossRepository":false,"headRepository":null,"headRepositoryOwner":null}"#;
        let missing_raw = r#"{"number":4,"title":"Missing","body":"Fixes #1","state":"OPEN","headRefName":"feat/1",
            "headRefOid":"dddddddddddddddddddddddddddddddddddddddd","baseRefName":"staging"}"#;
        let renamed_raw = r#"{"number":5,"title":"Renamed","body":"Fixes #1","state":"OPEN","headRefName":"feat/1",
            "headRefOid":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","baseRefName":"staging",
            "url":"https://github.com/new-org/new-repo/pull/5",
            "isCrossRepository":false,"headRepository":{"name":"new-repo"},"headRepositoryOwner":{"login":"new-org"}}"#;
        let mismatched_head_raw = r#"{"number":6,"title":"Mismatch","body":"Fixes #1","state":"OPEN","headRefName":"feat/1",
            "headRefOid":"ffffffffffffffffffffffffffffffffffffffff","baseRefName":"staging",
            "url":"https://github.com/new-org/new-repo/pull/6",
            "isCrossRepository":false,"headRepository":{"name":"new-repo"},"headRepositoryOwner":{"login":"forker"}}"#;

        assert!(host.map_pr(serde_json::from_str::<GhPr>(same_raw)?).same_repo);
        assert!(!host.map_pr(serde_json::from_str::<GhPr>(fork_raw)?).same_repo);
        assert!(!host.map_pr(serde_json::from_str::<GhPr>(deleted_fork_raw)?).same_repo);
        assert!(!host.map_pr(serde_json::from_str::<GhPr>(missing_raw)?).same_repo);
        assert!(host.map_pr(serde_json::from_str::<GhPr>(renamed_raw)?).same_repo);
        assert!(
            !host
                .map_pr(serde_json::from_str::<GhPr>(mismatched_head_raw)?)
                .same_repo
        );
        Ok(())
    }
}
