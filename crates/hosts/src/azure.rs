mod auth;
mod diff;

use crate::cache::{monotonic_now, shared_cache, HostCache};
use crate::http::{
    cached_get_with, ensure_ready, guarded_read, is_rate_limited, rate_limit_wait, trim_err, HttpPool, HttpRequest,
    HttpResponse,
};
use crate::login::process_env;
use crate::model::{
    evaluate_check_runs, unconfirmed_merge, CheckRunInfo, CheckState, HostComment, HostConfig, HostIssue, HostPr,
    MergeDeferred, MergeRefused, PendingMerge,
};
use crate::{parse_rfc3339, RepoHost};
use anyhow::{bail, Context, Result};
use auth::{now, AzureAuth};
use drover_laws::merge::MayMerge;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const API_VERSION: &str = "7.1";
const PREVIEW_API_VERSION: &str = "7.1-preview.4";
const PAGE_SIZE: usize = 200;
const PARALLEL_FILES: usize = 16;

/// `RepoHost` adapter for Azure DevOps (Boards work items + Repos pull requests) using pooled HTTP/2.
pub struct AzureHost {
    api_base: String,
    web_base: String,
    org: String,
    project: String,
    repo: String,
    auth: AzureAuth,
    cache: Arc<HostCache>,
    poll_ttl: Duration,
    timeout: Duration,
    new_issue_type: OnceLock<String>,
}

impl AzureHost {
    pub fn from_config(cfg: &HostConfig) -> Result<Self> {
        Self::with_env(cfg, process_env)
    }

    fn with_env(cfg: &HostConfig, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let parts: Vec<&str> = cfg.slug.split('/').filter(|s| !s.is_empty()).collect();
        let (org, project, repo) = match parts.as_slice() {
            [o, p, r] => ((*o).to_string(), (*p).to_string(), (*r).to_string()),
            [o, p] => ((*o).to_string(), (*p).to_string(), (*p).to_string()),
            _ => bail!(
                "Azure DevOps slug `{}` must be `<org>/<project>/<repo>` or `<org>/<project>`",
                cfg.slug
            ),
        };
        let api_base = cfg
            .api_url
            .as_deref()
            .unwrap_or("https://dev.azure.com")
            .trim_end_matches('/')
            .to_string();
        let web_base = if cfg.web_base.is_empty() {
            format!("{api_base}/{org}/{project}/_git/{repo}")
        } else {
            cfg.web_base.clone()
        };
        let auth = AzureAuth::resolve(&api_base, cfg.token.as_deref(), env)?;
        Ok(Self {
            api_base,
            web_base,
            org,
            project,
            repo,
            auth,
            cache: shared_cache(&cfg.cache_key()),
            poll_ttl: Duration::from_secs(cfg.poll_ttl_secs.max(1)),
            timeout: Duration::from_secs(cfg.timeout_secs.max(5)),
            new_issue_type: OnceLock::new(),
        })
    }

    fn base_project_url(&self) -> String {
        format!("{}/{}/{}", self.api_base, self.org, self.project)
    }

    fn build_request(
        &self,
        method: &str,
        url: String,
        content_type: Option<&str>,
        body: Option<String>,
    ) -> HttpRequest {
        let mut req = HttpRequest::with_method(method, url, body)
            .header("Accept", "application/json")
            .timeout(self.timeout);
        if let Some(ct) = content_type {
            req = req.header("Content-Type", ct);
        }
        req
    }

    fn send_all(&self, reqs: &[HttpRequest]) -> Result<Vec<Result<HttpResponse>>> {
        let pool = HttpPool::shared()?;
        let send = |indexes: &[usize], auth: Option<&str>| {
            let picked = indexes.iter().filter_map(|i| reqs.get(*i).cloned());
            let signed = picked.map(|req| match auth {
                Some(auth) => req.header("Authorization", auth),
                None => req,
            });
            pool.send_many(signed.collect(), self.timeout + Duration::from_secs(2))
        };
        let used = self.auth.header(now());
        let every: Vec<usize> = (0..reqs.len()).collect();
        let mut answers = send(&every, used.as_deref());
        let refused = |answer: &Result<HttpResponse>| answer.as_ref().is_ok_and(|a| matches!(a.status, 203 | 401));
        let again: Vec<usize> = answers
            .iter()
            .enumerate()
            .filter(|(_, a)| refused(a))
            .map(|(i, _)| i)
            .collect();
        if !again.is_empty() && self.auth.replace(used.as_deref(), now()) {
            let retried = send(&again, self.auth.header(now()).as_deref());
            for (i, answer) in again.into_iter().zip(retried) {
                if let Some(slot) = answers.get_mut(i) {
                    *slot = answer;
                }
            }
        }
        for answer in answers.iter_mut().filter(|a| refused(a)).flatten() {
            answer.status = 401;
            answer.body = "Azure DevOps refused the login; set a token or run `az login`".into();
        }
        Ok(answers)
    }

    fn send(&self, req: HttpRequest) -> Result<HttpResponse> {
        let mut answers = self.send_all(&[req])?;
        answers.pop().context("the HTTP pool returned no response")?
    }

    fn read_all(&self, reqs: &[HttpRequest]) -> Result<Vec<Result<HttpResponse>>> {
        ensure_ready(&self.cache)?;
        let answers = self.send_all(reqs)?;
        if let Some(limited) = answers.iter().flatten().find(|a| is_rate_limited(a)) {
            self.note_rate_limit(limited);
        }
        Ok(answers)
    }

    fn note_rate_limit(&self, resp: &HttpResponse) {
        let reason = format!("HTTP {}", resp.status);
        self.cache
            .record_rate_limit(monotonic_now(), rate_limit_wait(resp), reason);
    }

    fn get_cached(&self, path_and_query: &str) -> Result<String> {
        let url = format!("{}{path_and_query}", self.base_project_url());
        let req = self.build_request("GET", url, None, None);
        cached_get_with(&self.cache, path_and_query, req, self.poll_ttl, |req| self.send(req))
    }

    fn send_json(
        &self,
        method: &str,
        path_and_query: &str,
        content_type: &str,
        body: Option<&Value>,
    ) -> Result<(u16, String)> {
        let url = format!("{}{path_and_query}", self.base_project_url());
        let payload = body.map(serde_json::to_string).transpose()?;
        let req = self.build_request(method, url, Some(content_type), payload);
        if is_query(path_and_query) {
            let resp = guarded_read(&self.cache, || self.send(req))?;
            return Ok((resp.status, resp.body));
        }
        let resp = self.send(req)?;
        if is_rate_limited(&resp) {
            self.note_rate_limit(&resp);
            bail!(
                "Azure DevOps rate-limited (HTTP {}): {}",
                resp.status,
                trim_err(&resp.body)
            );
        }
        if (200..300).contains(&resp.status) {
            self.cache.invalidate();
        }
        Ok((resp.status, resp.body))
    }

