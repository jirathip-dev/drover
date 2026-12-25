use crate::cache::{monotonic_now, shared_cache, HostCache};
use crate::http::{
    cached_read, guarded_read, is_rate_limited, rate_limit_wait, trim_err, HttpPool, HttpRequest, HttpResponse,
};
use crate::login::{ensure_same_origin, filled, process_env, token_host};
use crate::model::{
    evaluate_check_runs, unconfirmed_merge, CheckRunInfo, CheckState, HostComment, HostConfig, HostIssue, HostPr,
    MergeDeferred, MergeRefused, PendingMerge,
};
use crate::{parse_rfc3339, pr_edit_payload, RepoHost};
use anyhow::{anyhow, bail, Context, Result};
use drover_laws::merge::MayMerge;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const OPEN_PRS_GRAPHQL: &str = r"
query($owner: String!, $name: String!, $cursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequests(states: OPEN, first: 100, after: $cursor, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage endCursor }
      nodes {
        id
        number
        title
        body
        state
        headRefName
        headRefOid
        baseRefName
        mergeable
        isDraft
        isCrossRepository
        url
        createdAt
        updatedAt
        author { login }
        headRepository { name }
        headRepositoryOwner { login }
        commits(last: 1) {
          nodes {
            commit {
              statusCheckRollup {
                contexts(first: 100) {
                  pageInfo { hasNextPage endCursor }
                  nodes {
                    __typename
                    ... on CheckRun { name status conclusion detailsUrl }
                    ... on StatusContext { context state targetUrl }
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}";

const MARK_READY_GRAPHQL: &str = r"
mutation($id: ID!) {
  markPullRequestReadyForReview(input: { pullRequestId: $id }) {
    pullRequest { number isDraft }
  }
}";

const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 1000;
const MAX_LISTED_FILES: usize = 3000;
const COMMENT_MAX_BYTES: usize = 65_000;

const GITHUB_API_HOST: &str = "api.github.com";
const GH_TOKEN_VARS: [&str; 4] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];
const GH_ASK_AGAIN: Duration = Duration::from_mins(1);

type GhLogins = BTreeMap<String, (Instant, Option<String>)>;

static GH_LOGINS: Mutex<GhLogins> = Mutex::new(BTreeMap::new());

fn gh_token_command(host: &str) -> Command {
    let mut cmd = Command::new("gh");
    cmd.args(["auth", "token"]).arg(format!("--hostname={host}"));
    for key in GH_TOKEN_VARS {
        cmd.env_remove(key);
    }
    cmd
}

fn gh_login(host: &str) -> Option<String> {
    let mut logins = GH_LOGINS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((asked, token)) = logins.get(host) {
        if token.is_some() || asked.elapsed() < GH_ASK_AGAIN {
            return token.clone();
        }
    }
    let out = gh_token_command(host).output().ok().filter(|out| out.status.success());
    let token = filled(out.map(|out| String::from_utf8_lossy(&out.stdout).into_owned()));
    logins.insert(host.to_string(), (Instant::now(), token.clone()));
    token
}

fn gh_host(api_host: &str) -> Option<&str> {
    if api_host == GITHUB_API_HOST {
        return Some("github.com");
    }
    if api_host == "github.com" || api_host.ends_with(".github.com") {
        return None;
    }
    let tenant = api_host.strip_prefix("api.").filter(|h| h.ends_with(".ghe.com"));
    Some(tenant.unwrap_or(api_host))
}

fn resolve_github_token(
    api_base: &str,
    explicit: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
    gh: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>> {
    let host = token_host(api_base)?;
    if let Some(token) = filled(explicit.map(str::to_string)) {
        return Ok(Some(token));
    }
    let from_gh = || gh_host(&host).and_then(gh);
    if host == GITHUB_API_HOST {
        let from_env = ["GITHUB_TOKEN", "GH_TOKEN"]
            .into_iter()
            .find_map(|key| filled(env(key)));
        return Ok(from_env.or_else(from_gh));
    }
    let token = from_gh().with_context(|| {
        format!("no login for the GitHub server {host}: set the repo's `token_file`, or log `gh` in to that server")
    })?;
    Ok(Some(token))
}

pub struct GithubHost {
    api_base: String,
    web_base: String,
    slug: String,
    owner: String,
    repo: String,
    token: Option<String>,
    cache: Arc<HostCache>,
    poll_ttl: Duration,
    timeout: Duration,
}

impl GithubHost {
    pub fn from_config(cfg: &HostConfig) -> Result<Self> {
        Self::with_logins(cfg, process_env, gh_login)
    }

    fn with_logins(
        cfg: &HostConfig,
        env: impl Fn(&str) -> Option<String>,
        gh: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let (owner, repo) = cfg
            .slug
            .split_once('/')
            .filter(|(o, r)| !o.is_empty() && !r.is_empty() && !r.contains('/'))
            .ok_or_else(|| anyhow!("GitHub slug `{}` must be `<owner>/<repo>`", cfg.slug))?;
        let api_base = cfg
            .api_url
            .as_deref()
            .unwrap_or("https://api.github.com")
            .trim_end_matches('/')
            .to_string();
        let token = resolve_github_token(&api_base, cfg.token.as_deref(), env, gh)?;
        Ok(Self {
            api_base,
            web_base: cfg.web_base.clone(),
            slug: cfg.slug.clone(),
            owner: owner.to_string(),
            repo: repo.to_string(),
            token,
            cache: shared_cache(&cfg.cache_key()),
            poll_ttl: Duration::from_secs(cfg.poll_ttl_secs.max(1)),
            timeout: Duration::from_secs(cfg.timeout_secs.max(5)),
        })
    }

    fn apply_headers(&self, mut req: HttpRequest, accept: &str) -> HttpRequest {
        req = req
            .header("Accept", accept)
            .header("X-GitHub-Api-Version", "2022-11-28")
            .timeout(self.timeout);
        if let Some(tok) = &self.token {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }
        req
    }

    fn url(&self, path: &str) -> Result<String> {
        if path.starts_with("http://") || path.starts_with("https://") {
            ensure_same_origin(&self.api_base, path)?;
            return Ok(path.to_string());
        }
        Ok(format!("{}{path}", self.api_base))
    }

    fn rest_get_cached(&self, path: &str, accept: &str) -> Result<String> {
        let url = self.url(path)?;
        let req = self.apply_headers(HttpRequest::get(url), accept);
        HttpPool::shared()?.cached_get(&self.cache, &format!("GET:{accept}:{path}"), req, self.poll_ttl)
    }

    fn send(&self, method: &str, path: &str, body: Option<&Value>, accept: &str) -> Result<HttpResponse> {
        let url = self.url(path)?;
        let payload = body.map(serde_json::to_string).transpose()?;
        let mut req = self.apply_headers(HttpRequest::with_method(method, url, payload), accept);
        if body.is_some() {
            req = req.header("Content-Type", "application/json");
        }
        HttpPool::shared()?.send(req)
    }

    fn rest_read(&self, method: &str, path: &str, body: Option<&Value>) -> Result<HttpResponse> {
        let resp = guarded_read(&self.cache, || {
            self.send(method, path, body, "application/vnd.github+json")
        })?;
        if !(200..300).contains(&resp.status) {
            bail!(
                "GitHub {method} {path} failed (HTTP {}): {}",
                resp.status,
                trim_err(&resp.body)
            );
        }
        Ok(resp)
    }

    fn rest_write(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, String)> {
        let resp = self.send(method, path, body, "application/vnd.github+json")?;
        if is_rate_limited(&resp) {
            self.cache
                .record_rate_limit(monotonic_now(), rate_limit_wait(&resp), format!("HTTP {}", resp.status));
            bail!("GitHub rate-limited (HTTP {}): {}", resp.status, trim_err(&resp.body));
        }
        if (200..300).contains(&resp.status) {
            self.cache.invalidate();
        }
        Ok((resp.status, resp.body))
    }

    fn set_issue_state(&self, number: u64, state: &str) -> Result<()> {
        let _: Value = self.rest_json(
            "PATCH",
            &format!("/repos/{}/issues/{number}", self.slug),
            Some(&json!({ "state": state })),
        )?;
        Ok(())
    }

    fn rest_json<T: for<'de> Deserialize<'de>>(&self, method: &str, path: &str, body: Option<&Value>) -> Result<T> {
        if method == "GET" {
            let raw = self.rest_get_cached(path, "application/vnd.github+json")?;
            return serde_json::from_str(&raw).with_context(|| format!("parsing GitHub JSON for GET {path}"));
        }
        let (status, raw) = self.rest_write(method, path, body)?;
        if !(200..300).contains(&status) {
            bail!("GitHub {method} {path} failed (HTTP {status}): {}", trim_err(&raw));
        }
        serde_json::from_str(&raw).with_context(|| format!("parsing GitHub JSON for {method} {path}"))
    }

    fn each_page<P: for<'de> Deserialize<'de>>(&self, path: &str, mut take: impl FnMut(P) -> usize) -> Result<()> {
        for page in 1..=MAX_PAGES {
            let sep = if path.contains('?') { '&' } else { '?' };
            let page_path = format!("{path}{sep}per_page={PAGE_SIZE}&page={page}");
            if take(self.rest_json("GET", &page_path, None)?) < PAGE_SIZE {
                return Ok(());
            }
        }
        bail!("GitHub GET {path} has more than {MAX_PAGES} pages")
    }

    fn every<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<Vec<T>> {
        let mut out = Vec::new();
        self.each_page(path, |items: Vec<T>| {
            let got = items.len();
            out.extend(items);
            got
        })?;
        Ok(out)
    }

    fn every_pr(&self, state: &str) -> Result<Vec<HostPr>> {
        let mut prs: Vec<RestPr> = self.every(&format!("/repos/{}/pulls?state={state}", self.slug))?;
        let mut seen = std::collections::HashSet::new();
        prs.retain(|p| seen.insert(p.number));
        Ok(prs.into_iter().map(|p| self.map_rest_pr(p)).collect())
    }

    fn graphql(&self, query: &str, variables: &Value) -> Result<Value> {
        let payload = json!({ "query": query, "variables": variables });
        let resp = self.rest_read("POST", "/graphql", Some(&payload))?;
        let parsed: Value = serde_json::from_str(&resp.body).context("parsing GitHub GraphQL JSON")?;
        if let Some(errs) = parsed.get("errors").and_then(Value::as_array).filter(|a| !a.is_empty()) {
            let msg = errs
                .first()
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("GraphQL error");
            bail!("GitHub GraphQL error: {msg}");
        }
        Ok(parsed)
    }

    fn map_rest_issue(&self, i: RestIssue) -> HostIssue {
        let url = if i.html_url.is_empty() {
            format!("{}/issues/{}", self.web_base, i.number)
        } else {
            i.html_url
        };
        HostIssue {
            number: i.number,
            title: i.title,
            body: i.body.unwrap_or_default(),
            state: i.state.to_ascii_lowercase(),
            labels: i.labels.into_iter().map(|l| l.name).collect(),
            url,
            created_at: parse_rfc3339(&i.created_at).unwrap_or(0),
            updated_at: parse_rfc3339(&i.updated_at).unwrap_or(0),
            closed_at: i.closed_at.as_deref().and_then(parse_rfc3339),
            author: i.user.map(|u| u.login).filter(|s| !s.is_empty()),
        }
    }

    fn map_rest_pr(&self, p: RestPr) -> HostPr {
        let expected_slug = slug_from_pr_url(&p.html_url);
        let expected = expected_slug.as_deref().unwrap_or(&self.slug);
        let url = if p.html_url.is_empty() {
            format!("{}/pull/{}", self.web_base, p.number)
        } else {
            p.html_url
        };
        let same_repo = p
            .head
            .repo
            .as_ref()
            .and_then(|r| r.full_name.as_deref())
            .is_some_and(|head_full| head_full.eq_ignore_ascii_case(expected));
        let mergeable = p.mergeable.unwrap_or(true);
        let state = if p.merged || p.merged_at.is_some() {
            "merged".into()
        } else {
            p.state.to_ascii_lowercase()
        };
        HostPr {
            number: p.number,
            issue: None,
            title: p.title,
            body: p.body.unwrap_or_default(),
            state,
            head_branch: p.head.ref_name,
            head_sha: p.head.sha,
            base_branch: p.base.ref_name,
            same_repo,
            mergeable,
            draft: p.draft,
            url,
            author: p.user.map(|u| u.login).filter(|s| !s.is_empty()),
            created_at: parse_rfc3339(&p.created_at).unwrap_or(0),
            updated_at: parse_rfc3339(&p.updated_at).unwrap_or(0),
            merged_at: p.merged_at.as_deref().and_then(parse_rfc3339),
            labels: p.labels.into_iter().map(|l| l.name).collect(),
            checks: None,
        }
    }

    fn map_gql_pr(&self, p: GqlPr) -> HostPr {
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
        let contexts = p
            .commits
            .and_then(|c| c.nodes.into_iter().next())
            .and_then(|n| n.commit.status_check_rollup)
            .map(|r| r.contexts);
        let checks = match contexts {
            Some(list) if list.page_info.has_next_page => None,
            Some(list) => Some(list.nodes.into_iter().filter_map(map_gql_context).collect()),
            None => Some(Vec::new()),
        };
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
            created_at: parse_rfc3339(&p.created_at).unwrap_or(0),
            updated_at: parse_rfc3339(&p.updated_at).unwrap_or(0),
            merged_at: None,
            labels: Vec::new(),
            checks,
        }
    }

    fn list_issues_paginated(&self, state: &str) -> Result<Vec<HostIssue>> {
        let mut out = Vec::new();
        let mut next = Some(format!("/repos/{}/issues?state={state}&per_page=100", self.slug));
        let mut pages = 0usize;
        while let Some(path) = next.take() {
            if pages >= MAX_PAGES {
                bail!("GitHub issue list for {} has more than {MAX_PAGES} pages", self.slug);
            }
            pages += 1;
            let resp = self.rest_read("GET", &path, None)?;
            let items: Vec<RestIssue> = serde_json::from_str(&resp.body).context("parsing GitHub issues page")?;
            for item in items {
                if item.pull_request.is_none() {
                    out.push(self.map_rest_issue(item));
                }
            }
            next = resp.link_next;
        }
        Ok(out)
    }

    fn fetch_open_prs_graphql(&self) -> Result<Vec<HostPr>> {
        let cache_key = format!("GQL:open_prs:{}", self.slug);
        let body = cached_read(&self.cache, &cache_key, self.poll_ttl, || {
            Ok(serde_json::to_string(&self.read_open_prs_graphql()?)?)
        })?;
        serde_json::from_str(&body).context("decoding the cached GitHub PR list")
    }

    fn read_open_prs_graphql(&self) -> Result<Vec<HostPr>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let vars = json!({
                "owner": self.owner,
                "name": self.repo,
                "cursor": cursor,
            });
            let data = self.graphql(OPEN_PRS_GRAPHQL, &vars)?;
            let conn_val = data
                .pointer("/data/repository/pullRequests")
                .ok_or_else(|| anyhow!("missing pullRequests in GitHub GraphQL response"))?;
            let conn: GqlPrConnection =
                serde_json::from_value(conn_val.clone()).context("decoding GitHub GraphQL pullRequests")?;
            for node in conn.nodes {
                out.push(self.map_gql_pr(node));
            }
            if conn.page_info.has_next_page && conn.page_info.end_cursor.is_some() {
                cursor = conn.page_info.end_cursor;
            } else {
                break;
            }
        }
        Ok(out)
    }

    fn fetch_rest_check_runs(&self, sha: &str) -> Result<Vec<CheckRunInfo>> {
        let commit = format!("/repos/{}/commits/{sha}", self.slug);
        let mut out = Vec::new();
        let (mut runs_total, mut statuses_total) = (0, 0);
        self.each_page(&format!("{commit}/check-runs"), |page: RestCheckRunsResponse| {
            let got = page.check_runs.len();
            runs_total = page.total_count;
            out.extend(page.check_runs.into_iter().map(|r| CheckRunInfo {
                state: classify_check_run(r.status.as_deref(), r.conclusion.as_deref()),
                name: r.name,
                conclusion: r.conclusion,
                details_url: r.details_url,
            }));
            got
        })?;
        self.each_page(&format!("{commit}/status"), |page: RestCombinedStatus| {
            let got = page.statuses.len();
            statuses_total = page.total_count;
            out.extend(page.statuses.into_iter().map(|s| CheckRunInfo {
                name: s.context,
                state: classify_status_context(Some(s.state.as_str())),
                conclusion: Some(s.state),
                details_url: s.target_url,
            }));
            got
        })?;
        let total: usize = runs_total + statuses_total;
        if out.len() < total {
            bail!("GitHub listed {} of {total} checks for {sha}", out.len());
        }
        Ok(out)
    }
}

impl RepoHost for GithubHost {
    fn provider_name(&self) -> &'static str {
        "github"
    }

    fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>> {
        let state = if open_only { "open" } else { "all" };
        let path = format!("/repos/{}/issues?state={state}&per_page=100", self.slug);
        let raw = self.rest_get_cached(&path, "application/vnd.github+json")?;
        let items: Vec<RestIssue> = serde_json::from_str(&raw).context("parsing GitHub issues")?;
        Ok(items
            .into_iter()
            .filter(|i| i.pull_request.is_none())
            .map(|i| self.map_rest_issue(i))
            .collect())
    }

    fn list_all_open_issues(&self) -> Result<Vec<HostIssue>> {
        self.list_issues_paginated("open")
    }

    fn list_all_issues(&self) -> Result<Vec<HostIssue>> {
        self.list_issues_paginated("all")
    }

    fn get_issue(&self, number: u64) -> Result<HostIssue> {
        let item: RestIssue = self.rest_json("GET", &format!("/repos/{}/issues/{number}", self.slug), None)?;
        Ok(self.map_rest_issue(item))
    }

    fn list_issue_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        let items: Vec<RestComment> = self.every(&format!("/repos/{}/issues/{number}/comments", self.slug))?;
        Ok(items
            .into_iter()
            .map(|c| crate::map_rest_comment(c.id, c.user.map(|u| u.login), c.body, &c.created_at))
            .collect())
    }

    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue> {
        let payload = json!({ "title": title, "body": body, "labels": labels });
        let item: RestIssue = self.rest_json("POST", &format!("/repos/{}/issues", self.slug), Some(&payload))?;
        Ok(self.map_rest_issue(item))
    }

    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        let _: Value = self.rest_json(
            "POST",
            &format!("/repos/{}/issues/{number}/comments", self.slug),
            Some(&json!({ "body": body })),
        )?;
        Ok(())
    }

    fn comment_max_bytes(&self) -> Option<usize> {
        Some(COMMENT_MAX_BYTES)
    }

    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
        let _: Value = self.rest_json(
            "PATCH",
            &format!("/repos/{}/issues/{number}", self.slug),
            Some(&json!({ "body": body })),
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
        let _: Value = self.rest_json(
            "POST",
            &format!("/repos/{}/issues/{number}/labels", self.slug),
            Some(&json!({ "labels": labels })),
        )?;
        Ok(())
    }

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
        if open_only {
            return self.list_open_prs();
        }
        let items: Vec<RestPr> = self.rest_json(
            "GET",
            &format!("/repos/{}/pulls?state=all&per_page=100", self.slug),
            None,
        )?;
        Ok(items.into_iter().map(|p| self.map_rest_pr(p)).collect())
    }

    fn list_open_prs(&self) -> Result<Vec<HostPr>> {
        if self.token.is_some() {
            if let Ok(prs) = self.fetch_open_prs_graphql() {
                return Ok(prs);
            }
        }
        self.every_pr("open")
    }

    fn list_all_prs(&self) -> Result<Vec<HostPr>> {
        self.every_pr("all")
    }

    fn get_pr(&self, number: u64) -> Result<HostPr> {
        let item: RestPr = self.rest_json("GET", &format!("/repos/{}/pulls/{number}", self.slug), None)?;
        Ok(self.map_rest_pr(item))
    }

    fn list_pr_comments(&self, number: u64) -> Result<Vec<HostComment>> {
        let mut comments = self.list_issue_comments(number)?;
        let pull = format!("/repos/{}/pulls/{number}", self.slug);
        let reviews: Vec<RestReview> = self.every(&format!("{pull}/reviews"))?;
        comments.extend(reviews.into_iter().filter_map(RestReview::into_comment));
        let inline: Vec<RestInlineComment> = self.every(&format!("{pull}/comments"))?;
        comments.extend(inline.into_iter().map(RestInlineComment::into_comment));
        Ok(comments)
    }

    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
        let payload = json!({ "title": title, "body": body, "head": head, "base": base });
        let item: RestPr = self.rest_json("POST", &format!("/repos/{}/pulls", self.slug), Some(&payload))?;
        Ok(self.map_rest_pr(item))
    }

    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        let payload = pr_edit_payload(title, body);
        let _: Value = self.rest_json(
            "PATCH",
            &format!("/repos/{}/pulls/{pr_number}", self.slug),
            Some(&payload),
        )?;
        Ok(())
    }

    fn close_pr(&self, pr_number: u64) -> Result<bool> {
        let _: Value = self.rest_json(
            "PATCH",
            &format!("/repos/{}/pulls/{pr_number}", self.slug),
            Some(&json!({ "state": "closed" })),
        )?;
        Ok(true)
    }

    fn mark_pr_ready(&self, pr_number: u64) -> Result<()> {
        let raw: Value = self.rest_json("GET", &format!("/repos/{}/pulls/{pr_number}", self.slug), None)?;
        let node_id = raw
            .get("node_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("GitHub PR #{pr_number} response missing node_id"))?;
        let _ = self.graphql(MARK_READY_GRAPHQL, &json!({ "id": node_id }))?;
        self.cache.invalidate();
        Ok(())
    }

    fn pr_diff(&self, number: u64) -> Result<String> {
        self.rest_get_cached(
            &format!("/repos/{}/pulls/{number}", self.slug),
            "application/vnd.github.v3.diff",
        )
    }

    fn pr_changed_files(&self, number: u64) -> Result<Vec<String>> {
        let files: Vec<RestChangedFile> = self.every(&format!("/repos/{}/pulls/{number}/files", self.slug))?;
        if files.len() >= MAX_LISTED_FILES {
            bail!("PR #{number} changes too many files for GitHub to list them all");
        }
        Ok(files
            .into_iter()
            .flat_map(|f| f.previous_filename.into_iter().chain([f.filename]))
            .collect())
    }

    fn pr_checks(&self, pr: &HostPr) -> Result<CheckState> {
        let runs = self.pr_check_runs(pr)?;
        Ok(evaluate_check_runs(&runs, &[]))
    }

    fn pr_check_runs(&self, pr: &HostPr) -> Result<Vec<CheckRunInfo>> {
        if let Some(runs) = &pr.checks {
            return Ok(runs.clone());
        }
        if pr.head_sha.is_empty() {
            return Ok(Vec::new());
        }
        self.fetch_rest_check_runs(&pr.head_sha)
    }

    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()> {
        let payload = json!({
            "state": state,
            "context": context,
            "description": description,
        });
        let _: Value = self.rest_json("POST", &format!("/repos/{}/statuses/{sha}", self.slug), Some(&payload))?;
        Ok(())
    }

    fn merge_commit(&self, pr_number: u64) -> Result<Option<String>> {
        let raw: Value = self.rest_json("GET", &format!("/repos/{}/pulls/{pr_number}", self.slug), None)?;
        let merged = raw.get("merged").and_then(Value::as_bool).unwrap_or(false);
        let sha = raw.get("merge_commit_sha").and_then(Value::as_str);
        Ok(sha.filter(|_| merged).map(str::to_string))
    }

    fn merge_pr(&self, target: &PendingMerge, grant: &MayMerge) -> Result<()> {
        let pr_number = target.pr;
        let sha = grant.head().to_string();
        let payload = json!({
            "sha": sha,
            "merge_method": "squash",
        });
        let (status, body) = self
            .rest_write(
                "PUT",
                &format!("/repos/{}/pulls/{pr_number}/merge", self.slug),
                Some(&payload),
            )
            .map_err(|e| unconfirmed_merge("GitHub", pr_number, &e))?;
        if (200..300).contains(&status) {
            let reply: Value = serde_json::from_str(&body).unwrap_or_default();
            if reply.get("merged").and_then(Value::as_bool) != Some(true) {
                let why = anyhow!("HTTP {status}: {}", trim_err(&body));
                return Err(unconfirmed_merge("GitHub", pr_number, &why));
            }
            if !target.branch.is_empty() && !drover_laws::merge::is_main(target.branch.as_bytes()) {
                drop(self.rest_write(
                    "DELETE",
                    &format!("/repos/{}/git/refs/heads/{}", self.slug, target.branch),
                    None,
                ));
            }
            return Ok(());
        }
        let detail = trim_err(&body);
        if status == 409 || status == 405 {
            return Err(MergeRefused {
                reason: format!("GitHub merge refused (HTTP {status}): {detail}"),
                refresh: status == 409,
            }
            .into());
        }
        Err(MergeDeferred(format!("GitHub merge failed (HTTP {status}): {detail}")).into())
    }

    fn invalidate_cache(&self) {
        self.cache.invalidate();
    }
}

