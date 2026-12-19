use crate::config::RepoConfig;
use crate::host::RepoHost;
use crate::model::{CheckState, HostIssue, HostPr};
use anyhow::{anyhow, Context, Result};
use drover_laws::merge::MayMerge;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

pub struct ForgejoHost {
    api_base: String,
    web_base: String,
    slug: String,
    token: Option<String>,
}

impl ForgejoHost {
    pub fn from_config(cfg: &RepoConfig) -> Result<Self> {
        let api_base = cfg
            .api_url
            .clone()
            .unwrap_or_else(|| "http://127.0.0.1:3300".into())
            .trim_end_matches('/')
            .to_string();
        let token = cfg.load_token()?;
        Ok(Self {
            api_base,
            web_base: cfg.web_base(),
            slug: cfg.slug.clone(),
            token,
        })
    }

    fn request_raw(&self, method: &str, path: &str, body: Option<&Value>) -> Result<String> {
        let url = format!("{}/api/v1/repos/{}{}", self.api_base, self.slug, path);
        let mut cmd = Command::new("curl");
        cmd.args(["-sS", "-f", "-X", method, "-H", "Accept: application/json", "-K", "-"]);
        if let Some(payload) = body {
            cmd.args(["-H", "Content-Type: application/json", "-d"]);
            cmd.arg(serde_json::to_string(payload)?);
        }
        cmd.arg(&url);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = cmd.spawn().context("spawning curl for Forgejo API")?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Some(tok) = &self.token {
                writeln!(stdin, "header = \"Authorization: token {tok}\"")?;
            }
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            let out = String::from_utf8_lossy(&output.stdout);
            return Err(anyhow!(
                "Forgejo {method} {path} failed ({}): {} {}",
                output.status,
                err.trim(),
                out.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn request_json<T: for<'de> Deserialize<'de>>(&self, method: &str, path: &str, body: Option<&Value>) -> Result<T> {
        let raw = self.request_raw(method, path, body)?;
        serde_json::from_str(&raw).with_context(|| format!("parsing Forgejo response for {method} {path}"))
    }

    fn map_issue(&self, r: FjIssue) -> HostIssue {
        let url = if r.html_url.is_empty() {
            format!("{}/issues/{}", self.web_base, r.number)
        } else {
            r.html_url
        };
        HostIssue {
            number: r.number,
            title: r.title,
            body: r.body.unwrap_or_default(),
            state: r.state,
            labels: r.labels.into_iter().map(|l| l.name).collect(),
            url,
            created_at: super::parse_rfc3339(&r.created_at).unwrap_or(0),
        }
    }

    fn map_pr(&self, r: FjPr) -> HostPr {
        let url = if r.html_url.is_empty() {
            format!("{}/pulls/{}", self.web_base, r.number)
        } else {
            r.html_url
        };
        let state = if r.merged { "merged".into() } else { r.state };
        HostPr {
            number: r.number,
            issue: None,
            title: r.title,
            body: r.body.unwrap_or_default(),
            state,
            head_branch: r.head.branch,
            head_sha: r.head.sha,
            base_branch: r.base.branch,
            mergeable: r.mergeable.unwrap_or(true),
            draft: r.draft.unwrap_or(false),
            url,
        }
    }
}

impl RepoHost for ForgejoHost {
    fn provider_name(&self) -> &'static str {
        "forgejo"
    }

    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>> {
        let state = if open_only { "open" } else { "all" };
        let items: Vec<FjIssue> =
            self.request_json("GET", &format!("/issues?type=issues&state={state}&limit=100"), None)?;
        Ok(items.into_iter().map(|i| self.map_issue(i)).collect())
    }

    fn list_all_issues(&self) -> Result<Vec<HostIssue>> {
        let items: Vec<FjIssue> = super::collect_pages(
            |i: &FjIssue| i.number,
            |page| {
                self.request_json(
                    "GET",
                    &format!("/issues?type=issues&state=all&limit=100&page={page}"),
                    None,
                )
            },
        )?;
        Ok(items.into_iter().map(|i| self.map_issue(i)).collect())
    }

    fn get_issue(&self, number: u64) -> Result<HostIssue> {
        let item: FjIssue = self.request_json("GET", &format!("/issues/{number}"), None)?;
        Ok(self.map_issue(item))
    }

    fn create_issue(&self, title: &str, body: &str, _labels: &[String]) -> Result<HostIssue> {
        let payload = json!({
            "title": title,
            "body": body,
        });
        let item: FjIssue = self.request_json("POST", "/issues", Some(&payload))?;
        Ok(self.map_issue(item))
    }

    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        let payload = json!({ "body": body });
        let _: Value = self.request_json("POST", &format!("/issues/{number}/comments"), Some(&payload))?;
        Ok(())
    }

    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
        let payload = json!({ "body": body });
        let _: Value = self.request_json("PATCH", &format!("/issues/{number}"), Some(&payload))?;
        Ok(())
    }