    fn request_json<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        path_and_query: &str,
        content_type: &str,
        body: Option<&Value>,
    ) -> Result<T> {
        let raw = if method == "GET" {
            self.get_cached(path_and_query)?
        } else {
            let (status, text) = self.send_json(method, path_and_query, content_type, body)?;
            if !(200..300).contains(&status) {
                bail!(
                    "Azure DevOps {method} {path_and_query} failed (HTTP {status}): {}",
                    trim_err(&text)
                );
            }
            text
        };
        serde_json::from_str(&raw).with_context(|| format!("parsing Azure DevOps JSON for {method} {path_and_query}"))
    }

    fn map_work_item(&self, item: AzWorkItem) -> HostIssue {
        let fields = item.fields;
        let state_raw = fields.state.unwrap_or_else(|| "New".into());
        let state = if matches!(
            state_raw.to_ascii_lowercase().as_str(),
            "closed" | "done" | "resolved" | "removed"
        ) {
            "closed".to_string()
        } else {
            "open".to_string()
        };
        let labels = fields
            .tags
            .unwrap_or_default()
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        let url = format!("{}/_workitems/edit/{}", self.base_project_url(), item.id);
        let author = fields
            .created_by
            .and_then(|u| u.unique_name.or(u.display_name))
            .filter(|s| !s.is_empty());
        HostIssue {
            number: item.id,
            title: fields.title.unwrap_or_default(),
            body: fields.description.unwrap_or_default(),
            state,
            labels,
            url,
            created_at: fields.created_date.as_deref().and_then(parse_rfc3339).unwrap_or(0),
            updated_at: fields.changed_date.as_deref().and_then(parse_rfc3339).unwrap_or(0),
            closed_at: fields.closed_date.as_deref().and_then(parse_rfc3339),
            author,
        }
    }

    fn state_in(&self, number: u64, category: &str) -> Result<String> {
        let item: AzWorkItem = self.get(&format!("/_apis/wit/workitems/{number}?api-version={API_VERSION}"))?;
        let kind = item
            .fields
            .kind
            .with_context(|| format!("Azure DevOps names no type for work item #{number}"))?;
        let states: AzList<AzState> = self.get(&format!(
            "/_apis/wit/workitemtypes/{}/states?api-version={API_VERSION}",
            encode(&kind)
        ))?;
        let found = states.value.into_iter().find(|s| s.category == category);
        found.map(|s| s.name).with_context(|| {
            format!(
                "Azure DevOps lists no {} state for work items of type `{kind}`",
                category.to_ascii_lowercase()
            )
        })
    }

    fn move_issue_to(&self, number: u64, category: &str) -> Result<()> {
        let state = self.state_in(number, category)?;
        let ops = json!([{ "op": "replace", "path": "/fields/System.State", "value": state }]);
        let _: Value = self.request_json(
            "PATCH",
            &format!("/_apis/wit/workitems/{number}?api-version={API_VERSION}"),
            "application/json-patch+json",
            Some(&ops),
        )?;
        Ok(())
    }

    fn new_issue_type(&self) -> Result<&str> {
        if let Some(kind) = self.new_issue_type.get() {
            return Ok(kind);
        }
        let types: AzList<AzWorkItemType> = self.get(&format!("/_apis/wit/workitemtypes?api-version={API_VERSION}"))?;
        let issue = types.value.into_iter().find(|t| t.name == "Issue" && !t.is_disabled);
        let kind = if let Some(issue) = issue {
            issue.name
        } else {
            let backlog: AzTypeCategory = self
                .get(&format!(
                    "/_apis/wit/workitemtypecategories/Microsoft.RequirementCategory?api-version={API_VERSION}"
                ))
                .context("the Azure DevOps project has no `Issue` type, and its backlog item type cannot be read")?;
            backlog.default_work_item_type.name
        };
        Ok(self.new_issue_type.get_or_init(|| kind))
    }

    fn hydrate_work_items(&self, ids: &[u64]) -> Result<Vec<HostIssue>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(200) {
            let payload = json!({
                "ids": chunk,
                "fields": [
                    "System.Id",
                    "System.Title",
                    "System.Description",
                    "System.State",
                    "System.Tags",
                    "System.CreatedDate",
                    "System.ChangedDate",
                    "Microsoft.VSTS.Common.ClosedDate",
                    "System.CreatedBy"
                ]
            });
            let resp: AzList<AzWorkItem> = self.request_json(
                "POST",
                &format!("/_apis/wit/workitemsbatch?api-version={API_VERSION}"),
                "application/json",
                Some(&payload),
            )?;
            for item in resp.value {
                out.push(self.map_work_item(item));
            }
        }
        Ok(out)
    }

    fn map_pr(&self, p: AzPr) -> HostPr {
        let created_at = p.creation_date.as_deref().and_then(parse_rfc3339).unwrap_or(0);
        let closed_at = p.closed_date.as_deref().and_then(parse_rfc3339);
        let merged_at = closed_at.filter(|_| p.is_completed());
        let state = match p.status.to_ascii_lowercase().as_str() {
            "active" => "open".into(),
            "completed" => "merged".into(),
            _ => "closed".into(),
        };
        let head_branch = strip_refs_heads(&p.source_ref_name).to_string();
        let base_branch = strip_refs_heads(&p.target_ref_name).to_string();
        let head_sha = p
            .last_merge_source_commit
            .as_ref()
            .map_or_default(|c| c.commit_id.clone());
        let same_repo = p.fork_source.is_none()
            && p.repository
                .as_ref()
                .is_none_or(|r| r.name.is_empty() || r.name.eq_ignore_ascii_case(&self.repo));
        let mergeable = !matches!(
            p.merge_status.as_deref().map(str::to_ascii_lowercase).as_deref(),
            Some("conflicts" | "rejectedbypolicy" | "failure")
        );
        let url = format!("{}/pullrequest/{}", self.web_base, p.pull_request_id);
        let author = p
            .created_by
            .and_then(|u| u.unique_name.or(u.display_name))
            .filter(|s| !s.is_empty());
        HostPr {
            number: p.pull_request_id,
            issue: None,
            title: p.title.unwrap_or_default(),
            body: p.description.unwrap_or_default(),
            state,
            head_branch,
            head_sha,
            base_branch,
            same_repo,
            mergeable,
            draft: p.is_draft,
            url,
            author,
            created_at,
            updated_at: closed_at.unwrap_or(created_at),
            merged_at,
            labels: p.labels.unwrap_or_default().into_iter().map(|l| l.name).collect(),
            checks: None,
        }
    }

    fn pr_path(&self, number: u64, part: &str) -> String {
        let repo = &self.repo;
        format!("/_apis/git/repositories/{repo}/pullRequests/{number}/{part}?api-version={API_VERSION}")
    }

    fn pr_url(&self, number: u64) -> String {
        let repo = &self.repo;
        format!("/_apis/git/repositories/{repo}/pullrequests/{number}?api-version={API_VERSION}")
    }

    fn pull_request(&self, number: u64) -> Result<AzPr> {
        self.get(&self.pr_url(number))
    }

    fn confirm_merge(&self, target: &PendingMerge, head: &str, reply: &str) -> Result<()> {
        let landed = |pr: &AzPr| pr.pull_request_id == target.pr && pr.is_completed() && pr.is_at(head);
        if serde_json::from_str::<AzPr>(reply).is_ok_and(|pr| landed(&pr)) {
            return Ok(());
        }
        let pr = self.pull_request(target.pr)?;
        if landed(&pr) {
            return Ok(());
        }
        let merge = pr.merge_status.as_deref().unwrap_or("unknown");
        let failure = pr.merge_failure_message.as_deref().unwrap_or_default();
        bail!(
            "it is `{}` with merge status `{merge}`. {}",
            pr.status,
            trim_err(failure)
        )
    }

    fn get<T: for<'de> Deserialize<'de>>(&self, path_and_query: &str) -> Result<T> {
        self.request_json("GET", path_and_query, "application/json", None)
    }

    fn prefetch_pr_details(&self, prs: &mut [HostPr]) {
        let base = self.base_project_url();
        let reqs: Vec<HttpRequest> = prs
            .iter()
            .flat_map(|pr| {
                let part = |part| self.pr_path(pr.number, part);
                [part("iterations"), part("statuses"), self.pr_url(pr.number)]
            })
            .map(|path| self.build_request("GET", format!("{base}{path}"), None, None))
            .collect();
        let Ok(answers) = self.read_all(&reqs) else { return };
        let mut bodies = answers.into_iter().map(|res| {
            res.ok()
                .filter(|resp| (200..300).contains(&resp.status))
                .map(|resp| resp.body)
        });
        for pr in prs.iter_mut() {
            let (iterations, statuses) = (bodies.next().flatten(), bodies.next().flatten());
            let full = bodies.next().flatten();
            if let Some(full) = full.and_then(|raw| serde_json::from_str::<AzPr>(&raw).ok()) {
                pr.body = full.description.unwrap_or_default();
            }
            pr.checks = iterations.zip(statuses).and_then(|(iterations, statuses)| {
                let iterations: AzList<AzIteration> = serde_json::from_str(&iterations).ok()?;
                let statuses: AzList<AzStatus> = serde_json::from_str(&statuses).ok()?;
                Some(statuses_at_head(statuses.value, &iterations.value, &pr.head_sha))
            });
        }
    }

    fn pull_requests(&self, status: &str, every_page: bool) -> Result<Vec<HostPr>> {
        let mut prs = Vec::new();
        loop {
            let list: AzList<AzPr> = self.get(&format!(
                "/_apis/git/repositories/{}/pullrequests?searchCriteria.status={status}&$top={PAGE_SIZE}&$skip={}&api-version={API_VERSION}",
                self.repo,
                prs.len()
            ))?;
            let got = list.value.len();
            prs.extend(list.value.into_iter().map(|p| self.map_pr(p)));
            if !every_page || got < PAGE_SIZE {
                break;
            }
        }
        let mut seen = std::collections::HashSet::new();
        prs.retain(|p| seen.insert(p.number));
        Ok(prs)
    }

    fn latest_changes(&self, number: u64) -> Result<(AzIteration, Vec<AzChangeEntry>)> {
        let iterations: AzList<AzIteration> = self.get(&self.pr_path(number, "iterations"))?;
        let Some(last) = iterations.value.into_iter().max_by_key(|i| i.id) else {
            bail!("Azure DevOps lists no iterations for PR #{number}, so its changes cannot be read");
        };
        let path = self.pr_path(number, &format!("iterations/{}/changes", last.id));
        let mut entries = Vec::new();
        let mut skip = 0;
        loop {
            let page: AzChangesResponse = self.get(&format!("{path}&$top=2000&$skip={skip}"))?;
            entries.extend(page.change_entries);
            match page.next_skip {
                Some(next) if next > skip => skip = next,
                _ => return Ok((last, entries)),
            }
        }
    }

    fn files_at(&self, commit: &str, paths: &[String]) -> Result<Vec<diff::FileText>> {
        let mut files = Vec::new();
        for chunk in paths.chunks(PARALLEL_FILES) {
            let reqs = chunk.iter().map(|path| {
                let url = format!(
                    "{}/_apis/git/repositories/{}/items?path=/{}&versionDescriptor.version={commit}&versionDescriptor.versionType=commit&api-version={API_VERSION}",
                    self.base_project_url(),
                    self.repo,
                    encode(path)
                );
                self.build_request("GET", url, None, None)
                    .header("Accept", "application/octet-stream")
            });
            let answers = self.read_all(&reqs.collect::<Vec<_>>())?;
            for (path, answer) in chunk.iter().zip(answers) {
                let resp = answer.with_context(|| format!("reading {path} at {commit}"))?;
                if resp.status == 404 {
                    continue;
                }
                if !(200..300).contains(&resp.status) {
                    bail!(
                        "reading {path} at {commit} failed (HTTP {}): {}",
                        resp.status,
                        trim_err(&resp.body)
                    );
                }
                files.push(diff::FileText {
                    path: path.clone(),
                    text: resp.body,
                });
            }
        }
        Ok(files)
    }
}