#[must_use]
pub(crate) fn classify_check_run(status: Option<&str>, conclusion: Option<&str>) -> CheckState {
    let status_u = status.unwrap_or("").trim().to_ascii_uppercase();
    let conc_u = conclusion.unwrap_or("").trim().to_ascii_uppercase();
    if matches!(
        status_u.as_str(),
        "QUEUED" | "IN_PROGRESS" | "PENDING" | "WAITING" | "REQUESTED"
    ) || (conc_u.is_empty() && status_u != "COMPLETED")
    {
        return CheckState::Pending;
    }
    if conc_u.is_empty() {
        return CheckState::Pending;
    }
    match conc_u.as_str() {
        "SUCCESS" | "NEUTRAL" | "SKIPPED" => CheckState::Pass,
        _ => CheckState::Fail,
    }
}

#[must_use]
pub(crate) fn classify_status_context(state: Option<&str>) -> CheckState {
    let state_u = state.unwrap_or("").trim().to_ascii_uppercase();
    match state_u.as_str() {
        "SUCCESS" => CheckState::Pass,
        "PENDING" | "EXPECTED" | "" => CheckState::Pending,
        _ => CheckState::Fail,
    }
}

fn map_gql_context(node: GqlContextNode) -> Option<CheckRunInfo> {
    match node.typename.as_str() {
        "CheckRun" => Some(CheckRunInfo {
            name: node.name.unwrap_or_else(|| "check".into()),
            state: classify_check_run(node.status.as_deref(), node.conclusion.as_deref()),
            conclusion: node.conclusion,
            details_url: node.details_url,
        }),
        "StatusContext" => Some(CheckRunInfo {
            name: node.context.unwrap_or_else(|| "status".into()),
            state: classify_status_context(node.state.as_deref()),
            conclusion: node.state,
            details_url: node.target_url,
        }),
        _ => None,
    }
}

