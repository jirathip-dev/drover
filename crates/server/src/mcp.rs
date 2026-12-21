use crate::api::AppState;
use anyhow::Result;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use drover_core::DroverService;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::Arc;

const PROTOCOL_VERSION: &str = "2025-03-26";

#[derive(Debug, Deserialize)]
pub struct RpcRequest {
    #[allow(dead_code, reason = "deserialized JSON-RPC version field")]
    pub jsonrpc: Option<String>,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct RpcResponse {
    pub jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcResponse {
    fn ok(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Option<Value>, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

pub fn router() -> Router<AppState> {
    Router::new().route("/mcp", post(mcp_http))
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?;
    raw.strip_prefix("Bearer ").map(str::trim)
}

async fn mcp_http(State(st): State<AppState>, headers: HeaderMap, Json(req): Json<RpcRequest>) -> Response {
    let Some(token) = extract_bearer(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing Bearer agent key" })),
        )
            .into_response();
    };
    let svc = Arc::clone(&st.service);
    let token = token.to_string();
    let verified = tokio::task::spawn_blocking(move || svc.verify_agent_key(&token))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
    let key_name = match verified {
        Ok(Some(name)) => name,
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid or revoked agent key" })),
            )
                .into_response();
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let svc = Arc::clone(&st.service);
    let actor = format!("mcp:{key_name}");
    let is_mutation = req.method == "tools/call";
    let res = tokio::task::spawn_blocking(move || handle_request(&svc, &actor, &req)).await;
    if is_mutation {
        st.notify();
    }
    match res {
        Ok(Some(resp)) => (StatusCode::OK, Json(resp)).into_response(),
        Ok(None) => StatusCode::ACCEPTED.into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(RpcResponse::err(None, -32603, err.to_string())),
        )
            .into_response(),
    }
}

/// Bound how long `drover mcp` over stdio waits for a queued background ratchet pass on EOF so closing stdin never
/// hangs a lane for hours while another process (e.g. `drover serve`) holds `drover.ratchet.lock`.
const STDIO_RATCHET_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run the MCP server over newline-delimited JSON-RPC on stdin/stdout.
pub fn serve_stdio(svc: &Arc<DroverService>) -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    serve_stdio_io_with_timeout(svc, stdin.lock(), &mut stdout, STDIO_RATCHET_DRAIN_TIMEOUT)
}

/// Run the MCP server over `reader`/`writer`, waiting up to `drain_timeout` for any queued background ratchet pass
/// before returning so short one-shot runs finish cleanly without hanging if another process holds `ratchet.lock`.
fn serve_stdio_io_with_timeout<R: BufRead, W: Write>(
    svc: &Arc<DroverService>,
    reader: R,
    writer: &mut W,
    drain_timeout: std::time::Duration,
) -> Result<()> {
    let mut res = Ok(());
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                res = Err(e.into());
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<RpcRequest>(trimmed) {
            Ok(req) => handle_request(svc, "mcp:stdio", &req),
            Err(e) => Some(RpcResponse::err(None, -32700, format!("parse error: {e}"))),
        };
        if let Some(r) = resp {
            let write_res = (|| -> Result<()> {
                serde_json::to_writer(&mut *writer, &r)?;
                writer.write_all(b"\n")?;
                writer.flush()?;
                Ok(())
            })();
            if let Err(e) = write_res {
                res = Err(e);
                break;
            }
        }
    }
    let _ = svc.wait_for_ratchet_worker(drain_timeout);
    res
}

pub fn handle_request(svc: &Arc<DroverService>, actor: &str, req: &RpcRequest) -> Option<RpcResponse> {
    if req.method.starts_with("notifications/") {
        return None;
    }
    let id = req.id.clone();
    let resp = match req.method.as_str() {
        "initialize" => RpcResponse::ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
                    "name": "drover",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => RpcResponse::ok(id, json!({})),
        "tools/list" => RpcResponse::ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = req.params.get("name").and_then(Value::as_str).unwrap_or_default();
            let args = req.params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match call_tool(svc, actor, name, &args) {
                Ok(val) => {
                    let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
                    RpcResponse::ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }),
                    )
                }
                Err(err) => RpcResponse::ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": format!("error: {err}") }],
                        "isError": true
                    }),
                ),
            }
        }
        other => RpcResponse::err(id, -32601, format!("method not found: {other}")),
    };
    Some(resp)
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing required string parameter `{key}`"))
}

