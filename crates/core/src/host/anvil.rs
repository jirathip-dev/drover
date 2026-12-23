pub(crate) mod owner;
use crate::config::RepoConfig;
use crate::host::{MergeDeferred, MergeRefused, RepoHost};
use crate::model::{CheckState, HostIssue, HostPr, PendingMerge};
use anyhow::{anyhow, bail, Context, Result};
use drover_laws::merge::MayMerge;
use serde::Deserialize;
use serde_json::{json, Value};
use std::process::Command;

const PR_BUSY: &str = " is busy: ";
const REFUSAL_CHARS: usize = 300;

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
    updated_at: Value,
}

/// `RepoHost` adapter for Anvil (standalone headless local git forge).
pub struct AnvilHost {
    api_base: String,
    web_base: String,
    repo: String,
}

impl AnvilHost {
    pub fn from_config(cfg: &RepoConfig) -> Result<Self> {
        let api_base = cfg
            .api_url
            .as_deref()
            .unwrap_or("http://127.0.0.1:7781")
            .trim_end_matches('/')
            .to_string();
        let web_base = cfg.web_base();
        let repo = cfg.slug.rsplit('/').next().unwrap_or(&cfg.slug).to_string();
        Ok(Self {
            api_base,
            web_base,
            repo,
        })
    }

    fn request_raw(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, String)> {
        let url = format!("{}/api/v1{path}", self.api_base);
        let mut cmd = Command::new("curl");
        cmd.args([
            "-q",
            "--globoff",
            "--max-redirs",
            "0",
            "-sS",
            "--max-time",
            "15",
            "-w",
            "\n%{http_code}",
            "-X",
            method,
        ]);
        if body.is_some() {
            cmd.args(["-H", "Content-Type: application/json", "--data-binary", "@-"]);
        }
        cmd.arg(&url);
        let payload = body.map(serde_json::to_vec).transpose()?.unwrap_or_default();
        let (out, written) =
            crate::process::run_with_stdin(&mut cmd, &payload).with_context(|| format!("curl {method} {url}"))?;
        written.with_context(|| format!("writing body to curl {method} {url}"))?;
        if !out.status.success() {
            bail!("curl {method} {url} failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        let (resp_body, code_str) = raw
            .rsplit_once('\n')
            .ok_or_else(|| anyhow!("unexpected curl response from {url}"))?;
        let status: u16 = code_str.trim().parse().unwrap_or(500);
        Ok((status, resp_body.to_owned()))
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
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
        Ok(HostIssue {
            number,
            title: v.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
            body: v.get("body").and_then(Value::as_str).unwrap_or("").to_string(),
            state: v.get("state").and_then(Value::as_str).unwrap_or("open").to_string(),
            labels,
            url: format!("{}/issues/{number}", self.web_base),
            created_at: v.get("created_at").map_or(0, super::parse_timestamp),
        })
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
            updated_at: super::parse_timestamp(&p.updated_at),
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

    pub(crate) fn recorded_check(&self, sha: &str) -> Result<Value> {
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
        let _ = self.request(
            "PATCH",
            &format!("/repos/{}/issues/{number}", self.repo),
            Some(&json!({ "state": "closed", "actor": "drover" })),
        )?;
        Ok(())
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
        let mut payload = super::pr_edit_payload(title, body);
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

fn check_state(runs: &[Value]) -> CheckState {
    let mut latest = std::collections::BTreeMap::<&str, i64>::new();
    for run in runs {
        let Some(name) = run["name"].as_str().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let stamp = super::parse_timestamp(&run["updated_at"]);
        let newest = latest.entry(name).or_default();
        *newest = (*newest).max(stamp);
    }
    let mut pending = false;
    for run in runs {
        let name = run["name"].as_str().unwrap_or_default();
        let stamp = super::parse_timestamp(&run["updated_at"]);
        if stamp > 0 && latest.get(name).is_some_and(|t| stamp < *t) {
            continue;
        }
        match run["state"].as_str() {
            Some("fail" | "failure" | "error") => return CheckState::Fail,
            Some("pass" | "success") if latest.contains_key(name) => {}
            _ => pending = true,
        }
    }
    if pending {
        CheckState::Pending
    } else if latest.contains_key("drover/checks") {
        CheckState::Pass
    } else {
        CheckState::None
    }
}

#[cfg(test)]
mod tests {
    use super::AnvilHost;
    use crate::host::RepoHost;
    use crate::model::PendingMerge;
    use anyhow::{anyhow, Result};
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    type Served = std::thread::JoinHandle<Result<(String, Value)>>;

    fn one_shot(status: &str, reply: &str) -> Result<(String, Served)> {
        let reply = reply.to_string();
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let status = status.to_string();
        let handle = std::thread::spawn(move || -> Result<(String, Value)> {
            let (stream, _) = listener.accept()?;
            let mut reader = BufReader::new(stream.try_clone()?);
            let mut request_line = String::new();
            reader.read_line(&mut request_line)?;
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line)?;
                if line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        len = v.trim().parse()?;
                    }
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body)?;
            let mut out = stream;
            write!(
                out,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )?;
            let body = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body)?
            };
            Ok((request_line.trim().to_string(), body))
        });
        Ok((base, handle))
    }