fn slug_from_pr_url(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let mut parts = rest.split('/').filter(|s| !s.is_empty());
    let _host = parts.next()?;
    let owner = parts.next()?;
    let repo = parts.next()?;
    let kind = parts.next()?;
    (kind == "pull").then(|| format!("{owner}/{repo}"))
}

#[derive(Deserialize)]
struct RestLabel {
    name: String,
}

#[derive(Deserialize)]
struct RestUser {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize)]
struct RestIssue {
    number: u64,
    title: String,
    body: Option<String>,
    state: String,
    #[serde(default)]
    labels: Vec<RestLabel>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    closed_at: Option<String>,
    #[serde(default)]
    user: Option<RestUser>,
    #[serde(default)]
    pull_request: Option<Value>,
}

#[derive(Deserialize)]
struct RestReview {
    #[serde(default)]
    id: u64,
    user: Option<RestUser>,
    body: Option<String>,
    #[serde(default)]
    state: String,
    submitted_at: Option<String>,
}

impl RestReview {
    fn into_comment(self) -> Option<HostComment> {
        let body = self.body.unwrap_or_default();
        let state = self.state.to_ascii_lowercase().replace('_', " ");
        if state == "pending" || state == "commented" && body.trim().is_empty() {
            return None;
        }
        let text = format!("Review: {state}\n\n{body}").trim_end().to_string();
        let at = self.submitted_at.unwrap_or_default();
        Some(crate::map_rest_comment(
            self.id,
            self.user.map(|u| u.login),
            Some(text),
            &at,
        ))
    }
}