fn req_u64(args: &Value, key: &str) -> Result<u64> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("missing required integer parameter `{key}`"))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn opt_u64_vec(args: &Value, key: &str) -> Vec<u64> {
    args.get(key)
        .and_then(Value::as_array)
        .map_or_default(|arr| arr.iter().filter_map(Value::as_u64).collect())
}

fn opt_str_vec(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map_or_default(|arr| arr.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
}

fn call_tool(svc: &Arc<DroverService>, actor: &str, name: &str, args: &Value) -> Result<Value> {
    match name {
        "drover_status" => Ok(serde_json::to_value(svc.status()?)?),
        "drover_queue_list" => {
            let repo = opt_str(args, "repo");
            let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
            Ok(serde_json::to_value(svc.queue_list(repo, all)?)?)
        }
        "drover_queue_add" => {
            let repo = req_str(args, "repo")?;
            let issue = req_u64(args, "issue")?;
            let spike = args.get("spike").and_then(Value::as_bool).unwrap_or(false);
            let from_pr = args.get("from_pr").and_then(Value::as_u64);
            if spike && from_pr.is_some() {
                anyhow::bail!("`spike` and `from_pr` cannot be combined");
            }
            if spike {
                let timebox = args.get("spike_timebox_secs").and_then(Value::as_u64);
                return Ok(serde_json::to_value(svc.queue_add_spike(repo, issue, timebox, actor)?)?);
            }
            if let Some(pr_number) = from_pr {
                return Ok(serde_json::to_value(
                    svc.queue_add_from_pr(repo, issue, pr_number, actor)?,
                )?);
            }
            Ok(serde_json::to_value(svc.queue_add(repo, issue, actor)?)?)
        }
        "drover_queue_remove" => {
            let repo = req_str(args, "repo")?;
            let issue = req_u64(args, "issue")?;
            Ok(json!({ "removed": svc.queue_remove(repo, issue, actor)? }))
        }
        "drover_queue_reorder" => {
            let repo = req_str(args, "repo")?;
            let order = opt_u64_vec(args, "order");
            svc.queue_reorder(repo, &order, actor)?;
            Ok(json!({ "ok": true }))
        }
        "drover_queue_set_blockers" => {
            let repo = req_str(args, "repo")?;
            let issue = req_u64(args, "issue")?;
            let blockers = opt_u64_vec(args, "blockers");
            svc.queue_set_blockers(repo, issue, &blockers, actor)?;
            Ok(json!({ "ok": true }))
        }
        "drover_lanes_list" => {
            let repo = opt_str(args, "repo");
            Ok(serde_json::to_value(svc.list_lanes(repo)?)?)
        }
        "drover_lane_read" => {
            let lane = req_str(args, "name")?;
            let lines = args
                .get("lines")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(120);
            Ok(json!({ "name": lane, "tail": svc.read_lane_tail(lane, lines)? }))
        }
        "drover_asks_list" => {
            let repo = opt_str(args, "repo");
            let open = args.get("open").and_then(Value::as_bool).unwrap_or(true);
            Ok(serde_json::to_value(svc.list_asks(repo, open)?)?)
        }
        "drover_ask_create" => {
            let repo = req_str(args, "repo")?;
            let issue = args.get("issue").and_then(Value::as_u64);
            let kind = opt_str(args, "kind").unwrap_or("owner");
            let question = req_str(args, "question")?;
            let options = opt_str_vec(args, "options");
            Ok(serde_json::to_value(
                svc.create_ask(repo, issue, kind, question, &options, actor)?,
            )?)
        }
        "drover_ask_answer" => {
            let id = req_str(args, "id")?;
            let choice = req_str(args, "choice")?;
            Ok(serde_json::to_value(svc.answer_ask(id, choice, actor)?)?)
        }
        "drover_events" => {
            let repo = opt_str(args, "repo");
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .map_or(40, |n| n.min(500));
            Ok(serde_json::to_value(svc.recent_events(repo, limit)?)?)
        }
        "drover_issues_list" => {
            let repo = req_str(args, "repo")?;
            let open = args.get("open").and_then(Value::as_bool).unwrap_or(true);
            Ok(serde_json::to_value(svc.list_issues(repo, open)?)?)
        }
        "drover_issue_create" => {
            let repo = req_str(args, "repo")?;
            let title = req_str(args, "title")?;
            let body = opt_str(args, "body").unwrap_or("");
            let labels = opt_str_vec(args, "labels");
            let enqueue = args.get("enqueue").and_then(Value::as_bool).unwrap_or(false);
            Ok(serde_json::to_value(
                svc.create_issue(repo, title, body, &labels, enqueue, actor)?,
            )?)
        }
        "drover_prs_list" => {
            let repo = req_str(args, "repo")?;
            let open = args.get("open").and_then(Value::as_bool).unwrap_or(true);
            Ok(serde_json::to_value(svc.list_prs(repo, open)?)?)
        }
        "drover_pr_diff" => {
            let repo = req_str(args, "repo")?;
            let pr = req_u64(args, "pr")?;
            Ok(json!({ "diff": svc.pr_diff(repo, pr)? }))
        }
        "drover_repo_pause" => {
            let repo = req_str(args, "repo")?;
            let paused = args
                .get("paused")
                .and_then(Value::as_bool)
                .ok_or_else(|| anyhow::anyhow!("missing boolean `paused`"))?;
            Ok(serde_json::to_value(svc.set_repo_paused(repo, paused, actor)?)?)
        }
        "drover_mirror_sync" => {
            let repo = opt_str(args, "repo");
            Ok(serde_json::to_value(svc.sync_mirrors(repo, actor)?)?)
        }
        "drover_mirror_watch" => {
            let repo = opt_str(args, "repo");
            Ok(serde_json::to_value(svc.watch_mirrors(repo, actor)?)?)
        }
        "drover_housekeep" => Ok(serde_json::to_value(svc.housekeep(actor)?)?),
        "drover_jobs_run" => {
            let repo = opt_str(args, "repo");
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            Ok(serde_json::to_value(svc.run_due_jobs_nonblocking(force, repo, actor)?)?)
        }
        "drover_drive" => {
            let repo = opt_str(args, "repo");
            Ok(serde_json::to_value(svc.drive_now(repo, actor)?)?)
        }
        other => anyhow::bail!("unknown tool `{other}`"),
    }
}

fn tool_def(name: &str, description: &str, schema: &Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": schema
    })
}