impl RepoHost for AzureHost {
    fn provider_name(&self) -> &'static str {
        "azure"
    }

    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>> {
        let where_clause = if open_only {
            "WHERE [System.TeamProject] = @project AND [System.State] <> 'Closed' AND [System.State] <> 'Done' AND [System.State] <> 'Removed'"
        } else {
            "WHERE [System.TeamProject] = @project"
        };
        let query = format!("SELECT [System.Id] FROM WorkItems {where_clause} ORDER BY [System.ChangedDate] DESC");
        let wiql: AzWiqlResponse = self.request_json(
            "POST",
            &format!("/_apis/wit/wiql?api-version={API_VERSION}"),
            "application/json",
            Some(&json!({ "query": query })),
        )?;
        let ids: Vec<u64> = wiql.work_items.into_iter().map(|w| w.id).collect();
        self.hydrate_work_items(&ids)
    }

    fn list_all_open_issues(&self) -> Result<Vec<HostIssue>> {
        self.list_issues(true)
    }

    fn list_all_issues(&self) -> Result<Vec<HostIssue>> {
        self.list_issues(false)
    }

    fn get_issue(&self, number: u64) -> Result<HostIssue> {
        let item: AzWorkItem = self.request_json(
            "GET",
            &format!("/_apis/wit/workitems/{number}?api-version={API_VERSION}"),
            "application/json",
            None,
        )?;
        Ok(self.map_work_item(item))
    }

    fn list_issue_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        let path = format!("/_apis/wit/workItems/{number}/comments?api-version={PREVIEW_API_VERSION}");
        let mut comments = Vec::new();
        let mut next = Some(String::new());
        while let Some(token) = next.take() {
            let page: AzCommentsResponse = self.get(&if token.is_empty() {
                path.clone()
            } else {
                format!("{path}&continuationToken={}", encode(&token))
            })?;
            comments.extend(page.comments);
            next = page.continuation_token.filter(|t| !t.is_empty() && *t != token);
        }
        Ok(comments
            .into_iter()
            .map(|c| HostComment {
                id: c.id,
                author: c
                    .created_by
                    .and_then(|u| u.unique_name.or(u.display_name))
                    .unwrap_or_default(),
                body: c.text.unwrap_or_default(),
                created_at: c.created_date.as_deref().and_then(parse_rfc3339).unwrap_or(0),
            })
            .collect())
    }

    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue> {
        let mut ops = vec![
            json!({ "op": "add", "path": "/fields/System.Title", "value": title }),
            json!({ "op": "add", "path": "/fields/System.Description", "value": body }),
        ];
        if !labels.is_empty() {
            ops.push(json!({ "op": "add", "path": "/fields/System.Tags", "value": labels.join("; ") }));
        }
        let kind = encode(self.new_issue_type()?);
        let item: AzWorkItem = self.request_json(
            "POST",
            &format!("/_apis/wit/workitems/${kind}?api-version={API_VERSION}"),
            "application/json-patch+json",
            Some(&Value::Array(ops)),
        )?;
        Ok(self.map_work_item(item))
    }

    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        let _: Value = self.request_json(
            "POST",
            &format!("/_apis/wit/workItems/{number}/comments?api-version={PREVIEW_API_VERSION}"),
            "application/json",
            Some(&json!({ "text": body })),
        )?;
        Ok(())
    }

    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
        let ops = json!([{ "op": "replace", "path": "/fields/System.Description", "value": body }]);
        let _: Value = self.request_json(
            "PATCH",
            &format!("/_apis/wit/workitems/{number}?api-version={API_VERSION}"),
            "application/json-patch+json",
            Some(&ops),
        )?;
        Ok(())
    }

    fn close_issue(&self, number: u64) -> Result<()> {
        self.move_issue_to(number, "Completed")
    }

    fn reopen_issue(&self, number: u64) -> Result<()> {
        self.move_issue_to(number, "Proposed")
    }

    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
        let mut all = self.get_issue(number)?.labels;
        for l in labels {
            if !all.iter().any(|existing| existing.eq_ignore_ascii_case(l)) {
                all.push(l.clone());
            }
        }
        let ops = json!([{ "op": "replace", "path": "/fields/System.Tags", "value": all.join("; ") }]);
        let _: Value = self.request_json(
            "PATCH",
            &format!("/_apis/wit/workitems/{number}?api-version={API_VERSION}"),
            "application/json-patch+json",
            Some(&ops),
        )?;
        Ok(())
    }

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
        if open_only {
            self.list_open_prs()
        } else {
            self.pull_requests("all", false)
        }
    }

    fn list_open_prs(&self) -> Result<Vec<HostPr>> {
        let mut prs = self.pull_requests("active", true)?;
        self.prefetch_pr_details(&mut prs);
        Ok(prs)
    }

    fn list_all_prs(&self) -> Result<Vec<HostPr>> {
        let mut prs = self.pull_requests("all", true)?;
        for pr in &mut prs {
            let full = self.pull_request(pr.number);
            let full = full.with_context(|| format!("reading the full description of PR #{}", pr.number))?;
            pr.body = full.description.unwrap_or_default();
        }
        Ok(prs)
    }

    fn get_pr(&self, number: u64) -> Result<HostPr> {
        Ok(self.map_pr(self.pull_request(number)?))
    }

    fn list_pr_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        let list: AzList<AzThread> = self.request_json(
            "GET",
            &format!(
                "/_apis/git/repositories/{}/pullRequests/{number}/threads?api-version={API_VERSION}",
                self.repo
            ),
            "application/json",
            None,
        )?;
        let mut out = Vec::new();
        for t in list.value {
            for c in t.comments {
                if c.comment_type.as_deref() == Some("system") {
                    continue;
                }
                out.push(HostComment {
                    id: c.id,
                    author: c
                        .author
                        .and_then(|u| u.unique_name.or(u.display_name))
                        .unwrap_or_default(),
                    body: c.content.unwrap_or_default(),
                    created_at: c.published_date.as_deref().and_then(parse_rfc3339).unwrap_or(0),
                });
            }
        }
        Ok(out)
    }

    fn unread_history(&self) -> &'static [&'static str] {
        &["reviewer votes, and the file and line of inline comments: drover does not read them from Azure DevOps"]
    }

    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        let payload = json!({
            "sourceRefName": ensure_refs_heads(head),
            "targetRefName": ensure_refs_heads(base),
            "title": title,
            "description": body,
        });
        let item: AzPr = self.request_json(
            "POST",
            &format!(
                "/_apis/git/repositories/{}/pullrequests?api-version={API_VERSION}",
                self.repo
            ),
            "application/json",
            Some(&payload),
        )?;
        Ok(self.map_pr(item))
    }

    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        let mut obj = serde_json::Map::new();
        if let Some(t) = title {
            obj.insert("title".into(), Value::from(t));
        }
        if let Some(b) = body {
            obj.insert("description".into(), Value::from(b));
        }
        let _: Value = self.request_json(
            "PATCH",
            &self.pr_url(pr_number),
            "application/json",
            Some(&Value::Object(obj)),
        )?;
        Ok(())
    }

    fn mark_pr_ready(&self, pr_number: u64) -> Result<()> {
        let _: Value = self.request_json(
            "PATCH",
            &self.pr_url(pr_number),
            "application/json",
            Some(&json!({ "isDraft": false })),
        )?;
        Ok(())
    }

    fn close_pr(&self, pr_number: u64) -> Result<bool> {
        let _: Value = self.request_json(
            "PATCH",
            &self.pr_url(pr_number),
            "application/json",
            Some(&json!({ "status": "abandoned" })),
        )?;
        Ok(true)
    }

    fn pr_diff(&self, number: u64) -> Result<String> {
        let (iteration, changes) = self.latest_changes(number)?;
        let (Some(base), Some(head)) = (iteration.common_ref_commit, iteration.source_ref_commit) else {
            bail!("Azure DevOps names no commits for PR #{number}, so its diff cannot be read");
        };
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for change in changes.iter().filter(|c| !c.is_folder()) {
            if !change.is("add") {
                old.extend(change.old_path());
            }
            if !change.is("delete") {
                new.extend(change.path());
            }
        }
        diff::unified(
            &self.files_at(&base.commit_id, &old)?,
            &self.files_at(&head.commit_id, &new)?,
        )
    }

    fn pr_changed_files(&self, number: u64) -> Result<Vec<String>> {
        let (_, changes) = self.latest_changes(number)?;
        let paths = changes.iter().flat_map(|c| [c.old_path(), c.path()]).flatten();
        Ok(paths.collect::<std::collections::BTreeSet<_>>().into_iter().collect())
    }

    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState> {
        let runs = self.pr_check_runs(pr)?;
        Ok(evaluate_check_runs(&runs, &[]))
    }

    fn pr_check_runs(&self, pr: &HostPr) -> Result<Vec<CheckRunInfo>> {
        if let Some(runs) = &pr.checks {
            return Ok(runs.clone());
        }
        let iterations: AzList<AzIteration> = self.get(&self.pr_path(pr.number, "iterations"))?;
        let statuses: AzList<AzStatus> = self.get(&self.pr_path(pr.number, "statuses"))?;
        Ok(statuses_at_head(statuses.value, &iterations.value, &pr.head_sha))
    }

    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()> {
        let az_state = match state {
            "success" | "pass" => "succeeded",
            "failure" | "fail" => "failed",
            "error" => "error",
            _ => "pending",
        };
        let payload = json!({
            "state": az_state,
            "description": description,
            "context": { "name": context, "genre": "drover" }
        });
        let _: Value = self.request_json(
            "POST",
            &format!(
                "/_apis/git/repositories/{}/commits/{sha}/statuses?api-version={API_VERSION}",
                self.repo
            ),
            "application/json",
            Some(&payload),
        )?;
        Ok(())
    }

    fn merge_commit(&self, pr_number: u64) -> Result<Option<String>> {
        let pr = self.pull_request(pr_number)?;
        Ok(pr.last_merge_commit.map(|c| c.commit_id))
    }

    fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()> {
        let pr_number = target.pr;
        let payload = json!({
            "status": "completed",
            "lastMergeSourceCommit": { "commitId": grant.head().to_string() },
            "completionOptions": {
                "mergeStrategy": "squash",
                "deleteSourceBranch": target.may_delete_branch()
            }
        });
        let unsure = |why: &anyhow::Error| unconfirmed_merge("Azure DevOps", pr_number, why);
        let (status, body) = self
            .send_json("PATCH", &self.pr_url(pr_number), "application/json", Some(&payload))
            .map_err(|e| unsure(&e))?;
        if (200..300).contains(&status) {
            let head = grant.head().to_string();
            return self.confirm_merge(target, &head, &body).map_err(|e| unsure(&e));
        }
        let detail = trim_err(&body);
        if status == 409 || status == 400 {
            return Err(MergeRefused {
                reason: format!("Azure DevOps merge refused (HTTP {status}): {detail}"),
                refresh: status == 409,
            }
            .into());
        }
        Err(MergeDeferred(format!("Azure DevOps merge failed (HTTP {status}): {detail}")).into())
    }

    fn invalidate_cache(&self) {
        self.cache.invalidate();
    }
}