    fn close_issue(&self, number: u64) -> Result<()> {
        let payload = json!({ "state": "closed" });
        let _: Value = self.request_json("PATCH", &format!("/issues/{number}"), Some(&payload))?;
        Ok(())
    }

    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
        // Forgejo takes label names here (ids too); a name the repo lacks is an error, not a new label.
        let payload = json!({ "labels": labels });
        let _: Value = self.request_json("POST", &format!("/issues/{number}/labels"), Some(&payload))?;
        Ok(())
    }

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
        let state = if open_only { "open" } else { "all" };
        let items: Vec<FjPr> = self.request_json("GET", &format!("/pulls?state={state}&limit=100"), None)?;
        Ok(items.into_iter().map(|p| self.map_pr(p)).collect())
    }

    fn get_pr(&self, number: u64) -> Result<HostPr> {
        let item: FjPr = self.request_json("GET", &format!("/pulls/{number}"), None)?;
        Ok(self.map_pr(item))
    }

    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        let payload = json!({
            "title": title,
            "body": body,
            "head": head,
            "base": base,
        });
        let item: FjPr = self.request_json("POST", "/pulls", Some(&payload))?;
        Ok(self.map_pr(item))
    }

    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        let payload = super::pr_edit_payload(title, body);
        let _: Value = self.request_json("PATCH", &format!("/pulls/{pr_number}"), Some(&payload))?;
        Ok(())
    }

    fn pr_diff(&self, number: u64) -> Result<String> {
        self.request_raw("GET", &format!("/pulls/{number}.diff"), None)
    }

    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState> {
        if pr.head_sha.is_empty() {
            return Ok(CheckState::None);
        }
        let status: FjCombinedStatus = self.request_json("GET", &format!("/commits/{}/status", pr.head_sha), None)?;
        let count = status.total_count.unwrap_or(status.statuses.len());
        if count == 0 {
            return Ok(CheckState::None);
        }
        match status.state.as_str() {
            "success" => Ok(CheckState::Pass),
            "failure" | "error" => Ok(CheckState::Fail),
            "pending" => Ok(CheckState::Pending),
            _ => Ok(CheckState::None),
        }
    }

    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()> {
        let payload = json!({
            "state": state,
            "context": context,
            "description": description,
        });
        let _: Value = self.request_json("POST", &format!("/statuses/{sha}"), Some(&payload))?;
        Ok(())
    }

    fn merge_pr(&self, pr_number: u64, grant: &MayMerge) -> Result<()> {
        let payload = json!({
            "Do": "squash",
            "head_commit_id": grant.head().to_string(),
            "delete_branch_after_merge": true,
        });
        let _ = self.request_raw("POST", &format!("/pulls/{pr_number}/merge"), Some(&payload))?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct FjLabel {
    name: String,
}

#[derive(Deserialize)]
struct FjIssue {
    number: u64,
    title: String,
    body: Option<String>,
    state: String,
    #[serde(default)]
    labels: Vec<FjLabel>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    created_at: String,
}

#[derive(Deserialize)]
struct FjBranchRef {
    #[serde(rename = "ref", default)]
    branch: String,
    #[serde(default)]
    sha: String,
}

#[derive(Deserialize)]
struct FjPr {
    number: u64,
    title: String,
    body: Option<String>,
    state: String,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    mergeable: Option<bool>,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    html_url: String,
    head: FjBranchRef,
    base: FjBranchRef,
}

#[derive(Deserialize)]
struct FjCombinedStatus {
    #[serde(default)]
    state: String,
    #[serde(default)]
    total_count: Option<usize>,
    #[serde(default)]
    statuses: Vec<Value>,
}
