use crate::config::RepoConfig;
use crate::host::RepoHost;
use crate::model::{CheckState, HostIssue, HostPr, PendingMerge};
use anyhow::{anyhow, Context, Result};
use drover_laws::merge::MayMerge;
use serde::Deserialize;
use serde_json::{json, Value};
use std::process::Command;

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
        let config = self
            .token
            .as_ref()
            .map_or_default(|tok| format!("header = \"Authorization: token {tok}\"\n"));
        let (output, written) =
            crate::process::run_with_stdin(&mut cmd, config.as_bytes()).context("spawning curl for Forgejo API")?;
        written.context("writing curl config for Forgejo API")?;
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

    fn map_pr(&self, r: FjPr) -> HostPr {
        let url = if r.html_url.is_empty() {
            format!("{}/pulls/{}", self.web_base, r.number)
        } else {
            r.html_url
        };
        let state = if r.merged { "merged".into() } else { r.state };
        let same_repo = self.is_same_repo(&r.head, &r.base);
        HostPr {
            number: r.number,
            issue: None,
            title: r.title,
            body: r.body.unwrap_or_default(),
            state,
            head_branch: r.head.branch,
            head_sha: r.head.sha,
            base_branch: r.base.branch,
            same_repo,
            mergeable: r.mergeable.unwrap_or(true),
            draft: r.draft.unwrap_or(false),
            url,
            author: r.user.map(|u| u.login).filter(|s| !s.is_empty()),
            updated_at: super::parse_rfc3339(&r.updated_at).unwrap_or(0),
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
        let payload = json!({ "labels": labels });
        let _: Value = self.request_json("POST", &format!("/issues/{number}/labels"), Some(&payload))?;
        Ok(())
    }

    fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
        let state = if open_only { "open" } else { "all" };
        let items: Vec<FjPr> = self.request_json("GET", &format!("/pulls?state={state}&limit=100"), None)?;
        Ok(items.into_iter().map(|p| self.map_pr(p)).collect())
    }

    fn list_open_prs(&self) -> Result<Vec<HostPr>> {
        let items: Vec<FjPr> = super::collect_pages(
            |p: &FjPr| p.number,
            |page| self.request_json("GET", &format!("/pulls?state=open&limit=100&page={page}"), None),
        )?;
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
struct FjUser {
    #[serde(default)]
    login: String,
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
struct FjRepoRef {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    full_name: Option<String>,
}

#[derive(Deserialize)]
struct FjBranchRef {
    #[serde(rename = "ref", default)]
    branch: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    repo_id: Option<i64>,
    #[serde(default)]
    repo: Option<FjRepoRef>,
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
    #[serde(default)]
    user: Option<FjUser>,
    #[serde(default)]
    updated_at: String,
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

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| s.get(prefix.len()..))?
}

fn strip_wip_prefix(title: &str) -> Option<String> {
    let mut rest = title.trim_start();
    let mut stripped = false;
    loop {
        if let Some(after) = strip_ascii_prefix_ignore_case(rest, "wip:") {
            rest = after.trim_start();
            stripped = true;
        } else if let Some(after) = strip_ascii_prefix_ignore_case(rest, "[wip]") {
            rest = after.trim_start();
            stripped = true;
        } else {
            break;
        }
    }
    stripped.then(|| rest.to_string())
}

#[cfg(test)]
mod tests {
    use super::{strip_wip_prefix, FjPr, ForgejoHost};
    use crate::host::RepoHost;
    use anyhow::Result;
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn test_host() -> ForgejoHost {
        ForgejoHost {
            api_base: "http://forgejo.local".into(),
            web_base: "http://forgejo.local/org/repo".into(),
            slug: "org/repo".into(),
            token: None,
        }
    }

    fn host_at(addr: std::net::SocketAddr) -> ForgejoHost {
        ForgejoHost {
            api_base: format!("http://{addr}"),
            web_base: format!("http://{addr}/org/repo"),
            slug: "org/repo".into(),
            token: None,
        }
    }

    fn read_http_request(stream: &TcpStream) -> Result<(String, String, String)> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut req_line = String::new();
        reader.read_line(&mut req_line)?;
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    content_len = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; content_len];
        if content_len > 0 {
            reader.read_exact(&mut body)?;
        }
        Ok((method, path, String::from_utf8_lossy(&body).into_owned()))
    }

    type RecordedRequest = (String, String, String);
    type MockServerHandle = std::thread::JoinHandle<Result<Vec<RecordedRequest>>>;

    fn serve_mock_forgejo<F>(expected_requests: usize, mut handler: F) -> Result<(ForgejoHost, MockServerHandle)>
    where
        F: FnMut(&str, &str, &str) -> String + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let server = std::thread::spawn(move || -> Result<Vec<RecordedRequest>> {
            let mut seen = Vec::new();
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept()?;
                let (method, path, req_body) = read_http_request(&stream)?;
                let resp_body = handler(&method, &path, &req_body);
                seen.push((method, path, req_body));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                stream.write_all(resp.as_bytes())?;
            }
            Ok(seen)
        });
        Ok((host_at(addr), server))
    }

    fn pr_json(number: u64, title: &str, draft: bool) -> String {
        json!({
            "number": number,
            "title": title,
            "body": format!("Fixes #{number}"),
            "state": "open",
            "draft": draft,
            "head": {
                "ref": format!("ext/{number}"),
                "sha": "1111111111111111111111111111111111111111",
                "repo_id": 10,
                "repo": { "id": 10, "full_name": "org/repo" }
            },
            "base": {
                "ref": "staging",
                "sha": "0000000000000000000000000000000000000000",
                "repo_id": 10,
                "repo": { "id": 10, "full_name": "org/repo" }
            }
        })
        .to_string()
    }

    #[test]
    fn strip_wip_prefix_handles_standard_and_edge_cases() {
        assert_eq!(strip_wip_prefix("WIP: Fix login"), Some("Fix login".into()));
        assert_eq!(strip_wip_prefix("[WIP] Fix login"), Some("Fix login".into()));
        assert_eq!(strip_wip_prefix("  wip:Fix login"), Some("Fix login".into()));
        assert_eq!(strip_wip_prefix("[wip]  WIP: Fix login"), Some("Fix login".into()));
        assert_eq!(strip_wip_prefix("WIP:"), Some(String::new()));
        assert_eq!(strip_wip_prefix("Fix login"), None);
        assert_eq!(strip_wip_prefix("Draft: Fix login"), None);
        assert_eq!(strip_wip_prefix("ééé"), None);
    }

    #[test]
    fn forgejo_pr_verifies_same_repo_and_rejects_forks_or_missing_identity() -> Result<()> {
        let host = test_host();
        let same_raw = r#"{"number":1,"title":"Same","body":"Fixes #1","state":"open",
            "head":{"ref":"feat/1","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo_id":10,"repo":{"id":10,"full_name":"org/repo"}},
            "base":{"ref":"staging","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","repo_id":10,"repo":{"id":10,"full_name":"org/repo"}}}"#;
        let fork_raw = r#"{"number":2,"title":"Fork","body":"Fixes #1","state":"open",
            "head":{"ref":"feat/1","sha":"cccccccccccccccccccccccccccccccccccccccc","repo_id":99,"repo":{"id":99,"full_name":"stranger/repo"}},
            "base":{"ref":"staging","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","repo_id":10,"repo":{"id":10,"full_name":"org/repo"}}}"#;
        let deleted_fork_raw = r#"{"number":3,"title":"Deleted","body":"Fixes #1","state":"open",
            "head":{"ref":"feat/1","sha":"dddddddddddddddddddddddddddddddddddddddd","repo_id":99,"repo":null},
            "base":{"ref":"staging","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","repo_id":10,"repo":{"id":10,"full_name":"org/repo"}}}"#;
        let missing_raw = r#"{"number":4,"title":"Missing","body":"Fixes #1","state":"open",
            "head":{"ref":"feat/1","sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"},
            "base":{"ref":"staging","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#;

        assert!(host.map_pr(serde_json::from_str::<FjPr>(same_raw)?).same_repo);
        assert!(!host.map_pr(serde_json::from_str::<FjPr>(fork_raw)?).same_repo);
        assert!(!host.map_pr(serde_json::from_str::<FjPr>(deleted_fork_raw)?).same_repo);
        assert!(!host.map_pr(serde_json::from_str::<FjPr>(missing_raw)?).same_repo);
        Ok(())
    }

    #[test]
    fn forgejo_list_open_prs_paginates_all_open_pages() -> Result<()> {
        let (host, server) = serve_mock_forgejo(3, |_, path, _| {
            if path.contains("page=1") {
                format!("[{}]", pr_json(101, "Open 1", false))
            } else if path.contains("page=2") {
                format!("[{}]", pr_json(12, "Older open", false))
            } else {
                "[]".into()
            }
        })?;
        let prs = host.list_open_prs()?;
        let seen = server
            .join()
            .map_err(|_| anyhow::anyhow!("mock forgejo thread panicked"))??;
        let paths: Vec<&str> = seen.iter().map(|(_, p, _)| p.as_str()).collect();
        assert_eq!(prs.iter().map(|p| p.number).collect::<Vec<_>>(), vec![101, 12]);
        assert!(paths.iter().all(|p| p.contains("state=open")), "{paths:?}");
        assert!(paths.iter().any(|p| p.contains("page=2")), "{paths:?}");
        Ok(())
    }

    #[test]
    fn forgejo_mark_pr_ready_strips_wip_prefix_and_patches_title() -> Result<()> {
        let (host, server) = serve_mock_forgejo(5, |method, path, body| {
            let num: u64 = path.rsplit('/').next().and_then(|s| s.parse().ok()).unwrap_or(0);
            if method == "GET" {
                match num {
                    7 => pr_json(7, "WIP: Fix pagination", true),
                    8 => pr_json(8, "[WIP] Clean up cache", true),
                    _ => pr_json(num, "Already ready", false),
                }
            } else {
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let new_title = parsed.get("title").and_then(Value::as_str).unwrap_or("");
                pr_json(num, new_title, false)
            }
        })?;

        host.mark_pr_ready(7)?;
        host.mark_pr_ready(8)?;
        host.mark_pr_ready(9)?;

        let seen = server
            .join()
            .map_err(|_| anyhow::anyhow!("mock forgejo thread panicked"))??;
        let patches: Vec<(&str, Value)> = seen
            .iter()
            .filter(|(m, _, _)| m == "PATCH")
            .map(|(_, p, b)| (p.as_str(), serde_json::from_str(b).unwrap_or(Value::Null)))
            .collect();
        assert_eq!(patches.len(), 2, "{seen:?}");
        assert_eq!(
            patches.first(),
            Some(&("/api/v1/repos/org/repo/pulls/7", json!({ "title": "Fix pagination" })))
        );
        assert_eq!(
            patches.get(1),
            Some(&("/api/v1/repos/org/repo/pulls/8", json!({ "title": "Clean up cache" })))
        );
        Ok(())
    }

    #[test]
    fn forgejo_mark_pr_ready_rejects_unrecognized_prefix_and_unchanged_draft() -> Result<()> {
        let (host, server) = serve_mock_forgejo(4, |method, path, body| {
            let num: u64 = path.rsplit('/').next().and_then(|s| s.parse().ok()).unwrap_or(0);
            if method == "GET" {
                match num {
                    10 => pr_json(10, "Draft: custom prefix", true),
                    11 => pr_json(11, "WIP:", true),
                    _ => pr_json(num, "WIP: Stubborn draft", true),
                }
            } else {
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let new_title = parsed.get("title").and_then(Value::as_str).unwrap_or("");
                pr_json(num, new_title, true)
            }
        })?;

        let Err(err_prefix) = host.mark_pr_ready(10) else {
            anyhow::bail!("unrecognized prefix must fail before PATCH");
        };
        assert!(err_prefix.to_string().contains("no leading `WIP:`"), "{err_prefix:#}");

        let Err(err_empty) = host.mark_pr_ready(11) else {
            anyhow::bail!("empty stripped title must fail");
        };
        assert!(err_empty.to_string().contains("would be empty"), "{err_empty:#}");

        let Err(err_still_draft) = host.mark_pr_ready(12) else {
            anyhow::bail!("host keeping draft=true after PATCH must fail");
        };
        assert!(
            err_still_draft.to_string().contains("still a draft"),
            "{err_still_draft:#}"
        );

        let seen = server
            .join()
            .map_err(|_| anyhow::anyhow!("mock forgejo thread panicked"))??;
        let patch_paths: Vec<&str> = seen
            .iter()
            .filter(|(m, _, _)| m == "PATCH")
            .map(|(_, p, _)| p.as_str())
            .collect();
        assert_eq!(patch_paths, vec!["/api/v1/repos/org/repo/pulls/12"]);
        Ok(())
    }
}
