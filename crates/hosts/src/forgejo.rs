use crate::cache::{shared_cache, HostCache};
use crate::http::{is_rate_limited, HttpPool, HttpRequest, HttpResponse};
use crate::model::{
    unconfirmed_merge, CheckRunInfo, CheckState, HostComment, HostConfig, HostIssue, HostPr, PendingMerge,
};
use crate::{collect_pages, parse_rfc3339, pr_edit_payload, RepoHost};
use anyhow::{anyhow, bail, Context, Result};
use drover_laws::merge::MayMerge;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

pub struct ForgejoHost {
    api_base: String,
    web_base: String,
    slug: String,
    token: Option<String>,
    cache: Arc<HostCache>,
    poll_ttl: Duration,
    timeout: Duration,
}

impl ForgejoHost {
    pub fn from_config(cfg: &HostConfig) -> Result<Self> {
        let api_base = cfg
            .api_url
            .clone()
            .unwrap_or_else(|| "http://127.0.0.1:3300".into())
            .trim_end_matches('/')
            .to_string();
        Ok(Self {
            api_base,
            web_base: cfg.web_base.clone(),
            slug: cfg.slug.clone(),
            token: cfg.token.clone(),
            cache: shared_cache(&cfg.cache_key()),
            poll_ttl: Duration::from_secs(cfg.poll_ttl_secs.max(1)),
            timeout: Duration::from_secs(cfg.timeout_secs.max(5)),
        })
    }

    fn build_request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<HttpRequest> {
        let url = format!("{}/api/v1/repos/{}{}", self.api_base, self.slug, path);
        let payload = body.map(serde_json::to_string).transpose()?;
        let mut req = HttpRequest::with_method(method, url, payload)
            .header("Accept", "application/json")
            .timeout(self.timeout);
        if body.is_some() {
            req = req.header("Content-Type", "application/json");
        }
        if let Some(tok) = &self.token {
            req = req.header("Authorization", format!("token {tok}"));
        }
        Ok(req)
    }

    fn request_raw(&self, method: &str, path: &str, body: Option<&Value>) -> Result<String> {
        let req = self.build_request(method, path, body)?;
        let pool = HttpPool::shared()?;
        if method == "GET" {
            return pool.cached_get(&self.cache, path, req, self.poll_ttl);
        }
        self.accept(method, path, pool.send(req)?)
    }

    fn accept(&self, method: &str, path: &str, resp: HttpResponse) -> Result<String> {
        if !(200..300).contains(&resp.status) {
            bail!(
                "Forgejo {method} {path} failed (HTTP {}): {}",
                resp.status,
                resp.body.trim()
            );
        }
        self.cache.invalidate();
        Ok(resp.body)
    }

    fn request_json<T: for<'de> Deserialize<'de>>(&self, method: &str, path: &str, body: Option<&Value>) -> Result<T> {
        let raw = self.request_raw(method, path, body)?;
        serde_json::from_str(&raw).with_context(|| format!("parsing Forgejo response for {method} {path}"))
    }

    fn resolve_label_ids(&self, labels: &[String]) -> Vec<u64> {
        if labels.is_empty() {
            return Vec::new();
        }
        let existing: Vec<FjLabel> = self.request_json("GET", "/labels?limit=100", None).unwrap_or_default();
        let mut ids = Vec::new();
        for name in labels {
            if let Some(found) = existing.iter().find(|l| l.name.eq_ignore_ascii_case(name)) {
                if let Some(id) = found.id {
                    ids.push(id);
                    continue;
                }
            }
            let created: Result<FjLabel> =
                self.request_json("POST", "/labels", Some(&json!({ "name": name, "color": "#5319e7" })));
            if let Ok(lbl) = created {
                if let Some(id) = lbl.id {
                    ids.push(id);
                }
            }
        }
        ids
    }

    fn map_issue(&self, r: FjIssue) -> HostIssue {
        let url = if r.html_url.is_empty() {
            format!("{}/issues/{}", self.web_base, r.number)
        } else {
            r.html_url
        };
        let author = r.user.map(|u| u.login).filter(|s| !s.is_empty());
        HostIssue {
            number: r.number,
            title: r.title,
            body: r.body.unwrap_or_default(),
            state: r.state,
            labels: r.labels.into_iter().map(|l| l.name).collect(),
            url,
            created_at: parse_rfc3339(&r.created_at).unwrap_or(0),
            updated_at: parse_rfc3339(&r.updated_at).unwrap_or(0),
            closed_at: r.closed_at.as_deref().and_then(parse_rfc3339),
            author,
        }
    }