#[derive(Deserialize)]
struct RestInlineComment {
    #[serde(default)]
    id: u64,
    user: Option<RestUser>,
    body: Option<String>,
    #[serde(default)]
    path: String,
    line: Option<u64>,
    original_line: Option<u64>,
    #[serde(default)]
    created_at: String,
}

impl RestInlineComment {
    fn into_comment(self) -> HostComment {
        let line = self.line.or(self.original_line).map_or_default(|n| format!(":{n}"));
        let body = self.body.unwrap_or_default();
        let text = format!("Review comment on `{}{line}`:\n\n{body}", self.path);
        crate::map_rest_comment(self.id, self.user.map(|u| u.login), Some(text), &self.created_at)
    }
}

#[derive(Deserialize)]
struct RestComment {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    user: Option<RestUser>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    created_at: String,
}

#[derive(Deserialize)]
struct RestRepoRef {
    #[serde(default)]
    full_name: Option<String>,
}

#[derive(Deserialize)]
struct RestBranch {
    #[serde(rename = "ref")]
    ref_name: String,
    sha: String,
    #[serde(default)]
    repo: Option<RestRepoRef>,
}

#[derive(Deserialize)]
struct RestPr {
    number: u64,
    title: String,
    body: Option<String>,
    state: String,
    head: RestBranch,
    base: RestBranch,
    mergeable: Option<bool>,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    merged_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    user: Option<RestUser>,
    #[serde(default)]
    labels: Vec<RestLabel>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
}

