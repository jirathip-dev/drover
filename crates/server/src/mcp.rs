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

/// Run the MCP server over newline-delimited JSON-RPC on stdin/stdout.
pub fn serve_stdio(svc: &DroverService) -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<RpcRequest>(trimmed) {
            Ok(req) => handle_request(svc, "mcp:stdio", &req),
            Err(e) => Some(RpcResponse::err(None, -32700, format!("parse error: {e}"))),
        };
        if let Some(r) = resp {
            serde_json::to_writer(&mut stdout, &r)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

pub fn handle_request(svc: &DroverService, actor: &str, req: &RpcRequest) -> Option<RpcResponse> {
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

fn call_tool(svc: &DroverService, actor: &str, name: &str, args: &Value) -> Result<Value> {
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
            if args.get("spike").and_then(Value::as_bool).unwrap_or(false) {
                let timebox = args.get("spike_timebox_secs").and_then(Value::as_u64);
                return Ok(serde_json::to_value(svc.queue_add_spike(repo, issue, timebox, actor)?)?);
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
            Ok(serde_json::to_value(svc.run_due_jobs(force, repo, actor)?)?)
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
            "Enqueue an issue from the repo host (Forgejo or GitHub) into Drover. With `spike`, run it as a time-boxed spike: one lane on `wip/spike-<slug>` with no gates, review or PR, ending in a findings note and a promote-or-drop ask.",
            &json!({
                "type": "object",
                "required": ["repo", "issue"],
                "properties": {
                    "repo": {"type": "string"},
                    "issue": {"type": "integer"},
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
            "Run due scheduled jobs (local_nightly, triage, deps, advisory, prune, security) across active repos.",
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
    use super::tool_definitions;
    use serde_json::Value;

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
}
