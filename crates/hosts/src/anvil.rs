use crate::http::{HttpPool, HttpRequest};
use crate::model::{
    CheckRunInfo, CheckState, HistoryBundle, HostComment, HostConfig, HostIssue, HostPr, ImportSummary, MergeDeferred,
    MergeRefused, PendingMerge,
};
use crate::{parse_timestamp, pr_edit_payload, RepoHost};
use anyhow::{anyhow, bail, Context, Result};
use drover_laws::merge::MayMerge;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

const PR_BUSY: &str = "another merge is running";
const REFUSAL_CHARS: usize = 200;

#[derive(Deserialize)]
struct AnvilPr {
    #[serde(default)]
    repo: Option<String>,
    number: u64,
    #[serde(default)]
    issue: Option<u64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    head_branch: Option<String>,
    #[serde(default)]
    head_sha: Option<String>,
    #[serde(default)]
    base_branch: Option<String>,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    merge_sha: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    created_at: Value,
    #[serde(default)]
    updated_at: Value,
    #[serde(default)]
    merged_at: Value,
    #[serde(default)]
    labels: Option<Vec<String>>,
}

fn known_time(v: &Value) -> Option<i64> {
    Some(parse_timestamp(v)).filter(|at| *at > 0)
}

/// `RepoHost` adapter for Anvil (standalone headless local git forge) using pooled HTTP.
pub struct AnvilHost {
    api_base: String,
    web_base: String,
    repo: String,
    timeout: Duration,
}

impl AnvilHost {
    pub fn from_config(cfg: &HostConfig) -> Result<Self> {
        let api_base = cfg
            .api_url
            .as_deref()
            .unwrap_or("http://127.0.0.1:7781")
            .trim_end_matches('/')
            .to_string();
        let repo = cfg.slug.rsplit('/').next().unwrap_or(&cfg.slug).to_string();
        Ok(Self {
            api_base,
            web_base: cfg.web_base.clone(),
            repo,
            timeout: Duration::from_secs(cfg.timeout_secs.max(5)),
        })
    }

    #[must_use]
    pub fn repo_name(&self) -> &str {
        &self.repo
    }

    pub(crate) fn request_raw(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, String)> {
        let url = format!("{}/api/v1{path}", self.api_base);
        let payload = body.map(serde_json::to_string).transpose()?;
        let mut req = HttpRequest::with_method(method, &url, payload).timeout(self.timeout);
        if body.is_some() {
            req = req.header("Content-Type", "application/json");
        }
        let resp = HttpPool::shared()?.send(req)?;
        Ok((resp.status, resp.body))
    }

    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let (status, resp_body) = self.request_raw(method, path, body)?;
        if !(200..300).contains(&status) {
            bail!("anvil HTTP {status} on {method} {path}: {}", resp_body.trim());
        }
        if resp_body.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&resp_body).with_context(|| format!("parsing JSON from anvil {method} {path}"))
    }

    fn parse_issue(&self, v: &Value) -> Result<HostIssue> {
        let number = v
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("missing issue number"))?;
        let labels = v
            .get("labels")
            .and_then(Value::as_array)
            .map_or_default(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect());
        let author = v
            .get("author")
            .or_else(|| v.get("actor"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        Ok(HostIssue {
            number,
            title: v.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
            body: v.get("body").and_then(Value::as_str).unwrap_or("").to_string(),
            state: v.get("state").and_then(Value::as_str).unwrap_or("open").to_string(),
            labels,
            url: format!("{}/issues/{number}", self.web_base),
            created_at: v.get("created_at").map_or(0, parse_timestamp),
            updated_at: v.get("updated_at").map_or(0, parse_timestamp),
            closed_at: v.get("closed_at").and_then(known_time),
            author,
        })
    }

    fn set_issue_state(&self, number: u64, state: &str) -> Result<()> {
        let _ = self.request(
            "PATCH",
            &format!("/repos/{}/issues/{number}", self.repo),
            Some(&json!({ "state": state, "actor": "drover" })),
        )?;
        Ok(())
    }

    fn parse_pr(&self, v: &Value) -> Result<HostPr> {
        let p: AnvilPr = serde_json::from_value(v.clone()).context("parsing anvil PR JSON")?;
        let author = p.author.or(p.actor).filter(|s| !s.trim().is_empty());
        let merged = p.state.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("merged"));
        let same_repo = p
            .repo
            .as_deref()
            .map_or(!merged, |r| r.eq_ignore_ascii_case(&self.repo));
        Ok(HostPr {
            number: p.number,
            issue: p.issue,
            title: p.title.unwrap_or_default(),
            body: p.body.unwrap_or_default(),
            state: p.state.unwrap_or_else(|| "open".to_string()),
            head_branch: p.head_branch.unwrap_or_default(),
            head_sha: p.head_sha.unwrap_or_default(),
            base_branch: p
                .base_branch
                .unwrap_or_else(|| if merged { String::new() } else { "staging".to_string() }),
            same_repo,
            mergeable: true,
            draft: p.draft.unwrap_or(false),
            url: format!("{}/pulls/{}", self.web_base, p.number),
            author,
            created_at: parse_timestamp(&p.created_at),
            updated_at: parse_timestamp(&p.updated_at),
            merged_at: known_time(&p.merged_at),
            labels: p.labels.unwrap_or_default(),
            checks: None,
        })
    }

    fn confirms(&self, pr: &AnvilPr, target: &PendingMerge, head: &str) -> bool {
        pr.repo.as_deref() == Some(&self.repo)
            && pr.number == target.pr
            && pr.state.as_deref() == Some("merged")
            && pr.head_sha.as_deref() == Some(head)
            && pr.head_branch.as_deref() == Some(target.branch.as_str())
            && pr.base_branch.as_deref() == Some(target.base.as_str())
    }

    pub fn recorded_check(&self, sha: &str) -> Result<Value> {
        self.request("GET", &format!("/repos/{}/checks/{sha}", self.repo), None)
    }

    pub fn trigger_mirror(&self, remote_url: &str, branch: &str, leak_check: bool) -> Result<String> {
        let v = self.request(
            "POST",
            &format!("/repos/{}/mirror", self.repo),
            Some(&json!({
                "remote_url": remote_url,
                "branch": branch,
                "leak_check": leak_check,
                "actor": "drover"
            })),
        )?;
        Ok(v.get("sha").and_then(Value::as_str).unwrap_or("").to_string())
    }
}