#[derive(Deserialize)]
struct RestChangedFile {
    filename: String,
    previous_filename: Option<String>,
}

#[derive(Deserialize)]
struct RestCheckRun {
    name: String,
    status: Option<String>,
    conclusion: Option<String>,
    details_url: Option<String>,
}

#[derive(Deserialize)]
struct RestCheckRunsResponse {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    check_runs: Vec<RestCheckRun>,
}

#[derive(Deserialize)]
struct RestStatusEntry {
    context: String,
    state: String,
    target_url: Option<String>,
}

#[derive(Deserialize)]
struct RestCombinedStatus {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    statuses: Vec<RestStatusEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlPageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlPrConnection {
    page_info: GqlPageInfo,
    nodes: Vec<GqlPr>,
}

#[derive(Deserialize)]
struct GqlLogin {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize)]
struct GqlRepoName {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlContextNode {
    #[serde(rename = "__typename", default)]
    typename: String,
    name: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    details_url: Option<String>,
    context: Option<String>,
    state: Option<String>,
    target_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlContextList {
    page_info: GqlPageInfo,
    #[serde(default)]
    nodes: Vec<GqlContextNode>,
}

#[derive(Deserialize)]
struct GqlRollup {
    contexts: GqlContextList,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlCommitInner {
    status_check_rollup: Option<GqlRollup>,
}

#[derive(Deserialize)]
struct GqlCommitNode {
    commit: GqlCommitInner,
}

#[derive(Deserialize)]
struct GqlCommits {
    #[serde(default)]
    nodes: Vec<GqlCommitNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlPr {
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
    head_repository: Option<GqlRepoName>,
    #[serde(default)]
    head_repository_owner: Option<GqlLogin>,
    #[serde(default)]
    url: String,
    #[serde(default)]
    author: Option<GqlLogin>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    commits: Option<GqlCommits>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::HostCache;
    use crate::model::ProviderKind;
    use crate::test_http::{merge_of, serve, NO_ANSWER};

    #[test]
    fn startup_failure_stale_and_unknown_conclusions_fail_closed() {
        assert_eq!(
            classify_check_run(Some("COMPLETED"), Some("STARTUP_FAILURE")),
            CheckState::Fail
        );
        assert_eq!(classify_check_run(Some("COMPLETED"), Some("STALE")), CheckState::Fail);
        assert_eq!(
            classify_check_run(Some("COMPLETED"), Some("UNKNOWN_NEW")),
            CheckState::Fail
        );
        assert_eq!(classify_check_run(Some("COMPLETED"), Some("SUCCESS")), CheckState::Pass);
        assert_eq!(classify_check_run(Some("COMPLETED"), Some("SKIPPED")), CheckState::Pass);
        assert_eq!(classify_check_run(Some("IN_PROGRESS"), None), CheckState::Pending);
        assert_eq!(classify_status_context(Some("SUCCESS")), CheckState::Pass);
        assert_eq!(classify_status_context(Some("PENDING")), CheckState::Pending);
        assert_eq!(classify_status_context(Some("WEIRD")), CheckState::Fail);
    }

    fn host(base: &str) -> Result<GithubHost> {
        let mut host = GithubHost::from_config(&HostConfig {
            provider: ProviderKind::Github,
            slug: "o/r".into(),
            api_url: Some(base.into()),
            web_base: "https://github.com/o/r".into(),
            token: Some("test-tok".into()),
            poll_ttl_secs: 60,
            timeout_secs: 5,
        })?;
        host.cache = Arc::new(HostCache::new());
        Ok(host)
    }

    fn no_token(api_url: Option<&str>) -> HostConfig {
        HostConfig {
            provider: ProviderKind::Github,
            slug: "o/logins".into(),
            api_url: api_url.map(str::to_string),
            web_base: "https://github.com/o/logins".into(),
            token: None,
            poll_ttl_secs: 60,
            timeout_secs: 5,
        }
    }

    fn github_com_env(key: &str) -> Option<String> {
        GH_TOKEN_VARS.contains(&key).then(|| "env-login".to_string())
    }

    fn github_com_gh(host: &str) -> Option<String> {
        (host == "github.com").then(|| "gh-login".to_string())
    }

    #[test]
    fn a_custom_server_never_gets_the_login_for_github_com() -> Result<()> {
        let (base, seen) = serve(|_| (200, "[]".into()))?;
        for url in [
            base.as_str(),
            "https://ghe.example.com/api/v3",
            "https://api.github.com.evil.example",
            "https://api.github.com@evil.example",
            "https://uploads.github.com",
            "https://github.com",
        ] {
            let built = GithubHost::with_logins(&no_token(Some(url)), github_com_env, github_com_gh);
            let error = built.err().with_context(|| format!("{url} got a login"))?;
            assert!(error.to_string().contains("token_file"), "{url}: {error:#}");
        }
        assert_eq!(seen.count(""), 0, "nothing was sent");

        let own = |host: &str| (host == "127.0.0.1").then(|| "own-login".to_string());
        GithubHost::with_logins(&no_token(Some(&base)), github_com_env, own)?.list_all_prs()?;
        assert_eq!((seen.count(""), seen.count("Bearer own-login")), (1, 1));
        Ok(())
    }

    #[test]
    fn github_com_still_uses_the_environment_and_then_gh() -> Result<()> {
        let none = |_: &str| None;
        for url in [None, Some("https://api.github.com/"), Some("https://API.github.com")] {
            let cfg = no_token(url);
            let token = |host: GithubHost| host.token;
            let from_env = GithubHost::with_logins(&cfg, github_com_env, github_com_gh).map(token)?;
            assert_eq!(from_env.as_deref(), Some("env-login"));
            let from_gh = GithubHost::with_logins(&cfg, none, github_com_gh).map(token)?;
            assert_eq!(from_gh.as_deref(), Some("gh-login"));
            assert_eq!(GithubHost::with_logins(&cfg, none, none).map(token)?, None);
        }
        Ok(())
    }

    #[test]
    fn a_token_file_works_on_a_custom_server_but_not_in_clear_text() -> Result<()> {
        let (base, seen) = serve(|_| (200, "[]".into()))?;
        let with_file = |url: &str| {
            let mut cfg = no_token(Some(url));
            cfg.token = Some(" file-token\n".into());
            GithubHost::with_logins(&cfg, github_com_env, github_com_gh)
        };
        with_file(&base)?.list_all_prs()?;
        assert_eq!(seen.count("Bearer file-token"), 1);
        assert_eq!(
            with_file("https://ghe.example.com/api/v3")?.token.as_deref(),
            Some("file-token")
        );
        for url in ["http://ghe.example.com/api/v3", "http://api.github.com"] {
            let error = with_file(url).err().context("a token would cross the network")?;
            assert!(error.to_string().contains("https://"), "{error:#}");
        }
        Ok(())
    }

    #[test]
    fn a_next_page_on_another_server_gets_no_token() -> Result<()> {
        let (other, seen) = serve(|_| (200, "[]".into()))?;
        let host = host("http://127.0.0.1:1")?;
        assert!(host.rest_read("GET", &format!("{other}/issues?page=2"), None).is_err());
        assert!(host.rest_get_cached(&format!("{other}/issues"), "a/b").is_err());
        assert_eq!(seen.count(""), 0);
        Ok(())
    }

    #[test]
    fn gh_is_asked_for_one_server_and_ignores_token_variables() {
        for (api, want) in [
            ("api.github.com", Some("github.com")),
            ("ghe.example.com", Some("ghe.example.com")),
            ("api.acme.ghe.com", Some("acme.ghe.com")),
            ("api.example.com", Some("api.example.com")),
            ("gist.github.com", None),
        ] {
            assert_eq!(gh_host(api), want);
        }
        let cmd = gh_token_command("ghe.example.com");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["auth", "token", "--hostname=ghe.example.com"]);
        for key in GH_TOKEN_VARS {
            assert!(cmd.get_envs().any(|(k, v)| k == key && v.is_none()), "{key}");
        }
    }