    fn is_same_repo(&self, head: &FjBranchRef, base: &FjBranchRef) -> bool {
        let head_id = head.repo_id.or_else(|| head.repo.as_ref().and_then(|r| r.id));
        let base_id = base.repo_id.or_else(|| base.repo.as_ref().and_then(|r| r.id));
        let head_name = head
            .repo
            .as_ref()
            .and_then(|r| r.full_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let base_name = base
            .repo
            .as_ref()
            .and_then(|r| r.full_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let (Some(hid), Some(bid)) = (head_id, base_id) {
            if hid <= 0 || hid != bid {
                return false;
            }
            if let Some(hname) = head_name {
                let expected = base_name.unwrap_or(&self.slug);
                return hname.eq_ignore_ascii_case(expected);
            }
            return true;
        }
        if let Some(hname) = head_name {
            let expected = base_name.unwrap_or(&self.slug);
            return hname.eq_ignore_ascii_case(expected);
        }
        false
    }

    fn set_issue_state(&self, number: u64, state: &str) -> Result<()> {
        let payload = json!({ "state": state });
        let _: Value = self.request_json("PATCH", &format!("/issues/{number}"), Some(&payload))?;
        Ok(())
    }

    fn map_pr(&self, r: FjPr) -> HostPr {
        let url = if r.html_url.is_empty() {
            format!("{}/pulls/{}", self.web_base, r.number)
        } else {
            r.html_url
        };
        HostPr {
            number: r.number,
            issue: None,
            title: r.title,
            body: r.body.unwrap_or_default(),
            state: if r.merged { "merged".into() } else { r.state },
            head_branch: r.head.ref_name.clone(),
            head_sha: r.head.sha.clone(),
            base_branch: r.base.ref_name.clone(),
            same_repo: self.is_same_repo(&r.head, &r.base),
            mergeable: r.mergeable.unwrap_or(true),
            draft: r.draft.unwrap_or(false),
            url,
            author: r.user.map(|u| u.login).filter(|s| !s.is_empty()),
            created_at: parse_rfc3339(&r.created_at).unwrap_or(0),
            updated_at: parse_rfc3339(&r.updated_at).unwrap_or(0),
            merged_at: r.merged_at.as_deref().and_then(parse_rfc3339),
            labels: r.labels.into_iter().map(|l| l.name).collect(),
            checks: None,
        }
    }
}

impl ForgejoHost {
    fn every_pr(&self, state: &str) -> Result<Vec<HostPr>> {
        let items: Vec<FjPr> = collect_pages(
            |p: &FjPr| p.number,
            |page| self.request_json("GET", &format!("/pulls?state={state}&limit=100&page={page}"), None),
        )?;
        Ok(items.into_iter().map(|p| self.map_pr(p)).collect())
    }
}

impl RepoHost for ForgejoHost {
    fn provider_name(&self) -> &'static str {
        "forgejo"
    }

    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>> {
        let state = if open_only { "open" } else { "all" };
        let items: Vec<FjIssue> =
            self.request_json("GET", &format!("/issues?state={state}&type=issues&limit=50"), None)?;
        Ok(items.into_iter().map(|i| self.map_issue(i)).collect())
    }

    fn list_all_open_issues(&self) -> Result<Vec<HostIssue>> {
        let items: Vec<FjIssue> = collect_pages(
            |i: &FjIssue| i.number,
            |page| {
                self.request_json(
                    "GET",
                    &format!("/issues?state=open&type=issues&limit=50&page={page}"),
                    None,
                )
            },
        )?;
        Ok(items.into_iter().map(|i| self.map_issue(i)).collect())
    }

    fn list_all_issues(&self) -> Result<Vec<HostIssue>> {
        let items: Vec<FjIssue> = collect_pages(
            |i: &FjIssue| i.number,
            |page| {
                self.request_json(
                    "GET",
                    &format!("/issues?state=all&type=issues&limit=50&page={page}"),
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

    fn list_issue_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        let items: Vec<FjComment> = self.request_json("GET", &format!("/issues/{number}/comments"), None)?;
        Ok(items
            .into_iter()
            .map(|c| crate::map_rest_comment(c.id, c.user.map(|u| u.login), c.body, &c.created_at))
            .collect())
    }

    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue> {
        let label_ids = self.resolve_label_ids(labels);
        let mut payload = json!({ "title": title, "body": body });
        if !label_ids.is_empty() {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("labels".into(), json!(label_ids));
            }
        }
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
        self.set_issue_state(number, "closed")
    }

    fn reopen_issue(&self, number: u64) -> Result<()> {
        self.set_issue_state(number, "open")
    }

    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
        let ids = self.resolve_label_ids(labels);
        let payload = if ids.is_empty() {
            json!({ "labels": labels })
        } else {
            json!({ "labels": ids })
        };
        let _: Value = self.request_json("POST", &format!("/issues/{number}/labels"), Some(&payload))?;
        Ok(())
    }

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
        let state = if open_only { "open" } else { "all" };
        let items: Vec<FjPr> = self.request_json("GET", &format!("/pulls?state={state}&limit=100"), None)?;
        Ok(items.into_iter().map(|p| self.map_pr(p)).collect())
    }

    fn list_open_prs(&self) -> Result<Vec<HostPr>> {
        self.every_pr("open")
    }

    fn list_all_prs(&self) -> Result<Vec<HostPr>> {
        self.every_pr("all")
    }

    fn get_pr(&self, number: u64) -> Result<HostPr> {
        let item: FjPr = self.request_json("GET", &format!("/pulls/{number}"), None)?;
        Ok(self.map_pr(item))
    }

    fn list_pr_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        self.list_issue_comments(number)
    }

