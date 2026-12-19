use crate::config::RepoConfig;
use crate::host::RepoHost;
use crate::model::{CheckState, HostIssue, HostPr};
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
        let url = if p.url.is_empty() {
            format!("{}/pull/{}", self.web_base, p.number)
        } else {
            p.url
        };
        let mergeable = !matches!(p.mergeable.as_deref(), Some("CONFLICTING"));
        HostPr {
            number: p.number,
            issue: None,
            title: p.title,
            body: p.body.unwrap_or_default(),
            state: p.state.to_ascii_lowercase(),
            head_branch: p.head_ref_name,
            head_sha: p.head_ref_oid,
            base_branch: p.base_ref_name,
            mergeable,
            draft: p.is_draft,
            url,
        }
    }
}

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
        let state = if open_only { "open" } else { "all" };
        let raw = Self::gh(&[
            "pr",
            "list",
            "-R",
            &self.slug,
            "--state",
            state,
            "--limit",
            GH_PAGE_LIMIT,
            "--json",
            "number,title,body,state,headRefName,headRefOid,baseRefName,mergeable,isDraft,url",
        ])?;
        let items: Vec<GhPr> = serde_json::from_str(&raw)?;
        Ok(items.into_iter().map(|p| self.map_pr(p)).collect())
    }

    fn get_pr(&self, number: u64) -> Result<HostPr> {
        let n = number.to_string();
        let raw = Self::gh(&[
            "pr",
            "view",
            &n,
            "-R",
            &self.slug,
            "--json",
            "number,title,body,state,headRefName,headRefOid,baseRefName,mergeable,isDraft,url",
        ])?;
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

    fn merge_pr(&self, pr_number: u64, grant: &MayMerge) -> Result<()> {
        let n = pr_number.to_string();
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
    url: String,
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

#[cfg(test)]
mod tests {
    use super::{add_labels_args, is_missing_label, pr_edit_args, GhIssue, GithubHost};
    use anyhow::Result;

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
}