#[must_use]
pub fn tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "drover_status",
            "Get fleet status across all attached repos: in-flight counts, effective caps, active lanes, open asks (including fleet-wide asks), and recent events.",
            &json!({"type": "object", "properties": {}}),
        ),
        tool_def(
            "drover_queue_list",
            "List queued and in-flight issues across all repos or a specific repo.",
            &json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string"},
                    "all": {"type": "boolean", "description": "Include merged/failed terminal entries"}
                }
            }),
        ),
        tool_def(
            "drover_queue_add",
            "Enqueue an issue from the repo host (Forgejo or GitHub) into Drover. With `from_pr`, adopt an existing open same-repo PR targeting integration. With `spike`, run it as a time-boxed spike: one lane on `wip/spike-<slug>` with no gates, review or PR, ending in a findings note and a promote-or-drop ask.",
            &json!({
                "type": "object",
                "required": ["repo", "issue"],
                "properties": {
                    "repo": {"type": "string"},
                    "issue": {"type": "integer"},
                    "from_pr": {"type": "integer", "description": "Adopt an existing open PR targeting the repo's integration branch"},
                    "spike": {"type": "boolean", "description": "Run the issue as a spike (its body states the question)"},
                    "spike_timebox_secs": {"type": "integer", "description": "Spike time box in seconds (default: the repo's spike_timebox_secs, 2h)"}
                }
            }),
        ),
        tool_def(
            "drover_queue_remove",
            "Remove an issue from the Drover queue.",
            &json!({
                "type": "object",
                "required": ["repo", "issue"],
                "properties": {
                    "repo": {"type": "string"},
                    "issue": {"type": "integer"}
                }
            }),
        ),
        tool_def(
            "drover_queue_reorder",
            "Set queue priority order for a repo.",
            &json!({
                "type": "object",
                "required": ["repo", "order"],
                "properties": {
                    "repo": {"type": "string"},
                    "order": {"type": "array", "items": {"type": "integer"}}
                }
            }),
        ),
        tool_def(
            "drover_queue_set_blockers",
            "Set dependency blocker issue numbers for a queued issue.",
            &json!({
                "type": "object",
                "required": ["repo", "issue", "blockers"],
                "properties": {
                    "repo": {"type": "string"},
                    "issue": {"type": "integer"},
                    "blockers": {"type": "array", "items": {"type": "integer"}}
                }
            }),
        ),
        tool_def(
            "drover_lanes_list",
            "List active shed agent lanes.",
            &json!({
                "type": "object",
                "properties": {"repo": {"type": "string"}}
            }),
        ),
        tool_def(
            "drover_lane_read",
            "Read recent terminal output from an active or exited lane.",
            &json!({
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": {"type": "string"},
                    "lines": {"type": "integer"}
                }
            }),
        ),
        tool_def(
            "drover_asks_list",
            "List open (or all) owner asks across all repos, including repo-level/fleet asks.",
            &json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string"},
                    "open": {"type": "boolean"}
                }
            }),
        ),
        tool_def(
            "drover_ask_create",
            "Create an owner ask (issue-scoped or repo-wide/fleet when issue is omitted).",
            &json!({
                "type": "object",
                "required": ["repo", "question"],
                "properties": {
                    "repo": {"type": "string"},
                    "issue": {"type": "integer"},
                    "kind": {"type": "string"},
                    "question": {"type": "string"},
                    "options": {"type": "array", "items": {"type": "string"}}
                }
            }),
        ),
        tool_def(
            "drover_ask_answer",
            "Answer an open ask by ID.",
            &json!({
                "type": "object",
                "required": ["id", "choice"],
                "properties": {
                    "id": {"type": "string"},
                    "choice": {"type": "string"}
                }
            }),
        ),
        tool_def(
            "drover_events",
            "Read recent workflow events.",
            &json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string"},
                    "limit": {"type": "integer"}
                }
            }),
        ),
        tool_def(
            "drover_issues_list",
            "List issues directly from the attached Forgejo or GitHub host.",
            &json!({
                "type": "object",
                "required": ["repo"],
                "properties": {
                    "repo": {"type": "string"},
                    "open": {"type": "boolean"}
                }
            }),
        ),
        tool_def(
            "drover_issue_create",
            "Create a new issue on the attached Forgejo or GitHub host, optionally enqueueing it.",
            &json!({
                "type": "object",
                "required": ["repo", "title"],
                "properties": {
                    "repo": {"type": "string"},
                    "title": {"type": "string"},
                    "body": {"type": "string"},
                    "labels": {"type": "array", "items": {"type": "string"}},
                    "enqueue": {"type": "boolean"}
                }
            }),
        ),
        tool_def(
            "drover_prs_list",
            "List pull requests from the attached Forgejo or GitHub host.",
            &json!({
                "type": "object",
                "required": ["repo"],
                "properties": {
                    "repo": {"type": "string"},
                    "open": {"type": "boolean"}
                }
            }),
        ),
        tool_def(
            "drover_pr_diff",
            "Fetch unified diff for a pull request from the host.",
            &json!({
                "type": "object",
                "required": ["repo", "pr"],
                "properties": {
                    "repo": {"type": "string"},
                    "pr": {"type": "integer"}
                }
            }),
        ),
        tool_def(
            "drover_repo_pause",
            "Pause or resume autonomous workflow scheduling for an attached repository.",
            &json!({
                "type": "object",
                "required": ["repo", "paused"],
                "properties": {
                    "repo": {"type": "string"},
                    "paused": {"type": "boolean"}
                }
            }),
        ),
        tool_def(
            "drover_mirror_sync",
            "Push configured external git mirrors (GitHub, GitLab, Azure) with leak checking.",
            &json!({
                "type": "object",
                "properties": {"repo": {"type": "string"}}
            }),
        ),
        tool_def(
            "drover_mirror_watch",
            "Read GitHub Actions runs on watched GitHub mirrors, file a `nightly` bug for a red workflow on a mirrored staging/main branch, and publish GitHub Releases where `publish_releases = true`.",
            &json!({
                "type": "object",
                "properties": {"repo": {"type": "string"}}
            }),
        ),
        tool_def(
            "drover_housekeep",
            "Prune completed/idle issue worktrees and enforce worktree_budget_gb.",
            &json!({"type": "object", "properties": {}}),
        ),
        tool_def(
            "drover_jobs_run",
            "Run due scheduled jobs (local_nightly, rethink, hotspots, shrink, triage, deps, advisory, security) across active repos.",
            &json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string"},
                    "force": {"type": "boolean"}
                }
            }),
        ),
        tool_def(
            "drover_drive",
            "Run one immediate workflow drive tick (sync checks, harvest reviews, spawn lanes, merge verified PRs).",
            &json!({
                "type": "object",
                "properties": {"repo": {"type": "string"}}
            }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::{serve_stdio_io_with_timeout, tool_definitions, STDIO_RATCHET_DRAIN_TIMEOUT};
    use anyhow::Result;
    use drover_core::config::{Config, ProviderKind, RepoConfig, ScheduledJobConfig};
    use drover_core::db::Store;
    use drover_core::drive::WorktreeManager;
    use drover_core::host::fake::FakeHost;
    use drover_core::host::RepoHost;
    use drover_core::shed::FakeLaneRunner;
    use drover_core::DroverService;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::io::{self, Cursor, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::time::Duration;

    const MCP_DOC: &str = include_str!("../../../docs/mcp.md");

    #[test]
    fn docs_name_the_tool_count() {
        let heading = format!("## The {} tools", tool_definitions().len());
        assert!(MCP_DOC.contains(&heading), "docs/mcp.md lacks `{heading}`");
    }

    #[test]
    fn docs_list_every_tool() {
        for tool in tool_definitions() {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
            let row = format!("| `{name}` |");
            assert!(MCP_DOC.contains(&row), "docs/mcp.md has no row for `{name}`");
        }
    }

    struct GatedStdioWorktree {
        root: PathBuf,
        gated: bool,
        entered: (Mutex<bool>, Condvar),
        release: (Mutex<bool>, Condvar),
    }

    impl GatedStdioWorktree {
        fn new(root: PathBuf, gated: bool) -> Self {
            Self {
                root,
                gated,
                entered: (Mutex::new(false), Condvar::new()),
                release: (Mutex::new(false), Condvar::new()),
            }
        }

        fn signal(pair: &(Mutex<bool>, Condvar)) {
            let mut g = pair.0.lock().unwrap_or_else(PoisonError::into_inner);
            *g = true;
            pair.1.notify_all();
        }

        fn wait(pair: &(Mutex<bool>, Condvar)) {
            let mut g = pair.0.lock().unwrap_or_else(PoisonError::into_inner);
            while !*g {
                g = pair.1.wait(g).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    impl WorktreeManager for GatedStdioWorktree {
        fn prepare(&self, _: &str, _: &RepoConfig, issue: u64, _: &str) -> Result<PathBuf> {
            Ok(self.root.join(format!("issue-{issue}")))
        }
        fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
            Ok((true, "ok".into()))
        }
        fn prepare_job(&self, _: &str, _: &RepoConfig, job: &str) -> Result<PathBuf> {
            let dir = self.root.join(format!("job-{job}"));
            std::fs::create_dir_all(&dir)?;
            if self.gated && job == "speed-app" {
                Self::signal(&self.entered);
                Self::wait(&self.release);
            }
            Ok(dir)
        }
    }

    #[derive(Clone)]
    struct SharedBuf {
        buf: Arc<Mutex<Vec<u8>>>,
        flushed: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Write for SharedBuf {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            GatedStdioWorktree::signal(&self.flushed);
            Ok(())
        }
    }

    fn speed_app_only_config() -> Config {
        let mut rcfg = RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            ..RepoConfig::default()
        };
        for disabled in [
            "speed-build",
            "shrink",
            "bug-tests",
            "invariants",
            "rethink",
            "hotspots",
            "setup",
        ] {
            rcfg.job.insert(
                disabled.into(),
                ScheduledJobConfig {
                    enabled: false,
                    ..ScheduledJobConfig::default()
                },
            );
        }
        Config {
            repo: [("demo".to_string(), rcfg)].into_iter().collect(),
            ..Config::default()
        }
    }

    fn write_stdio_speed_app_recipe(root: &Path) -> Result<()> {
        let app_dir = root.join("job-speed-app/.drover/ratchet");
        std::fs::create_dir_all(&app_dir)?;
        std::fs::write(
            app_dir.join("speed-app.toml"),
            "[[metric]]\nname = \"status-ms\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"echo 42\"\n",
        )?;
        Ok(())
    }

    fn stdio_ratchet_service() -> Result<(PathBuf, Arc<GatedStdioWorktree>, Arc<DroverService>)> {
        let root = std::env::temp_dir().join(format!("drv-mcp-stdio-ratchet-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        write_stdio_speed_app_recipe(&root)?;
        let wt = Arc::new(GatedStdioWorktree::new(root.clone(), true));
        let host = FakeHost::new();
        let svc = Arc::new(DroverService::with_components(
            speed_app_only_config(),
            Store::open_memory()?,
            Arc::new(FakeLaneRunner::new()),
            wt.clone(),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        ));
        Ok((root, wt, svc))
    }

    #[test]
    fn serve_stdio_waits_for_background_ratchet_worker_before_exit() -> Result<()> {
        let (root, wt, svc) = stdio_ratchet_service()?;
        let req_line = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"drover_jobs_run","arguments":{"repo":"demo","force":true}}}"#;
        let out = SharedBuf {
            buf: Arc::new(Mutex::new(Vec::new())),
            flushed: Arc::new((Mutex::new(false), Condvar::new())),
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let svc_t = Arc::clone(&svc);
        let mut out_t = out.clone();
        let handle = std::thread::spawn(move || {
            let res = serve_stdio_io_with_timeout(
                &svc_t,
                Cursor::new(format!("{req_line}\n")),
                &mut out_t,
                STDIO_RATCHET_DRAIN_TIMEOUT,
            );
            done_tx.send(()).ok();
            res
        });

        // Response is flushed while the background ratchet worker is still gated, and stdio has not exited yet.
        GatedStdioWorktree::wait(&out.flushed);
        GatedStdioWorktree::wait(&wt.entered);
        let written = String::from_utf8(out.buf.lock().unwrap_or_else(PoisonError::into_inner).clone())?;
        assert!(written.contains("queued"), "expected immediate queued reply: {written}");
        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "serve_stdio_io must not exit before background ratchet worker finishes"
        );

        GatedStdioWorktree::signal(&wt.release);
        done_rx.recv_timeout(Duration::from_secs(10))?;
        handle.join().map_err(|_| anyhow::anyhow!("stdio thread panicked"))??;

        let evs = svc.recent_events(Some("demo"), 20)?;
        assert!(
            evs.iter().any(|e| e.kind == "job-speed-app"),
            "background ratchet job must finish before stdio exit: {evs:?}"
        );
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn serve_stdio_drain_times_out_when_another_process_holds_ratchet_lock() -> Result<()> {
        let root = std::env::temp_dir().join(format!("drv-mcp-stdio-lock-timeout-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root)?;
        let db_path = root.join("drover.db");
        let daemon_root = root.join("daemon-wt");
        let stdio_root = root.join("stdio-wt");
        write_stdio_speed_app_recipe(&daemon_root)?;
        write_stdio_speed_app_recipe(&stdio_root)?;

        let daemon_wt = Arc::new(GatedStdioWorktree::new(daemon_root, true));
        let host = FakeHost::new();
        let host_daemon = host.clone();
        let svc_daemon = Arc::new(DroverService::with_components(
            speed_app_only_config(),
            Store::open(&db_path)?,
            Arc::new(FakeLaneRunner::new()),
            daemon_wt.clone(),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host_daemon.clone())) }),
        ));
        let svc_stdio = Arc::new(DroverService::with_components(
            speed_app_only_config(),
            Store::open(&db_path)?,
            Arc::new(FakeLaneRunner::new()),
            Arc::new(GatedStdioWorktree::new(stdio_root, false)),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        ));

        // Hold the shared `drover.ratchet.lock` in a simulated daemon thread.
        let daemon_handle = {
            let s = Arc::clone(&svc_daemon);
            std::thread::spawn(move || s.run_due_ratchet_jobs_if_idle(true, Some("demo"), "daemon"))
        };
        GatedStdioWorktree::wait(&daemon_wt.entered);

        // Stdio session queues a ratchet pass and immediately hits EOF; drain must time out promptly instead of
        // hanging until the daemon's long benchmark releases `drover.ratchet.lock`.
        let req_line = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"drover_jobs_run","arguments":{"repo":"demo","force":true}}}"#;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let svc_t = Arc::clone(&svc_stdio);
        let stdio_handle = std::thread::spawn(move || -> Result<Vec<u8>> {
            let mut out = Vec::new();
            serve_stdio_io_with_timeout(
                &svc_t,
                Cursor::new(format!("{req_line}\n")),
                &mut out,
                Duration::from_millis(150),
            )?;
            done_tx.send(()).ok();
            Ok(out)
        });
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| anyhow::anyhow!("stdio drain hung while another process held ratchet.lock"))?;
        let written = String::from_utf8(
            stdio_handle
                .join()
                .map_err(|_| anyhow::anyhow!("stdio thread panicked"))??,
        )?;
        assert!(written.contains("queued"), "expected queued reply: {written}");

        // Release the daemon lock and wait for background cleanup before removing the temp directory.
        GatedStdioWorktree::signal(&daemon_wt.release);
        daemon_handle
            .join()
            .map_err(|_| anyhow::anyhow!("daemon thread panicked"))??;
        assert!(svc_stdio.wait_for_ratchet_worker(Duration::from_secs(10)));
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