    fn unread_history(&self) -> &'static [&'static str] {
        &["review summaries and inline review comments: drover does not read them from Forgejo"]
    }

    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        let payload = json!({ "title": title, "body": body, "head": head, "base": base });
        let item: FjPr = self.request_json("POST", "/pulls", Some(&payload))?;
        Ok(self.map_pr(item))
    }

    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        let payload = pr_edit_payload(title, body);
        let _: Value = self.request_json("PATCH", &format!("/pulls/{pr_number}"), Some(&payload))?;
        Ok(())
    }

    fn close_pr(&self, pr_number: u64) -> Result<bool> {
        let _: Value = self.request_json(
            "PATCH",
            &format!("/pulls/{pr_number}"),
            Some(&json!({ "state": "closed" })),
        )?;
        Ok(true)
    }

    fn mark_pr_ready(&self, pr_number: u64) -> Result<()> {
        let pr = self.get_pr(pr_number)?;
        if !pr.draft {
            return Ok(());
        }
        let new_title = strip_wip_prefix(&pr.title).ok_or_else(|| {
            anyhow!(
                "Forgejo PR #{pr_number} is a draft, but title {:?} has no leading `WIP:` or `[WIP]` prefix",
                pr.title
            )
        })?;
        if new_title.is_empty() {
            return Err(anyhow!(
                "Forgejo PR #{pr_number} title {:?} would be empty after stripping its WIP prefix",
                pr.title
            ));
        }
        let payload = json!({ "title": new_title });
        let updated: FjPr = self.request_json("PATCH", &format!("/pulls/{pr_number}"), Some(&payload))?;
        if updated.draft.unwrap_or(false) {
            return Err(anyhow!(
                "Forgejo PR #{pr_number} is still a draft after updating title to {:?}",
                updated.title
            ));
        }
        Ok(())
    }

    fn pr_diff(&self, number: u64) -> Result<String> {
        self.request_raw("GET", &format!("/pulls/{number}.diff"), None)
    }

    fn pr_changed_files(&self, number: u64) -> Result<Vec<String>> {
        let files: Vec<FjChangedFile> = self.request_json("GET", &format!("/pulls/{number}/files"), None)?;
        Ok(files.into_iter().map(|f| f.filename).collect())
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

    fn pr_check_runs(&self, pr: &HostPr) -> Result<Vec<CheckRunInfo>> {
        if pr.head_sha.is_empty() {
            return Ok(Vec::new());
        }
        let status: FjCombinedStatus = self.request_json("GET", &format!("/commits/{}/status", pr.head_sha), None)?;
        Ok(status
            .statuses
            .into_iter()
            .map(|s| {
                let state = match s.status.as_str() {
                    "success" => CheckState::Pass,
                    "pending" => CheckState::Pending,
                    _ => CheckState::Fail,
                };
                CheckRunInfo {
                    name: s.context.unwrap_or_else(|| "forgejo/status".into()),
                    state,
                    conclusion: Some(s.status),
                    details_url: s.target_url,
                }
            })
            .collect())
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

    fn merge_commit(&self, pr_number: u64) -> Result<Option<String>> {
        let v: Value = self.request_json("GET", &format!("/pulls/{pr_number}"), None)?;
        let merged = v.get("merged").and_then(Value::as_bool).unwrap_or(false);
        let sha = v.get("merge_commit_sha").and_then(Value::as_str);
        Ok(sha.filter(|_| merged).map(str::to_string))
    }

    fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()> {
        let pr_number = target.pr;
        let payload = json!({
            "Do": "squash",
            "head_commit_id": grant.head().to_string(),
            "delete_branch_after_merge": target.may_delete_branch(),
        });
        let path = format!("/pulls/{pr_number}/merge");
        let req = self.build_request("POST", &path, Some(&payload))?;
        let unsure = |why: &anyhow::Error| unconfirmed_merge("Forgejo", pr_number, why);
        let resp = HttpPool::shared()?.send(req).map_err(|e| unsure(&e))?;
        let may_have_landed = resp.status >= 500 || is_rate_limited(&resp);
        let outcome = self.accept("POST", &path, resp);
        outcome
            .map(drop)
            .map_err(|e| if may_have_landed { unsure(&e) } else { e })
    }

    fn invalidate_cache(&self) {
        self.cache.invalidate();
    }
}

#[derive(Deserialize)]
struct FjLabel {
    #[serde(default)]
    id: Option<u64>,
    name: String,
}

#[derive(Deserialize)]
struct FjUser {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize)]
struct FjComment {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    user: Option<FjUser>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    created_at: String,
}