    fn host_at(api_base: String) -> AnvilHost {
        AnvilHost {
            api_base,
            web_base: "http://anvil.local/demo".into(),
            repo: "demo".into(),
        }
    }

    const HEAD: &str = "abcdef0123456789abcdef0123456789abcdef01";

    fn target() -> PendingMerge {
        PendingMerge {
            pr: 12,
            head: HEAD.into(),
            branch: "drover/issue-1".into(),
            base: "staging".into(),
        }
    }

    fn reviewed_grant() -> Result<drover_laws::merge::MayMerge> {
        use drover_laws::merge::{grant, Evidence, Facts, Verdict};
        let head = HEAD.parse().map_err(|()| anyhow!("invalid fixture head"))?;
        grant(&Facts {
            head,
            base: b"staging",
            integration: b"staging",
            evidence: Evidence::Reviewed {
                updates: &[],
                verdicts: &[Verdict {
                    at: head,
                    stage: 0,
                    pass: true,
                }],
                stages: 1,
                ci_green: true,
            },
        })
        .map_err(|reason| anyhow!("grant refused: {reason:?}"))
    }

    #[test]
    fn curl_defaults_cannot_redirect_a_reviewed_merge() -> Result<()> {
        if std::env::var_os("DROVER_TEST_REDIRECT").is_none() {
            let home = std::env::temp_dir().join(format!("drover-curl-home-{}", std::process::id()));
            std::fs::create_dir(&home)?;
            std::fs::write(home.join(".curlrc"), "location\n")?;
            let outcome = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "host::anvil::tests::curl_defaults_cannot_redirect_a_reviewed_merge",
                ])
                .env("CURL_HOME", &home)
                .env("DROVER_TEST_REDIRECT", "1")
                .output()?;
            std::fs::remove_file(home.join(".curlrc"))?;
            std::fs::remove_dir(home)?;
            let summary = String::from_utf8_lossy(&outcome.stdout);
            assert!(outcome.status.success() && summary.contains("1 passed"), "{summary}");
            return Ok(());
        }

        let legacy = TcpListener::bind("127.0.0.1:0")?;
        let dest = legacy.local_addr()?;
        let (base, served) = one_shot(
            &format!("307 Temporary Redirect\r\nLocation: http://{dest}/api/v1/repos/demo/prs/12/merge"),
            "",
        )?;
        let result = host_at(base).merge_pr(&target(), &reviewed_grant()?);
        let (line, _) = served.join().map_err(|_| anyhow!("server thread panicked"))??;
        assert_eq!(line, "POST /api/v1/repos/demo/prs/12/merge-reviewed HTTP/1.1");
        assert!(result.is_err_and(|e| e.is::<super::MergeDeferred>() && e.to_string().contains("307")));
        legacy.set_nonblocking(true)?;
        assert!(legacy
            .accept()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock));
        Ok(())
    }

    #[test]
    fn merge_posts_the_granted_head_to_the_reviewed_endpoint() -> Result<()> {
        let (base, served) = one_shot(
            "200 OK",
            r#"{"repo":"demo","number":12,"state":"merged","head_sha":"abcdef0123456789abcdef0123456789abcdef01","head_branch":"drover/issue-1","base_branch":"staging"}"#,
        )?;
        host_at(base).merge_pr(&target(), &reviewed_grant()?)?;
        let (line, body) = served.join().map_err(|_| anyhow!("server thread panicked"))??;
        assert_eq!(line, "POST /api/v1/repos/demo/prs/12/merge-reviewed HTTP/1.1");
        assert_eq!(body, json!({"expected_head": HEAD, "actor": "drover"}));
        Ok(())
    }

    #[test]
    fn a_confirmed_merge_commit_is_reported_only_for_the_exact_merge() -> Result<()> {
        let merge = "b".repeat(40);
        let good = json!({"repo":"demo","number":12,"state":"merged","head_sha":HEAD,"merge_sha":merge,
            "head_branch":"drover/issue-1","base_branch":"staging"});
        for (key, value) in [
            ("title", json!("same merge")),
            ("repo", json!("other")),
            ("number", json!(13)),
            ("state", json!("open")),
            ("head_sha", json!("c".repeat(40))),
            ("head_branch", json!("other")),
            ("base_branch", json!("main")),
            ("merge_sha", Value::Null),
        ] {
            let mut reply = good.clone();
            reply
                .as_object_mut()
                .ok_or_else(|| anyhow!("object"))?
                .insert(key.into(), value);
            let (base, served) = one_shot("200 OK", &reply.to_string())?;
            let found = host_at(base).confirmed_merge_commit(&target())?;
            let (line, _) = served.join().map_err(|_| anyhow!("server thread panicked"))??;
            assert_eq!(line, "GET /api/v1/repos/demo/prs/12 HTTP/1.1");
            assert_eq!(found, (key == "title").then(|| merge.clone()), "{key}");
        }
        Ok(())
    }

    #[test]
    fn merge_cannot_succeed_on_legacy_or_unconfirmed_responses() -> Result<()> {
        for (status, reply) in [
            ("404 Not Found", ""),
            ("405 Method Not Allowed", ""),
            ("409 Conflict", r#"{"error":"head changed"}"#),
            ("400 Bad Request", r#"{"error":"missing checks"}"#),
            ("200 OK", "<html>unknown route</html>"),
            ("204 No Content", ""),
            ("200 OK", "{}"),
            (
                "200 OK",
                r#"{"repo":"demo","number":12,"state":"merged","head_sha":"0000000000000000000000000000000000000000","head_branch":"drover/issue-1","base_branch":"staging"}"#,
            ),
            (
                "200 OK",
                r#"{"repo":"demo","number":12,"state":"open","head_sha":"abcdef0123456789abcdef0123456789abcdef01","head_branch":"drover/issue-1","base_branch":"staging"}"#,
            ),
            (
                "200 OK",
                r#"{"repo":"other","number":12,"state":"merged","head_sha":"abcdef0123456789abcdef0123456789abcdef01","head_branch":"drover/issue-1","base_branch":"staging"}"#,
            ),
            (
                "200 OK",
                r#"{"repo":"demo","number":13,"state":"merged","head_sha":"abcdef0123456789abcdef0123456789abcdef01","head_branch":"drover/issue-1","base_branch":"staging"}"#,
            ),
            (
                "200 OK",
                r#"{"repo":"demo","number":12,"state":"merged","head_sha":"abcdef0123456789abcdef0123456789abcdef01"}"#,
            ),
            (
                "200 OK",
                r#"{"repo":"demo","number":12,"state":"merged","head_sha":"abcdef0123456789abcdef0123456789abcdef01","head_branch":"other","base_branch":"staging"}"#,
            ),
            (
                "200 OK",
                r#"{"repo":"demo","number":12,"state":"merged","head_sha":"abcdef0123456789abcdef0123456789abcdef01","head_branch":"drover/issue-1","base_branch":"main"}"#,
            ),
            (
                "302 Found",
                r#"{"repo":"demo","number":12,"state":"merged","head_sha":"abcdef0123456789abcdef0123456789abcdef01","head_branch":"drover/issue-1","base_branch":"staging"}"#,
            ),
        ] {
            let (base, served) = one_shot(status, reply)?;
            let result = host_at(base).merge_pr(&target(), &reviewed_grant()?);
            let (line, _) = served.join().map_err(|_| anyhow!("server thread panicked"))??;
            let refused = status.starts_with('4');
            assert!(
                result.is_err_and(
                    |err| err.is::<super::MergeRefused>() == refused && err.is::<super::MergeDeferred>() != refused
                ),
                "{status} {reply}"
            );
            assert_eq!(line, "POST /api/v1/repos/demo/prs/12/merge-reviewed HTTP/1.1");
        }
        Ok(())
    }

    #[test]
    fn merge_defers_all_but_explicit_git_conflicts() -> Result<()> {
        let (base, served) = one_shot("409 Conflict", r#"{"code":"merge_conflict","error":"conflict"}"#)?;
        let result = host_at(base).merge_pr(&target(), &reviewed_grant()?);
        served.join().map_err(|_| anyhow!("server thread panicked"))??;
        assert!(result.is_err_and(|err| {
            err.downcast_ref::<super::MergeRefused>().is_some_and(|r| r.refresh)
                && err.to_string().contains("Git merge conflict")
        }));
        Ok(())
    }

    #[test]
    fn bug_314_a_busy_pr_may_still_be_merging_and_a_refusal_keeps_its_reason() {
        let busy = r#"{"error":"PR demo #12 is busy: timed out after 5000ms waiting for PR lock"}"#;
        assert!(super::merge_failure(12, 409, busy).is::<super::MergeDeferred>());
        for (status, reply, refresh, words) in [
            (409, r#"{"error":"head changed"}"#, true, "HTTP 409"),
            (
                400,
                r#"{"error":"no changes\nto squash"}"#,
                false,
                "no changes to squash",
            ),
        ] {
            let err = super::merge_failure(12, status, reply);
            let refused = err.downcast_ref::<super::MergeRefused>();
            assert!(
                refused.is_some_and(|r| r.refresh == refresh && r.reason.contains(words)),
                "{err}"
            );
        }
    }

    #[test]
    fn a_pr_body_edit_patches_the_anvil_pr() -> Result<()> {
        let (base, served) = one_shot("200 OK", "{}")?;
        host_at(base).edit_pr(12, Some("New title"), Some("## For humans\nx"))?;
        let (line, body) = served.join().map_err(|_| anyhow!("server thread panicked"))??;
        assert_eq!(line, "PATCH /api/v1/repos/demo/prs/12 HTTP/1.1");
        assert_eq!(
            body,
            json!({ "body": "## For humans\nx", "title": "New title", "actor": "drover" })
        );
        Ok(())
    }

    #[test]
    fn a_refused_pr_body_edit_is_an_error() -> Result<()> {
        let (base, served) = one_shot("405 Method Not Allowed", "")?;
        let err = host_at(base).edit_pr(3, None, Some("b")).err().map(|e| e.to_string());
        let (_, body) = served.join().map_err(|_| anyhow!("server thread panicked"))??;
        assert_eq!(body, json!({ "body": "b", "actor": "drover" }));
        assert!(err.is_some_and(|e| e.contains("405")), "edit should fail on 405");
        Ok(())
    }

    #[test]
    fn closing_a_pr_is_true_only_when_anvil_says_closed() -> Result<()> {
        for (status, reply, want) in [
            ("400 Bad Request", r#"{"error":"nothing to update"}"#, Some(false)),
            ("200 OK", r#"{"number":12,"state":"open"}"#, Some(false)),
            ("200 OK", r#"{"number":12,"state":"closed"}"#, Some(true)),
            ("500 Internal Server Error", "", None),
        ] {
            let (base, served) = one_shot(status, reply)?;
            assert_eq!(host_at(base).close_pr(12).ok(), want, "{status} {reply}");
            let (line, body) = served.join().map_err(|_| anyhow!("server thread panicked"))??;
            assert_eq!(line, "PATCH /api/v1/repos/demo/prs/12 HTTP/1.1");
            assert_eq!(body, json!({ "state": "closed", "actor": "drover" }));
        }
        Ok(())
    }

    #[test]
    fn anvil_issue_json_keeps_created_at() -> Result<()> {
        let host = host_at("http://anvil.local/api".into());
        let v = json!({
            "repo": "demo", "number": 7, "title": "t", "body": "b", "state": "open", "labels": ["bug"],
            "created_at": 1_797_674_400_i64, "updated_at": 1_797_674_500_i64, "closed_at": null
        });
        let issue = host.parse_issue(&v)?;
        assert_eq!(issue.created_at, 1_797_674_400);
        assert_eq!(issue.labels, vec!["bug".to_string()]);
        Ok(())
    }

    #[test]
    fn anvil_pr_json_reads_draft_author_and_updated_at() -> Result<()> {
        let host = host_at("http://anvil.local/api".into());
        let draft_pr = host.parse_pr(&json!({
            "repo": "demo", "number": 42, "issue": 12, "title": "WIP", "body": "Closes #12",
            "state": "open", "head_branch": "t3/wip-12", "head_sha": "a".repeat(40),
            "base_branch": "staging", "draft": true, "author": "t3-code",
            "updated_at": 1_797_674_900_i64
        }))?;
        assert!(draft_pr.draft);
        assert_eq!(draft_pr.issue, Some(12));
        assert_eq!(draft_pr.author.as_deref(), Some("t3-code"));
        assert_eq!(draft_pr.updated_at, 1_797_674_900);

        let ready_pr = host.parse_pr(&json!({
            "repo": "demo", "number": 43, "title": "Ready", "body": "",
            "state": "open", "head_branch": "drover/issue-13", "head_sha": "b".repeat(40),
            "base_branch": "staging", "actor": "claude", "updated_at": 1_797_675_000_i64
        }))?;
        assert!(!ready_pr.draft);
        assert_eq!(ready_pr.author.as_deref(), Some("claude"));
        assert_eq!(ready_pr.updated_at, 1_797_675_000);
        Ok(())
    }

    #[test]
    fn mark_pr_ready_patches_draft_false_on_anvil() -> Result<()> {
        let (base, served) = one_shot("200 OK", "{}")?;
        host_at(base).mark_pr_ready(19)?;
        let (line, body) = served.join().map_err(|_| anyhow!("server thread panicked"))??;
        assert_eq!(line, "PATCH /api/v1/repos/demo/prs/19 HTTP/1.1");
        assert_eq!(body, json!({ "draft": false, "actor": "drover" }));
        Ok(())
    }

    #[test]
    fn anvil_only_a_strictly_newer_result_for_the_same_check_can_replace_a_failure() {
        use crate::model::CheckState;
        let old = json!({"name": "drover/checks", "state": "fail", "updated_at": 1});
        let pass = json!({"name": "drover/checks", "state": "pass", "updated_at": 2});
        let current = json!({"name": "drover/checks", "state": "failure", "updated_at": 3});
        assert_eq!(super::check_state(&[pass.clone(), old.clone()]), CheckState::Pass);
        assert_eq!(
            super::check_state(&[old.clone(), pass.clone(), current]),
            CheckState::Fail
        );
        for conflict in [
            json!({"name": "drover/checks", "state": "fail", "updated_at": 2}),
            json!({"name": "drover/checks", "state": "fail"}),
            json!({"name": "other", "state": "error", "updated_at": 1}),
            json!({"state": "fail", "updated_at": 1}),
        ] {
            assert_eq!(super::check_state(&[pass.clone(), conflict]), CheckState::Fail);
        }
        for state in ["pending", "running", "unknown"] {
            let pending = json!({"name": "other", "state": state, "updated_at": 1});
            assert_eq!(super::check_state(&[pending, pass.clone()]), CheckState::Pending);
        }
        assert_eq!(super::check_state(&[]), CheckState::None);
        assert_eq!(
            super::check_state(&[json!({"name":"other", "state":"pass"})]),
            CheckState::None
        );
    }
}