fn parse_comments(v: &Value) -> Vec<HostComment> {
    v.as_array().map_or_default(|arr| {
        arr.iter()
            .map(|c| HostComment {
                id: c.get("id").and_then(Value::as_u64).unwrap_or(0),
                author: c.get("author").and_then(Value::as_str).unwrap_or("").to_string(),
                body: c.get("body").and_then(Value::as_str).unwrap_or("").to_string(),
                created_at: c.get("created_at").map_or(0, parse_timestamp),
            })
            .collect()
    })
}

fn parse_diff_files(diff: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() && !files.iter().any(|f| f == trimmed) {
                files.push(trimmed.to_string());
            }
        }
    }
    files
}

impl RepoHost for AnvilHost {
    fn provider_name(&self) -> &'static str {
        "anvil"
    }

    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>> {
        let v = self.request("GET", &format!("/repos/{}/issues?open={open_only}", self.repo), None)?;
        let arr = v.as_array().ok_or_else(|| anyhow!("expected issues array"))?;
        arr.iter().map(|i| self.parse_issue(i)).collect()
    }

    fn get_issue(&self, number: u64) -> Result<HostIssue> {
        let v = self.request("GET", &format!("/repos/{}/issues/{number}", self.repo), None)?;
        self.parse_issue(&v)
    }

    fn list_issue_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        let v = self.request("GET", &format!("/repos/{}/issues/{number}/comments", self.repo), None)?;
        Ok(parse_comments(&v))
    }

    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue> {
        let v = self.request(
            "POST",
            &format!("/repos/{}/issues", self.repo),
            Some(&json!({ "title": title, "body": body, "labels": labels, "actor": "drover" })),
        )?;
        self.parse_issue(&v)
    }

    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        let _ = self.request(
            "POST",
            &format!("/repos/{}/issues/{number}/comments", self.repo),
            Some(&json!({ "author": "drover", "body": body })),
        )?;
        Ok(())
    }

    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
        let _ = self.request(
            "PATCH",
            &format!("/repos/{}/issues/{number}", self.repo),
            Some(&json!({ "body": body, "actor": "drover" })),
        )?;
        Ok(())
    }

    fn close_issue(&self, number: u64) -> Result<()> {
        self.set_issue_state(number, "closed")
    }

    fn reopen_issue(&self, number: u64) -> Result<()> {
        self.set_issue_state(number, "open")
    }

    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
        let mut all = self.get_issue(number)?.labels;
        for l in labels {
            if !all.contains(l) {
                all.push(l.clone());
            }
        }
        let _ = self.request(
            "PATCH",
            &format!("/repos/{}/issues/{number}", self.repo),
            Some(&json!({ "labels": all, "actor": "drover" })),
        )?;
        Ok(())
    }

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
        let v = self.request("GET", &format!("/repos/{}/prs?open={open_only}", self.repo), None)?;
        let arr = v.as_array().ok_or_else(|| anyhow!("expected prs array"))?;
        arr.iter().map(|p| self.parse_pr(p)).collect()
    }

    fn get_pr(&self, number: u64) -> Result<HostPr> {
        let v = self.request("GET", &format!("/repos/{}/prs/{number}", self.repo), None)?;
        self.parse_pr(&v)
    }

    fn list_pr_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        let v = self.request("GET", &format!("/repos/{}/prs/{number}/comments", self.repo), None)?;
        Ok(parse_comments(&v))
    }

    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        let v = self.request(
            "POST",
            &format!("/repos/{}/prs", self.repo),
            Some(&json!({
                "head_branch": head,
                "base_branch": base,
                "title": title,
                "body": body,
                "actor": "drover"
            })),
        )?;
        self.parse_pr(&v)
    }

    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        let mut payload = pr_edit_payload(title, body);
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("actor".into(), json!("drover"));
        }
        let _ = self.request(
            "PATCH",
            &format!("/repos/{}/prs/{pr_number}", self.repo),
            Some(&payload),
        )?;
        Ok(())
    }

    fn mark_pr_ready(&self, pr_number: u64) -> Result<()> {
        let _ = self.request(
            "PATCH",
            &format!("/repos/{}/prs/{pr_number}", self.repo),
            Some(&json!({ "draft": false, "actor": "drover" })),
        )?;
        Ok(())
    }

    fn close_pr(&self, pr_number: u64) -> Result<bool> {
        let (status, body) = self.request_raw(
            "PATCH",
            &format!("/repos/{}/prs/{pr_number}", self.repo),
            Some(&json!({ "state": "closed", "actor": "drover" })),
        )?;
        if (400..500).contains(&status) {
            return Ok(false);
        }
        if !(200..300).contains(&status) {
            bail!("anvil HTTP {status} closing PR #{pr_number}: {}", body.trim());
        }
        Ok(serde_json::from_str::<AnvilPr>(&body).is_ok_and(|pr| pr.state.as_deref() == Some("closed")))
    }

    fn pr_diff(&self, number: u64) -> Result<String> {
        let v = self.request("GET", &format!("/repos/{}/prs/{number}/diff", self.repo), None)?;
        Ok(v.get("diff").and_then(Value::as_str).unwrap_or("").to_string())
    }

    fn pr_changed_files(&self, number: u64) -> Result<Vec<String>> {
        let diff = self.pr_diff(number)?;
        Ok(parse_diff_files(&diff))
    }

    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState> {
        if pr.head_sha.is_empty() {
            return Ok(CheckState::None);
        }
        let v = self.request("GET", &format!("/repos/{}/checks/{}", self.repo, pr.head_sha), None)?;
        let Some(arr) = v.as_array() else {
            return Ok(CheckState::None);
        };
        Ok(check_state(arr))
    }

    fn pr_check_runs(&self, pr: &HostPr) -> Result<Vec<CheckRunInfo>> {
        if pr.head_sha.is_empty() {
            return Ok(Vec::new());
        }
        let v = self.request("GET", &format!("/repos/{}/checks/{}", self.repo, pr.head_sha), None)?;
        let Some(arr) = v.as_array() else {
            return Ok(Vec::new());
        };
        Ok(parse_check_runs(arr))
    }

    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()> {
        let norm = match state {
            "success" | "pass" => "pass",
            "failure" | "error" | "fail" => "fail",
            _ => "pending",
        };
        let _ = self.request(
            "POST",
            &format!("/repos/{}/checks/{sha}", self.repo),
            Some(&json!({
                "name": context,
                "state": norm,
                "summary": description,
                "actor": "drover"
            })),
        )?;
        Ok(())
    }

    fn merge_commit(&self, pr_number: u64) -> Result<Option<String>> {
        let v = self.request("GET", &format!("/repos/{}/prs/{pr_number}", self.repo), None)?;
        Ok(v.get("merge_sha").and_then(Value::as_str).map(str::to_string))
    }

    fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()> {
        let pr_number = target.pr;
        let expected_head = grant.head().to_string();
        let (status, body) = self
            .request_raw(
                "POST",
                &format!("/repos/{}/prs/{pr_number}/merge-reviewed", self.repo),
                Some(&json!({ "expected_head": expected_head, "actor": "drover" })),
            )
            .context(MergeDeferred(
                "Anvil merge unconfirmed, refresh PR before retrying".into(),
            ))?;
        if status != 200 {
            return Err(merge_failure(pr_number, status, &body));
        }
        let confirmed =
            serde_json::from_str::<AnvilPr>(&body).is_ok_and(|pr| self.confirms(&pr, target, &expected_head));
        if !confirmed {
            return Err(MergeDeferred(format!(
                "Anvil did not confirm PR #{pr_number} merged at {expected_head}"
            ))
            .into());
        }
        Ok(())
    }

    fn confirmed_merge_commit(&self, target: &PendingMerge) -> Result<Option<String>> {
        let v = self.request("GET", &format!("/repos/{}/prs/{}", self.repo, target.pr), None)?;
        let pr: AnvilPr = serde_json::from_value(v).context("parsing anvil PR JSON")?;
        Ok(if self.confirms(&pr, target, &target.head) {
            pr.merge_sha
        } else {
            None
        })
    }

    fn import_history(&self, bundle: &HistoryBundle, skip_existing: bool) -> Result<Option<ImportSummary>> {
        let payload = json!({
            "issues": bundle.issues,
            "prs": bundle.prs,
            "skip_existing": skip_existing,
            "actor": "drover"
        });
        let v = self.request("POST", &format!("/repos/{}/import", self.repo), Some(&payload))?;
        let summary: ImportSummary = serde_json::from_value(v).context("parsing Anvil import summary")?;
        Ok(Some(summary))
    }
}