    fn gql_prs(more_checks: bool) -> String {
        let contexts = json!({
            "pageInfo": { "hasNextPage": more_checks, "endCursor": null },
            "nodes": [{ "__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS" }]
        });
        json!({ "data": { "repository": { "pullRequests": {
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": [{
                "number": 42, "title": "Fast PR", "body": "Fixes #1", "state": "OPEN",
                "headRefName": "drover/issue-1", "headRefOid": "aaaa", "baseRefName": "staging",
                "mergeable": "MERGEABLE", "isCrossRepository": false, "url": "https://github.com/o/r/pull/42",
                "headRepository": { "name": "r" }, "headRepositoryOwner": { "login": "o" },
                "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "contexts": contexts } } }] }
            }]
        }}}})
        .to_string()
    }

    fn rest_pr(number: usize, extra: &Value) -> Value {
        let mut pr = json!({
            "number": number, "title": "t", "body": null, "state": "closed",
            "head": { "ref": "b", "sha": "aaaa" }, "base": { "ref": "staging", "sha": "bbbb" }
        });
        if let (Some(pr), Some(extra)) = (pr.as_object_mut(), extra.as_object()) {
            pr.extend(extra.clone());
        }
        pr
    }

    fn page_of(request: &str, total: usize, item: impl Fn(usize) -> Value) -> Vec<Value> {
        let start = if request.contains("&page=1 ") { 0 } else { 100 };
        (start..total.min(start + 100)).map(item).collect()
    }