#[derive(Deserialize)]
struct FjChangedFile {
    filename: String,
}

#[derive(Deserialize)]
struct FjIssue {
    number: u64,
    title: String,
    body: Option<String>,
    state: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    labels: Vec<FjLabel>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    closed_at: Option<String>,
    #[serde(default)]
    user: Option<FjUser>,
}

#[derive(Deserialize)]
struct FjRepo {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    full_name: Option<String>,
}

#[derive(Deserialize)]
struct FjBranchRef {
    #[serde(rename = "ref")]
    ref_name: String,
    sha: String,
    #[serde(default)]
    repo_id: Option<i64>,
    #[serde(default)]
    repo: Option<FjRepo>,
}

#[derive(Deserialize)]
struct FjPr {
    number: u64,
    title: String,
    body: Option<String>,
    state: String,
    head: FjBranchRef,
    base: FjBranchRef,
    mergeable: Option<bool>,
    draft: Option<bool>,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    user: Option<FjUser>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    merged_at: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    labels: Vec<FjLabel>,
}

#[derive(Deserialize)]
struct FjStatusItem {
    #[serde(default)]
    status: String,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    target_url: Option<String>,
}

#[derive(Deserialize)]
struct FjCombinedStatus {
    #[serde(default)]
    state: String,
    total_count: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    statuses: Vec<FjStatusItem>,
}

fn strip_wip_prefix(title: &str) -> Option<String> {
    let trimmed = title.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    let rest = if lower.starts_with("wip:") {
        trimmed.get(4..)?
    } else if lower.starts_with("[wip]") {
        trimmed.get(5..)?
    } else {
        return None;
    };
    Some(rest.trim_start().to_string())
}

#[cfg(test)]
mod tests {
    use super::{strip_wip_prefix, FjCombinedStatus, FjIssue};
    use anyhow::Result;

    #[test]
    fn nullable_statuses_and_labels_deserialize_cleanly() -> Result<()> {
        let status: FjCombinedStatus = serde_json::from_str(r#"{"state":"","total_count":0,"statuses":null}"#)?;
        assert!(status.statuses.is_empty());
        let issue: FjIssue =
            serde_json::from_str(r#"{"number":1,"title":"t","body":"b","state":"open","labels":null,"html_url":""}"#)?;
        assert!(issue.labels.is_empty());
        assert_eq!(strip_wip_prefix("WIP: fix bug").as_deref(), Some("fix bug"));
        assert_eq!(strip_wip_prefix("[wip] refactor").as_deref(), Some("refactor"));
        assert_eq!(strip_wip_prefix("normal"), None);
        Ok(())
    }
}