fn merge_failure(pr_number: u64, status: u16, body: &str) -> anyhow::Error {
    let reply = serde_json::from_str::<Value>(body).unwrap_or_default();
    let said = |key: &str| reply.get(key).and_then(Value::as_str).unwrap_or_default();
    let detail: String = said("error")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(REFUSAL_CHARS)
        .collect();
    let detail = if detail.is_empty() {
        detail
    } else {
        format!(": {detail}")
    };
    if status == 409 && detail.contains(PR_BUSY) {
        return MergeDeferred(format!("Anvil is still working on PR #{pr_number} (HTTP 409){detail}")).into();
    }
    if status == 409 && said("code") == "merge_conflict" {
        let reason = format!("Anvil reported a Git merge conflict for PR #{pr_number}");
        return MergeRefused { reason, refresh: true }.into();
    }
    let action = match status {
        404 | 405 => "check Anvil supports merge-reviewed",
        409 => "refresh the PR head and review",
        _ => "check PR state, required checks and Anvil availability",
    };
    let reason = format!("Anvil merge refused (HTTP {status}), {action}{detail}");
    if (400..500).contains(&status) {
        let refresh = status == 409;
        MergeRefused { reason, refresh }.into()
    } else {
        MergeDeferred(reason).into()
    }
}

fn parse_check_runs(runs: &[Value]) -> Vec<CheckRunInfo> {
    let mut latest: BTreeMap<String, (i64, CheckRunInfo)> = BTreeMap::new();
    for run in runs {
        let Some(name) = run.get("name").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let stamp = run.get("updated_at").map_or(0, parse_timestamp);
        let raw_state = run.get("state").and_then(Value::as_str).unwrap_or("");
        let state = match raw_state {
            "fail" | "failure" | "error" => CheckState::Fail,
            "pass" | "success" => CheckState::Pass,
            _ => CheckState::Pending,
        };
        let replace = latest.get(name).is_none_or(|(prev, _)| stamp >= *prev);
        if replace {
            latest.insert(
                name.to_string(),
                (
                    stamp,
                    CheckRunInfo {
                        name: name.to_string(),
                        state,
                        conclusion: Some(raw_state.to_string()),
                        details_url: None,
                    },
                ),
            );
        }
    }
    latest.into_values().map(|(_, info)| info).collect()
}

fn check_state(runs: &[Value]) -> CheckState {
    let parsed = parse_check_runs(runs);
    let mut pending = false;
    let mut has_drover = false;
    for run in &parsed {
        if run.name == "drover/checks" {
            has_drover = true;
        }
        match run.state {
            CheckState::Fail => return CheckState::Fail,
            CheckState::Pass => {}
            CheckState::Pending | CheckState::None => pending = true,
        }
    }
    if pending {
        CheckState::Pending
    } else if has_drover {
        CheckState::Pass
    } else {
        CheckState::None
    }
}

#[cfg(test)]
mod tests {
    use super::{check_state, parse_check_runs};
    use crate::model::CheckState;
    use serde_json::json;

    #[test]
    fn check_state_requires_drover_checks_context() {
        let foreign = vec![json!({"name": "ci", "state": "pass", "updated_at": 10})];
        assert_eq!(check_state(&foreign), CheckState::None);
        let both = vec![
            json!({"name": "ci", "state": "pass", "updated_at": 10}),
            json!({"name": "drover/checks", "state": "pass", "updated_at": 12}),
        ];
        assert_eq!(check_state(&both), CheckState::Pass);
        assert_eq!(parse_check_runs(&both).len(), 2);
    }
}