    #[test]
    fn graphql_fetches_open_prs_and_checks_in_one_call_and_keeps_the_cache() -> Result<()> {
        let (base, seen) = serve(|request| {
            let issue = json!({ "number": 1, "title": "t", "body": null, "state": "open" });
            (
                200,
                if request.contains("/graphql") {
                    gql_prs(false)
                } else {
                    issue.to_string()
                },
            )
        })?;
        let host = host(&base)?;
        host.get_issue(1)?;
        let prs = host.list_open_prs()?;
        let pr = prs.first().ok_or_else(|| anyhow!("missing PR"))?;
        assert!(pr.same_repo);
        assert_eq!(host.pr_checks(pr)?, CheckState::Pass);
        assert_eq!(host.list_open_prs()?.len(), 1);
        host.get_issue(1)?;
        assert_eq!((seen.count("/graphql"), seen.count("/issues/1")), (1, 1));
        host.close_issue(1)?;
        host.get_issue(1)?;
        assert_eq!(
            seen.count("GET /repos/o/r/issues/1"),
            2,
            "a write still clears the cache"
        );
        host.reopen_issue(1)?;
        assert_eq!(seen.count("PATCH /repos/o/r/issues/1"), 2);
        assert_eq!((seen.count(r#""closed""#), seen.count(r#""open""#)), (1, 1));
        Ok(())
    }

    #[test]
    fn a_rate_limited_or_failing_host_is_left_alone_and_the_last_pr_list_is_kept() -> Result<()> {
        for (status, asked) in [(429, 1), (502, 3), (NO_ANSWER, 3)] {
            for known in [false, true] {
                let (base, seen) = serve(move |_| (status, String::new()))?;
                let mut host = host(&base)?;
                host.poll_ttl = Duration::ZERO;
                if known {
                    let (up, _) = serve(|_| (200, gql_prs(false)))?;
                    let down = std::mem::replace(&mut host.api_base, up);
                    assert_eq!(host.list_open_prs()?.len(), 1);
                    host.api_base = down;
                }
                for _ in 0..4 {
                    let prs = host.list_open_prs();
                    assert_eq!(prs.ok().map(|p| p.len()), known.then_some(1), "HTTP {status}");
                }
                let sent = (seen.count(" "), seen.count("/graphql"));
                if known {
                    assert_eq!(sent, (asked, asked), "HTTP {status}");
                } else {
                    assert_eq!(sent.0, asked, "HTTP {status}");
                }
                assert!(host.list_all_open_issues().is_err());
                assert_eq!(seen.count("/issues"), 0, "paged reads wait too");
            }
        }
        Ok(())
    }

    #[test]
    fn a_failure_past_the_first_hundred_checks_is_seen() -> Result<()> {
        for (listed, want) in [(102, Some(CheckState::Fail)), (101, None)] {
            let (base, _) = serve(move |request| {
                let body = if request.contains("/graphql") {
                    return (200, gql_prs(true));
                } else if request.contains("/check-runs") {
                    json!({ "total_count": 101, "check_runs": page_of(request, 101, |n| {
                        json!({ "name": format!("c{n}"), "status": "completed", "conclusion": "success" })
                    })})
                } else {
                    let statuses = page_of(
                        request,
                        listed,
                        |n| json!({ "context": format!("s{n}"), "state": if n == 101 { "failure" } else { "success" } }),
                    );
                    json!({ "total_count": 102, "statuses": statuses })
                };
                (200, body.to_string())
            })?;
            let host = host(&base)?;
            let prs = host.list_open_prs()?;
            let pr = prs.first().ok_or_else(|| anyhow!("missing PR"))?;
            assert_eq!(host.pr_checks(pr).ok(), want, "{listed} of 102 statuses listed");
        }
        Ok(())
    }

    #[test]
    fn a_merge_needs_githubs_word_that_it_landed() -> Result<()> {
        let (target, grant) = merge_of(7, &"b".repeat(40))?;
        for (reply, lands) in [
            (r#"{"merged":true}"#, true),
            (r#"{"merged":false}"#, false),
            ("", false),
        ] {
            let (base, seen) = serve(move |_| (200, reply.to_string()))?;
            let outcome = host(&base)?.merge_pr(&target, &grant);
            assert_eq!(outcome.is_ok(), lands, "{reply}: {outcome:?}");
            assert!(outcome.err().is_none_or(|e| e.is::<MergeDeferred>()));
            assert_eq!(
                seen.count("DELETE "),
                usize::from(lands),
                "the branch goes only after the merge"
            );
        }
        Ok(())
    }

    #[test]
    fn reviews_inline_comments_and_real_dates_are_read_for_a_move() -> Result<()> {
        let (base, _) = serve(|request| {
            let user = json!({ "login": "bob" });
            let body = if request.contains("/reviews") {
                json!([
                    { "id": 1, "user": user, "state": "CHANGES_REQUESTED", "body": "Too slow", "submitted_at": "1970-01-01T00:00:20Z" },
                    { "id": 2, "user": user, "state": "COMMENTED", "body": "" },
                    { "id": 3, "user": user, "state": "APPROVED", "body": null, "submitted_at": "1970-01-01T00:00:40Z" }
                ])
            } else if request.contains("/pulls/7/comments") {
                json!([{ "id": 4, "user": user, "path": "src/a.rs", "line": null, "original_line": 9, "body": "Why?",
                    "created_at": "1970-01-01T00:00:30Z" }])
            } else if request.contains("/issues/7/comments") {
                json!([{ "id": 5, "user": user, "body": "Hi", "created_at": "1970-01-01T00:00:10Z" }])
            } else if request.contains("/issues/1 ") {
                json!({ "number": 1, "title": "t", "body": null, "state": "closed", "created_at": "1970-01-01T00:00:10Z",
                    "updated_at": "1970-01-01T00:00:40Z", "closed_at": "1970-01-01T00:00:30Z" })
            } else {
                rest_pr(
                    7,
                    &json!({ "created_at": "1970-01-01T00:00:05Z", "updated_at": "1970-01-01T00:00:50Z",
                    "merged_at": "1970-01-01T00:00:45Z", "labels": [{ "name": "feat" }] }),
                )
            };
            (200, body.to_string())
        })?;
        let host = host(&base)?;
        let read: Vec<_> = host
            .list_pr_comments(7)?
            .into_iter()
            .map(|c| (c.created_at, c.body))
            .collect();
        let want = [
            (10, "Hi"),
            (20, "Review: changes requested\n\nToo slow"),
            (40, "Review: approved"),
            (30, "Review comment on `src/a.rs:9`:\n\nWhy?"),
        ];
        assert_eq!(read, want.map(|(at, body)| (at, body.to_string())));
        let pr = host.get_pr(7)?;
        assert_eq!((pr.created_at, pr.updated_at, pr.merged_at), (5, 50, Some(45)));
        assert_eq!(pr.labels, ["feat"]);
        let issue = host.get_issue(1)?;
        assert_eq!((issue.updated_at, issue.closed_at), (40, Some(30)));
        Ok(())
    }

    #[test]
    fn merged_prs_and_every_page_of_prs_are_reported() -> Result<()> {
        let (base, _) = serve(|request| {
            let body = if request.contains("/graphql") {
                return (502, String::new());
            } else if request.contains("/files") {
                json!([{ "filename": "docs/old.yml", "previous_filename": ".github/workflows/ci.yml" }])
            } else if request.contains("/pulls/1 ") {
                rest_pr(1, &json!({ "merged": true }))
            } else if request.contains("state=open") {
                json!(page_of(request, 130, |n| rest_pr(n, &json!({ "state": "open" }))))
            } else {
                json!(page_of(request, 130, |n| {
                    rest_pr(
                        n,
                        &if n == 129 {
                            json!({ "merged_at": "2026-12-24T00:00:00Z" })
                        } else {
                            json!({})
                        },
                    )
                }))
            };
            (200, body.to_string())
        })?;
        let host = host(&base)?;
        assert_eq!(host.get_pr(1)?.state, "merged");
        assert_eq!(host.list_open_prs()?.len(), 130);
        let all = host.list_all_prs()?;
        assert_eq!(all.len(), 130);
        let merged: Vec<u64> = all.iter().filter(|p| p.state == "merged").map(|p| p.number).collect();
        assert_eq!(merged, [129]);
        assert_eq!(host.pr_changed_files(1)?, [".github/workflows/ci.yml", "docs/old.yml"]);
        Ok(())
    }
}