fn is_query(path: &str) -> bool {
    ["/_apis/wit/wiql", "/_apis/wit/workitemsbatch"]
        .iter()
        .any(|query| path.starts_with(query))
}

fn encode(text: &str) -> String {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
    text.bytes()
        .map(|b| {
            if plain(b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn strip_refs_heads(r: &str) -> &str {
    r.strip_prefix("refs/heads/").unwrap_or(r)
}

fn ensure_refs_heads(branch: &str) -> String {
    if branch.starts_with("refs/heads/") {
        branch.to_string()
    } else {
        format!("refs/heads/{branch}")
    }
}

fn statuses_at_head(mut statuses: Vec<AzStatus>, iterations: &[AzIteration], head: &str) -> Vec<CheckRunInfo> {
    let at_head = |i: &AzIteration| i.source_ref_commit.as_ref().is_some_and(|c| c.commit_id == head);
    let current: Vec<u64> = iterations.iter().filter(|i| at_head(i)).map(|i| i.id).collect();
    statuses.retain(|s| s.iteration_id.is_some_and(|id| current.contains(&id)));
    statuses.sort_by_key(|s| s.id);
    let mut latest = std::collections::BTreeMap::<String, CheckRunInfo>::new();
    for s in statuses {
        let name = s
            .context
            .as_ref()
            .map(|c| match &c.genre {
                Some(g) if !g.is_empty() => format!("{g}/{}", c.name),
                _ => c.name.clone(),
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "azure/status".into());
        let state = classify_azure_status(&s.state);
        latest.insert(
            name.clone(),
            CheckRunInfo {
                name,
                state,
                conclusion: Some(s.state),
                details_url: s.target_url,
            },
        );
    }
    latest.into_values().collect()
}

#[must_use]
pub(crate) fn classify_azure_status(raw: &str) -> CheckState {
    match raw.trim().to_ascii_lowercase().as_str() {
        "succeeded" | "notapplicable" => CheckState::Pass,
        "pending" | "notset" | "" => CheckState::Pending,
        _ => CheckState::Fail,
    }
}

#[derive(Deserialize)]
struct AzList<T> {
    #[serde(default = "Vec::new")]
    value: Vec<T>,
}

#[derive(Deserialize)]
struct AzIdentity {
    #[serde(rename = "uniqueName")]
    unique_name: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
}

#[derive(Deserialize)]
struct AzWiqlItem {
    id: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzWiqlResponse {
    #[serde(default)]
    work_items: Vec<AzWiqlItem>,
}

#[derive(Deserialize, Default)]
struct AzWorkItemFields {
    #[serde(rename = "System.Title")]
    title: Option<String>,
    #[serde(rename = "System.Description")]
    description: Option<String>,
    #[serde(rename = "System.State")]
    state: Option<String>,
    #[serde(rename = "System.WorkItemType")]
    kind: Option<String>,
    #[serde(rename = "System.Tags")]
    tags: Option<String>,
    #[serde(rename = "System.CreatedDate")]
    created_date: Option<String>,
    #[serde(rename = "System.ChangedDate")]
    changed_date: Option<String>,
    #[serde(rename = "Microsoft.VSTS.Common.ClosedDate")]
    closed_date: Option<String>,
    #[serde(rename = "System.CreatedBy")]
    created_by: Option<AzIdentity>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzWorkItemType {
    name: String,
    #[serde(default)]
    is_disabled: bool,
}

#[derive(Deserialize)]
struct AzTypeRef {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzTypeCategory {
    default_work_item_type: AzTypeRef,
}

#[derive(Deserialize)]
struct AzState {
    name: String,
    #[serde(default)]
    category: String,
}

#[derive(Deserialize)]
struct AzWorkItem {
    id: u64,
    #[serde(default)]
    fields: AzWorkItemFields,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzWorkItemComment {
    #[serde(default)]
    id: u64,
    text: Option<String>,
    created_date: Option<String>,
    created_by: Option<AzIdentity>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzCommentsResponse {
    continuation_token: Option<String>,
    #[serde(default)]
    comments: Vec<AzWorkItemComment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzCommitRef {
    commit_id: String,
}

#[derive(Deserialize)]
struct AzRepoInfo {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzPr {
    pull_request_id: u64,
    title: Option<String>,
    description: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    source_ref_name: String,
    #[serde(default)]
    target_ref_name: String,
    #[serde(default)]
    is_draft: bool,
    merge_status: Option<String>,
    last_merge_source_commit: Option<AzCommitRef>,
    last_merge_commit: Option<AzCommitRef>,
    repository: Option<AzRepoInfo>,
    fork_source: Option<Value>,
    created_by: Option<AzIdentity>,
    creation_date: Option<String>,
    closed_date: Option<String>,
    merge_failure_message: Option<String>,
    labels: Option<Vec<AzLabel>>,
}

impl AzPr {
    fn is_completed(&self) -> bool {
        self.status.eq_ignore_ascii_case("completed")
    }

    fn is_at(&self, head: &str) -> bool {
        let source = self.last_merge_source_commit.as_ref();
        source.is_some_and(|c| c.commit_id.eq_ignore_ascii_case(head))
    }
}

#[derive(Deserialize)]
struct AzLabel {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzThreadComment {
    #[serde(default)]
    id: u64,
    content: Option<String>,
    comment_type: Option<String>,
    author: Option<AzIdentity>,
    published_date: Option<String>,
}

#[derive(Deserialize)]
struct AzThread {
    #[serde(default)]
    comments: Vec<AzThreadComment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzIteration {
    id: u64,
    source_ref_commit: Option<AzCommitRef>,
    common_ref_commit: Option<AzCommitRef>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzChangeItem {
    path: Option<String>,
    #[serde(default)]
    is_folder: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzChangeEntry {
    #[serde(default)]
    change_type: String,
    item: Option<AzChangeItem>,
    original_path: Option<String>,
    source_server_item: Option<String>,
}

fn relative(path: &str) -> Option<String> {
    let path = path.trim_start_matches('/');
    (!path.is_empty()).then(|| path.to_string())
}

impl AzChangeEntry {
    fn is(&self, kind: &str) -> bool {
        self.change_type
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case(kind))
    }

    fn is_folder(&self) -> bool {
        self.item.as_ref().is_some_and(|i| i.is_folder)
    }

    fn path(&self) -> Option<String> {
        self.item.as_ref().and_then(|i| relative(i.path.as_deref()?))
    }

    fn old_path(&self) -> Option<String> {
        let moved = self.original_path.as_deref().or(self.source_server_item.as_deref());
        moved.and_then(relative).or_else(|| self.path())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzChangesResponse {
    next_skip: Option<u64>,
    #[serde(default)]
    change_entries: Vec<AzChangeEntry>,
}

#[derive(Deserialize)]
struct AzStatusContext {
    name: String,
    genre: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzStatus {
    #[serde(default)]
    id: u64,
    iteration_id: Option<u64>,
    #[serde(default)]
    state: String,
    context: Option<AzStatusContext>,
    target_url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProviderKind;
    use crate::test_http::{merge_of, serve};

    #[test]
    fn azure_status_classifier_fails_closed() {
        assert_eq!(classify_azure_status("succeeded"), CheckState::Pass);
        assert_eq!(classify_azure_status("pending"), CheckState::Pending);
        assert_eq!(classify_azure_status("failed"), CheckState::Fail);
        assert_eq!(classify_azure_status("error"), CheckState::Fail);
        assert_eq!(classify_azure_status("mystery"), CheckState::Fail);
    }

    fn answer(request: &str) -> Value {
        let status = |id: u64, iteration: Option<u64>, name: &str, state: &str| json!({ "id": id, "iterationId": iteration, "state": state, "context": { "name": name, "genre": "ci" } });
        let change = |kind: &str, path: &str, old: Option<&str>| json!({ "changeType": kind, "item": { "path": path }, "originalPath": old });
        if request.contains("/statuses") {
            json!({ "value": [
                status(4, Some(2), "build", "succeeded"),
                status(1, Some(1), "lint", "succeeded"),
                status(2, None, "scan", "succeeded"),
                status(3, Some(2), "build", "failed")
            ]})
        } else if request.contains("/changes") && request.contains("$skip=0") {
            json!({ "nextSkip": 2, "changeEntries": [
                change("edit", "/src/a b.rs", None),
                change("edit, rename", "/docs/new.yml", Some("/azure-pipelines.yml"))
            ]})
        } else if request.contains("/changes") {
            json!({ "nextSkip": 0, "changeEntries": [change("add", "/new.rs", None), change("delete", "/gone.rs", None)] })
        } else if request.contains("/iterations") {
            json!({ "value": [
                { "id": 1, "sourceRefCommit": { "commitId": "aaaa" }, "commonRefCommit": { "commitId": "base" } },
                { "id": 2, "sourceRefCommit": { "commitId": "bbbb" }, "commonRefCommit": { "commitId": "base" } }
            ]})
        } else if request.contains("/wiql") {
            json!({ "workItems": [{ "id": 12 }] })
        } else if request.contains("/workitemsbatch") {
            json!({ "value": [{ "id": 12 }] })
        } else {
            json!({ "value": [{
                "pullRequestId": 7, "title": "Add widget", "description": "Closes #12", "status": "active",
                "sourceRefName": "refs/heads/drover/issue-12", "targetRefName": "refs/heads/staging",
                "lastMergeSourceCommit": { "commitId": "bbbb" }, "repository": { "name": "app" }
            }]})
        }
    }

    fn host() -> Result<(AzureHost, crate::test_http::Seen)> {
        let (base, seen) = serve(|request| {
            if request.contains("/items?") {
                let side = if request.contains("version=base") { "old" } else { "new" };
                return (200, format!("same\n{side} line\n"));
            }
            (200, answer(request).to_string())
        })?;
        let mut host = AzureHost::from_config(&HostConfig {
            provider: ProviderKind::Azure,
            slug: "org/proj/app".into(),
            api_url: Some(base),
            web_base: "https://dev.azure.com/org/proj/_git/app".into(),
            token: Some("test-pat".into()),
            poll_ttl_secs: 60,
            timeout_secs: 5,
        })?;
        host.cache = Arc::new(HostCache::new());
        Ok((host, seen))
    }

    #[test]
    fn a_custom_server_gets_only_the_token_from_its_file() -> Result<()> {
        let (base, seen) = serve(|request| (200, answer(request).to_string()))?;
        let build = |url: Option<&str>, token: Option<&str>, in_env: bool| {
            let cfg = HostConfig {
                provider: ProviderKind::Azure,
                slug: "org/proj/logins".into(),
                api_url: url.map(str::to_string),
                web_base: String::new(),
                token: token.map(str::to_string),
                poll_ttl_secs: 60,
                timeout_secs: 5,
            };
            AzureHost::with_env(&cfg, |_| in_env.then(|| "env-pat".to_string()))
        };
        for url in [
            base.as_str(),
            "https://ado.example.com/tfs",
            "https://dev.azure.com.evil.example",
            "https://dev.azure.com@evil.example",
        ] {
            for in_env in [true, false] {
                let error = build(Some(url), None, in_env).err();
                let error = error.with_context(|| format!("{url} got a login"))?;
                assert!(error.to_string().contains("token_file"), "{url}: {error:#}");
            }
        }
        assert_eq!(seen.count(""), 0, "nothing was sent");

        let pat = |pat: &str| format!("Basic {}", crate::http::b64_encode(format!(":{pat}").as_bytes()));
        build(Some(&base), Some("file-pat"), true)?.get_pr(7).ok();
        assert_eq!((seen.count(""), seen.count(&pat("file-pat"))), (1, 1));
        let clear = build(Some("http://ado.example.com"), Some("file-pat"), true).err();
        assert!(clear.is_some_and(|e| e.to_string().contains("https://")));

        for url in [None, Some("https://dev.azure.com/")] {
            assert_eq!(build(url, None, true)?.auth.header(0), Some(pat("env-pat")));
            assert!(matches!(build(url, None, false)?.auth, AzureAuth::Cli(_)));
        }
        Ok(())
    }

    fn host_at(base: String) -> Result<AzureHost> {
        let mut host = host()?.0;
        host.api_base = base;
        Ok(host)
    }

    #[test]
    fn a_merge_counts_only_once_azure_has_completed_it() -> Result<()> {
        let head = "b".repeat(40);
        let (target, grant) = merge_of(7, &head)?;
        let pr = |status: &str, merge: &str, at: &str| json!({ "pullRequestId": 7, "status": status, "mergeStatus": merge, "lastMergeSourceCommit": { "commitId": at } });
        let queued = pr("active", "queued", &head);
        let done = pr("completed", "succeeded", &head);
        let moved = pr("completed", "succeeded", &"c".repeat(40));
        for (reply, later, lands, reads) in [
            (&queued, &queued, false, 1),
            (&queued, &done, true, 1),
            (&done, &queued, true, 0),
            (&moved, &moved, false, 1),
        ] {
            let (reply, later) = (reply.to_string(), later.to_string());
            let (base, seen) = serve(move |request| {
                let body = if request.starts_with("PATCH") { &reply } else { &later };
                (200, body.clone())
            })?;
            let outcome = host_at(base)?.merge_pr(&target, &grant);
            assert_eq!(outcome.is_ok(), lands, "{outcome:?}");
            assert!(outcome.err().is_none_or(|e| e.is::<MergeDeferred>()));
            assert_eq!(seen.count("GET "), reads);
        }
        Ok(())
    }

    #[test]
    fn a_merge_that_times_out_or_meets_a_login_page_is_unconfirmed() -> Result<()> {
        let (target, grant) = merge_of(7, &"b".repeat(40))?;
        let (hold, never) = std::sync::mpsc::channel::<()>();
        let (slow, _) = serve(move |_| {
            assert!(never.recv().is_err());
            (200, String::new())
        })?;
        let (login_page, _) = serve(|_| (203, "<html>Sign in</html>".into()))?;
        for (base, want) in [(slow, "HTTP PATCH"), (login_page, "az login")] {
            let mut host = host_at(base)?;
            host.timeout = Duration::from_millis(300);
            let error = host.merge_pr(&target, &grant).err().context("the merge was believed")?;
            assert!(
                error.is::<MergeDeferred>() && error.to_string().contains(want),
                "{error:#}"
            );
        }
        drop(hold);
        Ok(())
    }

    #[test]
    fn an_expired_cli_token_is_replaced_and_the_request_sent_again() -> Result<()> {
        for refusal in [401, 203] {
            let (base, seen) = serve(move |request| {
                if request.contains("Bearer token-2") {
                    (200, answer(request).to_string())
                } else {
                    (refusal, "<html>Sign in</html>".into())
                }
            })?;
            let mut host = host_at(base)?;
            let login = auth::tests::numbered_login(|_| Some(i64::MAX));
            host.auth = AzureAuth::Cli(Arc::new(login));
            assert_eq!(host.auth.header(0).as_deref(), Some("Bearer token-1"));
            let prs = host.list_open_prs()?;
            assert_eq!(prs.first().map(|p| p.number), Some(7));
            assert_eq!((seen.count("Bearer token-1"), seen.count("/pullrequests?")), (1, 2));
            assert!(prs.first().is_some_and(|p| p.checks.is_some()));
        }
        Ok(())
    }

    #[test]
    fn close_and_merge_times_come_from_azure() -> Result<()> {
        let (base, _) = serve(|request| {
            let body = if request.contains("/workitems/") {
                json!({ "id": 12, "fields": {
                    "System.State": "Done", "System.CreatedDate": "1970-01-01T00:00:10Z",
                    "System.ChangedDate": "1970-01-01T00:00:40Z", "Microsoft.VSTS.Common.ClosedDate": "1970-01-01T00:00:30Z"
                }})
            } else {
                json!({ "pullRequestId": 7, "status": "completed", "creationDate": "1970-01-01T00:00:20Z",
                    "closedDate": "1970-01-01T00:00:50Z", "labels": [{ "name": "feat" }] })
            };
            (200, body.to_string())
        })?;
        let host = host_at(base)?;
        let issue = host.get_issue(12)?;
        assert_eq!(
            (issue.created_at, issue.updated_at, issue.closed_at),
            (10, 40, Some(30))
        );
        let pr = host.get_pr(7)?;
        assert_eq!(
            (pr.created_at, pr.merged_at, pr.labels),
            (20, Some(50), vec!["feat".to_string()])
        );
        Ok(())
    }

    #[test]
    fn only_statuses_of_the_head_iteration_count() -> Result<()> {
        let (host, _) = host()?;
        let prs = host.list_open_prs()?;
        let mut pr = prs.first().cloned().context("missing PR")?;
        assert_eq!((pr.head_branch.as_str(), pr.same_repo), ("drover/issue-12", true));
        for _ in 0..2 {
            let runs = host.pr_check_runs(&pr)?;
            let names: Vec<_> = runs.iter().map(|r| (r.name.as_str(), r.state)).collect();
            assert_eq!(names, [("ci/build", CheckState::Pass)]);
            pr.checks = None;
        }
        pr.head_sha = "cccc".into();
        assert_eq!(
            host.pr_checks(&pr)?,
            CheckState::None,
            "no iteration is at this head yet"
        );
        Ok(())
    }

    #[test]
    fn closing_and_reopening_an_issue_use_the_states_of_its_type() -> Result<()> {
        let agile: &[(&str, &str)] = &[("New", "Proposed"), ("Resolved", "Resolved"), ("Closed", "Completed")];
        let basic: &[(&str, &str)] = &[("To Do", "Proposed"), ("Doing", "InProgress"), ("Done", "Completed")];
        for (kind, states, reopen, want) in [
            ("User Story", agile, false, Some("Closed")),
            ("Issue", basic, false, Some("Done")),
            ("Issue", &[], false, None),
            ("User Story", agile, true, Some("New")),
            ("Issue", basic, true, Some("To Do")),
            ("Issue", &[], true, None),
        ] {
            let (base, seen) = serve(move |request| {
                let list = states
                    .iter()
                    .map(|(name, category)| json!({ "name": name, "category": category }));
                let body = if request.contains("/states?") {
                    json!({ "value": list.collect::<Vec<_>>() })
                } else if request.starts_with("PATCH") && !want.is_some_and(|w| request.contains(&format!("\"{w}\""))) {
                    return (400, "The field 'State' contains a value that is not supported".into());
                } else {
                    json!({ "id": 12, "fields": { "System.WorkItemType": kind, "System.State": "New" } })
                };
                (200, body.to_string())
            })?;
            let host = host_at(base)?;
            let moved = if reopen {
                host.reopen_issue(12)
            } else {
                host.close_issue(12)
            };
            assert_eq!(moved.is_ok(), want.is_some(), "{moved:?}");
            assert_eq!(seen.count("PATCH "), usize::from(want.is_some()));
            assert_eq!(seen.count(&format!("/workitemtypes/{}/states?", encode(kind))), 1);
        }
        Ok(())
    }

    #[test]
    fn a_new_issue_gets_a_type_the_project_has() -> Result<()> {
        let kind = |name: &str, off: bool| json!({ "name": name, "isDisabled": off });
        for (types, backlog, want) in [
            (vec![kind("Epic", false), kind("Issue", false)], None, Some("Issue")),
            (
                vec![kind("Bug", false), kind("Product Backlog Item", false)],
                Some("Product Backlog Item"),
                Some("Product Backlog Item"),
            ),
            (vec![kind("Issue", true)], Some("User Story"), Some("User Story")),
            (vec![kind("Bug", false)], None, None),
        ] {
            let (base, seen) = serve(move |request| {
                let body = if request.contains("/workitemtypes?") {
                    json!({ "value": types })
                } else if request.contains("/workitemtypecategories/Microsoft.RequirementCategory?") {
                    let Some(name) = backlog else {
                        return (404, "no such category".into());
                    };
                    json!({ "defaultWorkItemType": { "name": name } })
                } else {
                    json!({ "id": 12 })
                };
                (200, body.to_string())
            })?;
            let host = host_at(base)?;
            for _ in 0..2 {
                let made = host.create_issue("Add widget", "", &[]);
                assert_eq!(made.is_ok(), want.is_some(), "{made:?}");
            }
            if let Some(want) = want {
                assert_eq!(
                    seen.count(&format!("POST /org/proj/_apis/wit/workitems/${}?", encode(want))),
                    2
                );
                assert_eq!(seen.count("/workitemtypes?"), 1, "the type is read once");
            }
            assert_eq!(seen.count("POST "), if want.is_some() { 2 } else { 0 });
        }
        Ok(())
    }

    #[test]
    fn listed_prs_have_their_full_description() -> Result<()> {
        let full = "Closes #12. ".repeat(60);
        let served = full.clone();
        let (base, _) = serve(move |request| {
            let one = |text: &str| json!({ "pullRequestId": 7, "status": "active", "description": text });
            let body = if request.contains("/pullrequests?") {
                json!({ "value": [one(served.get(..400).unwrap_or_default())] })
            } else if request.contains("/pullrequests/7?") {
                one(&served)
            } else {
                answer(request)
            };
            (200, body.to_string())
        })?;
        let host = host_at(base)?;
        for prs in [host.list_all_prs()?, host.list_open_prs()?] {
            assert_eq!(prs.first().map(|p| p.body.as_str()), Some(full.as_str()));
        }

        let (base, _) = serve(|request| {
            let one = request.contains("/pullrequests/7?");
            (if one { 500 } else { 200 }, answer(request).to_string())
        })?;
        let error = host_at(base)?
            .list_all_prs()
            .err()
            .context("a cut description was exported")?;
        assert!(error.to_string().contains("full description of PR #7"), "{error:#}");
        Ok(())
    }

    #[test]
    fn a_backed_off_host_gets_no_queries_and_no_status_reads() -> Result<()> {
        let (host, seen) = host()?;
        assert!(host.list_open_prs()?.iter().all(|pr| pr.checks.is_some()));
        let sent = seen.count(" ");
        host.cache
            .record_rate_limit(monotonic_now(), Duration::from_secs(60), "HTTP 429".into());
        assert!(host.list_open_prs()?.iter().all(|pr| pr.checks.is_none()));
        let refused = host.list_issues(true).err().context("a query was sent")?;
        assert!(refused.to_string().contains("backed off"), "{refused:#}");
        assert_eq!(seen.count(" "), sent);

        let (limited, seen) = serve(|request| {
            let status = if request.contains("/statuses") { 429 } else { 200 };
            (status, answer(request).to_string())
        })?;
        let host = host_at(limited)?;
        assert!(host.list_open_prs()?.iter().all(|pr| pr.checks.is_none()));
        assert!(host.list_issues(true).is_err());
        assert_eq!(seen.count("/wiql"), 0, "the refused status read is remembered");
        Ok(())
    }

    #[test]
    fn work_item_queries_keep_the_cache() -> Result<()> {
        let (host, seen) = host()?;
        host.pr_changed_files(7)?;
        assert_eq!(host.list_issues(true)?.len(), 1);
        host.pr_changed_files(7)?;
        assert_eq!((seen.count("/iterations?"), seen.count("/wiql")), (1, 1));
        Ok(())
    }

    #[test]
    fn a_pr_diff_shows_the_changed_lines_of_every_page_and_both_names_of_a_rename() -> Result<()> {
        let (host, _) = host()?;
        let files = ["azure-pipelines.yml", "docs/new.yml", "gone.rs", "new.rs", "src/a b.rs"];
        assert_eq!(host.pr_changed_files(7)?, files);
        let diff = host.pr_diff(7)?;
        for part in [
            "+++ b/src/a b.rs",
            "+++ b/new.rs",
            "--- a/gone.rs",
            "-old line",
            "+new line",
        ] {
            assert!(diff.contains(part), "{part} is missing from:\n{diff}");
        }
        let escape = diff::FileText {
            path: "../out".into(),
            text: String::new(),
        };
        assert!(diff::unified(&[escape], &[]).is_err());
        Ok(())
    }
}
