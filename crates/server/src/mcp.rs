mod caller;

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

pub use caller::Caller;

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

fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

async fn mcp_http(State(st): State<AppState>, headers: HeaderMap, Json(req): Json<RpcRequest>) -> Response {
    let Some(token) = extract_bearer(&headers) else {
        return json_err(StatusCode::UNAUTHORIZED, "missing Bearer agent key");
    };
    let svc = Arc::clone(&st.service);
    let token = token.to_string();
    let verified = tokio::task::spawn_blocking(move || svc.verify_agent_key(&token))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
    let key = match verified {
        Ok(Some(key)) => key,
        Ok(None) => return json_err(StatusCode::UNAUTHORIZED, "invalid or revoked agent key"),
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let svc = Arc::clone(&st.service);
    let is_mutation = req.method == "tools/call" && !(key.read_only && key.answers.is_empty());
    let caller = Caller {
        actor: format!("mcp:{}", key.name),
        read_only: key.read_only,
        answers: key.answers,
        follows_file: false,
    };
    let res = tokio::task::spawn_blocking(move || handle_request(&svc, &caller, &req)).await;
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

const STDIO_RATCHET_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run the MCP server over newline-delimited JSON-RPC on stdin/stdout.
pub fn serve_stdio(svc: &Arc<DroverService>) -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    serve_stdio_io_with_timeout(svc, stdin.lock(), &mut stdout, STDIO_RATCHET_DRAIN_TIMEOUT)
}

fn serve_stdio_io_with_timeout<R: BufRead, W: Write>(
    svc: &Arc<DroverService>,
    reader: R,
    writer: &mut W,
    drain_timeout: std::time::Duration,
) -> Result<()> {
    let caller = Caller {
        follows_file: true,
        ..Caller::full("mcp:stdio")
    };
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
            Ok(req) => handle_request(svc, &caller, &req),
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

pub fn handle_request(svc: &Arc<DroverService>, caller: &Caller, req: &RpcRequest) -> Option<RpcResponse> {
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
                "serverInfo": { "name": "drover", "version": env!("CARGO_PKG_VERSION") }
            }),
        ),
        "ping" => RpcResponse::ok(id, json!({})),
        "tools/list" => RpcResponse::ok(id, json!({ "tools": tool_definitions(caller) })),
        "tools/call" => {
            let name = req.params.get("name").and_then(Value::as_str).unwrap_or_default();
            let args = req.params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let (text, is_error) = match call_tool(svc, caller, name, &args) {
                Ok(mut val) => {
                    drover_core::mirror_watch::intake::withhold(&mut val);
                    (
                        serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string()),
                        false,
                    )
                }
                Err(err) => (format!("error: {err}"), true),
            };
            RpcResponse::ok(
                id,
                json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }),
            )
        }
        other => RpcResponse::err(id, -32601, format!("method not found: {other}")),
    };
    Some(resp)
}

struct Args<'a>(&'a Value);

impl<'a> Args<'a> {
    fn req_str(&self, key: &str) -> Result<&'a str> {
        self.opt_str(key)
            .ok_or_else(|| anyhow::anyhow!("missing required string parameter `{key}`"))
    }
    fn req_u64(&self, key: &str) -> Result<u64> {
        self.opt_u64(key)
            .ok_or_else(|| anyhow::anyhow!("missing required integer parameter `{key}`"))
    }
    fn req_bool(&self, key: &str) -> Result<bool> {
        self.0
            .get(key)
            .and_then(Value::as_bool)
            .ok_or_else(|| anyhow::anyhow!("missing boolean `{key}`"))
    }
    fn opt_str(&self, key: &str) -> Option<&'a str> {
        self.0.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
    }
    fn opt_u64(&self, key: &str) -> Option<u64> {
        self.0.get(key).and_then(Value::as_u64)
    }
    fn opt_bool(&self, key: &str, default: bool) -> bool {
        self.0.get(key).and_then(Value::as_bool).unwrap_or(default)
    }
    fn opt_usize(&self, key: &str, default: usize) -> usize {
        self.opt_u64(key)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(default)
    }
    fn opt_u64s(&self, key: &str) -> Vec<u64> {
        self.0
            .get(key)
            .and_then(Value::as_array)
            .map_or_default(|arr| arr.iter().filter_map(Value::as_u64).collect())
    }
    fn opt_strs(&self, key: &str) -> Vec<String> {
        self.0
            .get(key)
            .and_then(Value::as_array)
            .map_or_default(|arr| arr.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
    }
}

fn to_val<T: Serialize>(v: T) -> Result<Value> {
    Ok(serde_json::to_value(v)?)
}

fn call_tool(svc: &Arc<DroverService>, caller: &Caller, name: &str, raw: &Value) -> Result<Value> {
    caller.check(name)?;
    caller.catch_up(svc, name)?;
    let actor = caller.actor.as_str();
    let a = Args(raw);
    match name {
        "drover_status" => to_val(svc.status()?),
        "drover_queue_list" => to_val(svc.queue_list(a.opt_str("repo"), a.opt_bool("all", false))?),
        "drover_queue_add" => {
            let (repo, issue) = (a.req_str("repo")?, a.req_u64("issue")?);
            let (spike, from_pr) = (a.opt_bool("spike", false), a.opt_u64("from_pr"));
            if spike && from_pr.is_some() {
                anyhow::bail!("`spike` and `from_pr` cannot be combined");
            }
            let item = if spike {
                svc.queue_add_spike(repo, issue, a.opt_u64("spike_timebox_secs"), actor)?
            } else if let Some(pr) = from_pr {
                svc.queue_add_from_pr(repo, issue, pr, actor)?
            } else {
                svc.queue_add(repo, issue, actor)?
            };
            to_val(item)
        }
        "drover_queue_remove" => {
            Ok(json!({ "removed": svc.queue_remove(a.req_str("repo")?, a.req_u64("issue")?, actor)? }))
        }
        "drover_queue_reorder" => {
            svc.queue_reorder(a.req_str("repo")?, &a.opt_u64s("order"), actor)?;
            Ok(json!({ "ok": true }))
        }
        "drover_queue_set_blockers" => {
            svc.queue_set_blockers(a.req_str("repo")?, a.req_u64("issue")?, &a.opt_u64s("blockers"), actor)?;
            Ok(json!({ "ok": true }))
        }
        "drover_queue_claim" => to_val(svc.queue_claim(
            a.req_str("repo")?,
            a.req_u64("issue")?,
            a.req_str("by")?,
            a.opt_u64("ttl_secs"),
            a.opt_bool("force", false),
            actor,
        )?),
        "drover_queue_unclaim" => to_val(svc.queue_unclaim(
            a.req_str("repo")?,
            a.req_u64("issue")?,
            a.opt_str("by"),
            a.opt_bool("force", false),
            actor,
        )?),
        "drover_lanes_list" => to_val(svc.list_lanes(a.opt_str("repo"))?),
        "drover_lane_read" => {
            let (lane, lines) = (a.req_str("name")?, a.opt_usize("lines", 120));
            let tail = svc.read_lane_tail(lane, lines)?;
            Ok(json!({ "name": lane, "tail": tail }))
        }
        "drover_needs_you" => to_val(svc.needs_you()?),
        "drover_asks_list" => to_val(svc.list_asks(a.opt_str("repo"), a.opt_bool("open", true))?),
        "drover_ask_create" => to_val(svc.create_ask(
            a.req_str("repo")?,
            a.opt_u64("issue"),
            a.opt_str("kind").unwrap_or("owner"),
            a.req_str("question")?,
            &a.opt_strs("options"),
            actor,
        )?),
        "drover_ask_answer" => {
            let id = a.req_str("id")?;
            svc.check_agent_may_answer(id)?;
            caller.check_answer(svc, id)?;
            to_val(svc.answer_ask(id, a.req_str("choice")?, actor)?)
        }
        "drover_events" => to_val(svc.recent_events(a.opt_str("repo"), a.opt_usize("limit", 40).min(500))?),
        "drover_issues_list" => to_val(svc.list_issues(a.req_str("repo")?, a.opt_bool("open", true))?),
        "drover_issue_create" => to_val(svc.create_issue(
            a.req_str("repo")?,
            a.req_str("title")?,
            a.opt_str("body").unwrap_or(""),
            &a.opt_strs("labels"),
            a.opt_bool("enqueue", false),
            actor,
        )?),
        "drover_prs_list" => to_val(svc.list_prs(a.req_str("repo")?, a.opt_bool("open", true))?),
        "drover_pr_diff" => Ok(json!({ "diff": svc.pr_diff(a.req_str("repo")?, a.req_u64("pr")?)? })),
        "drover_repo_pause" => to_val(svc.set_repo_paused(a.req_str("repo")?, a.req_bool("paused")?, actor)?),
        "drover_mirror_sync" => to_val(svc.sync_mirrors(a.opt_str("repo"), actor)?),
        "drover_mirror_watch" => to_val(svc.watch_mirrors(a.opt_str("repo"), actor)?),
        "drover_housekeep" => to_val(svc.housekeep(actor)?),
        "drover_jobs_run" => {
            to_val(svc.run_due_jobs_nonblocking(a.opt_bool("force", false), a.opt_str("repo"), actor)?)
        }
        "drover_drive" => to_val(svc.drive_now(a.opt_str("repo"), actor)?),
        other => anyhow::bail!("unknown tool `{other}`"),
    }
}

#[derive(Clone, Copy)]
enum ParamTy {
    Str,
    Int,
    Bool,
    IntArr,
    StrArr,
}

impl ParamTy {
    fn schema(self, desc: &str) -> Value {
        let mut obj = match self {
            Self::Str => json!({"type": "string"}),
            Self::Int => json!({"type": "integer"}),
            Self::Bool => json!({"type": "boolean"}),
            Self::IntArr => json!({"type": "array", "items": {"type": "integer"}}),
            Self::StrArr => json!({"type": "array", "items": {"type": "string"}}),
        };
        if !desc.is_empty() {
            if let Some(map) = obj.as_object_mut() {
                map.insert("description".into(), Value::String(desc.into()));
            }
        }
        obj
    }
}

struct Param(&'static str, ParamTy, bool, &'static str);

const fn req(name: &'static str, ty: ParamTy) -> Param {
    Param(name, ty, true, "")
}
const fn req_d(name: &'static str, ty: ParamTy, desc: &'static str) -> Param {
    Param(name, ty, true, desc)
}
const fn opt(name: &'static str, ty: ParamTy) -> Param {
    Param(name, ty, false, "")
}
const fn opt_d(name: &'static str, ty: ParamTy, desc: &'static str) -> Param {
    Param(name, ty, false, desc)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
    Reads,
    Changes,
}

struct ToolSpec(&'static str, Effect, &'static str, &'static [Param]);

impl ToolSpec {
    fn to_json(&self) -> Value {
        let mut props = serde_json::Map::new();
        let mut required = Vec::new();
        for p in self.3 {
            props.insert(p.0.into(), p.1.schema(p.3));
            if p.2 {
                required.push(Value::String(p.0.into()));
            }
        }
        let mut schema = serde_json::Map::new();
        schema.insert("type".into(), Value::String("object".into()));
        if !required.is_empty() {
            schema.insert("required".into(), Value::Array(required));
        }
        schema.insert("properties".into(), Value::Object(props));
        json!({ "name": self.0, "description": self.2, "inputSchema": Value::Object(schema) })
    }
}

const TOOL_SPECS: &[ToolSpec] = {
    use Effect::{Changes, Reads};
    use ParamTy::{Bool, Int, IntArr, Str, StrArr};
    &[
        ToolSpec(
            "drover_status",
            Reads,
            "Get fleet status across all attached repos: in-flight counts, effective caps, active lanes, open asks (including fleet-wide asks), and recent events.",
            &[],
        ),
        ToolSpec(
            "drover_queue_list",
            Reads,
            "List queued and in-flight issues across all repos or a specific repo.",
            &[opt("repo", Str), opt_d("all", Bool, "Include merged/failed terminal entries")],
        ),
        ToolSpec(
            "drover_queue_add",
            Changes,
            "Enqueue an issue from the repo host (Forgejo or GitHub) into Drover. With `from_pr`, adopt an existing open same-repo PR targeting integration. With `spike`, run it as a time-boxed spike: one lane on `wip/spike-<slug>` with no gates, review or PR, ending in a findings note and a promote-or-drop ask.",
            &[
                req("repo", Str),
                req("issue", Int),
                opt_d("from_pr", Int, "Adopt an existing open PR targeting the repo's integration branch"),
                opt_d("spike", Bool, "Run the issue as a spike (its body states the question)"),
                opt_d("spike_timebox_secs", Int, "Spike time box in seconds (default: the repo's spike_timebox_secs, 2h)"),
            ],
        ),
        ToolSpec("drover_queue_remove", Changes, "Remove an issue from the Drover queue.", &[req("repo", Str), req("issue", Int)]),
        ToolSpec("drover_queue_reorder", Changes, "Set queue priority order for a repo.", &[req("repo", Str), req("order", IntArr)]),
        ToolSpec(
            "drover_queue_set_blockers",
            Changes,
            "Set dependency blocker issue numbers for a queued issue.",
            &[req("repo", Str), req("issue", Int), req("blockers", IntArr)],
        ),
        ToolSpec(
            "drover_queue_claim",
            Changes,
            "Claim an issue with a lease TTL so Drover does not spawn an autonomous impl lane while an outside agent works on it.",
            &[
                req("repo", Str),
                req("issue", Int),
                req_d("by", Str, "Actor name holding the claim (e.g. t3-code, claude, owner)"),
                opt_d("ttl_secs", Int, "Lease duration in seconds (default: 14400 / 4h)"),
                opt_d("force", Bool, "Override an existing claim, active Drover stage or open PR; does not stop a running lane"),
            ],
        ),
        ToolSpec(
            "drover_queue_unclaim",
            Changes,
            "Release a claimed issue back to queued so Drover can schedule it, or settle it as closed if the host issue is closed.",
            &[
                req("repo", Str),
                req("issue", Int),
                opt_d("by", Str, "Actor releasing the claim (refused if held by another actor unless force is true)"),
                opt_d("force", Bool, "Release even if claimed by another actor, or if a merged PR (or an open one Drover won't adopt) exists for it"),
            ],
        ),
        ToolSpec("drover_lanes_list", Reads, "List active shed agent lanes.", &[opt("repo", Str)]),
        ToolSpec(
            "drover_lane_read",
            Reads,
            "Read recent terminal output from an active or exited lane.",
            &[req("name", Str), opt("lines", Int)],
        ),
        ToolSpec(
            "drover_needs_you",
            Reads,
            "Everything that needs the owner: open asks, stuck lanes and failing mirrors. `ok` is false when there is any, or when a source could not be read.",
            &[],
        ),
        ToolSpec(
            "drover_asks_list",
            Reads,
            "List open (or all) owner asks across all repos, including repo-level/fleet asks.",
            &[opt("repo", Str), opt("open", Bool)],
        ),
        ToolSpec(
            "drover_ask_create",
            Changes,
            "Create an owner ask (issue-scoped or repo-wide/fleet when issue is omitted).",
            &[req("repo", Str), opt("issue", Int), opt("kind", Str), req("question", Str), opt("options", StrArr)],
        ),
        ToolSpec("drover_ask_answer", Changes, "Answer an open ask by ID. Asks about issues from a GitHub mirror are left to the owner.", &[req("id", Str), req("choice", Str)]),
        ToolSpec("drover_events", Reads, "Read recent workflow events.", &[opt("repo", Str), opt("limit", Int)]),
        ToolSpec(
            "drover_issues_list",
            Reads,
            "List issues directly from the attached Forgejo or GitHub host.",
            &[req("repo", Str), opt("open", Bool)],
        ),
        ToolSpec(
            "drover_issue_create",
            Changes,
            "Create a new issue on the attached Forgejo or GitHub host, optionally enqueueing it.",
            &[req("repo", Str), req("title", Str), opt("body", Str), opt("labels", StrArr), opt("enqueue", Bool)],
        ),
        ToolSpec(
            "drover_prs_list",
            Reads,
            "List pull requests from the attached Forgejo or GitHub host.",
            &[req("repo", Str), opt("open", Bool)],
        ),
        ToolSpec(
            "drover_pr_diff",
            Reads,
            "Fetch unified diff for a pull request from the host.",
            &[req("repo", Str), req("pr", Int)],
        ),
        ToolSpec(
            "drover_repo_pause",
            Changes,
            "Pause or resume autonomous workflow scheduling for an attached repository. Fails if a running server does not confirm the change.",
            &[req("repo", Str), req("paused", Bool)],
        ),
        ToolSpec(
            "drover_mirror_sync",
            Changes,
            "Push configured external git mirrors (GitHub, GitLab, Azure) with leak checking.",
            &[opt("repo", Str)],
        ),
        ToolSpec(
            "drover_mirror_watch",
            Changes,
            "Read GitHub Actions runs on watched GitHub mirrors, file a `nightly` bug for a red workflow on a mirrored staging/main branch, publish GitHub Releases where `publish_releases = true`, and raise owner asks for new GitHub issues where `issue_intake = true`.",
            &[opt("repo", Str)],
        ),
        ToolSpec(
            "drover_housekeep",
            Changes,
            "Prune completed/idle issue worktrees and enforce worktree_budget_gb.",
            &[],
        ),
        ToolSpec(
            "drover_jobs_run",
            Changes,
            "Run due scheduled jobs (local_nightly, rethink, hotspots, shrink, triage, deps, advisory, security) across active repos.",
            &[opt("repo", Str), opt("force", Bool)],
        ),
        ToolSpec(
            "drover_drive",
            Changes,
            "Run one immediate workflow drive tick (sync checks, harvest reviews, spawn lanes, merge verified PRs).",
            &[opt("repo", Str)],
        ),
    ]
};

#[must_use]
pub fn tool_definitions(caller: &Caller) -> Vec<Value> {
    TOOL_SPECS
        .iter()
        .filter(|t| caller.can_use(t))
        .map(ToolSpec::to_json)
        .collect()
}

#[cfg(test)]
mod pause_tests;

#[cfg(test)]
mod tests {
    use super::{
        handle_request, serve_stdio_io_with_timeout, tool_definitions, Caller, Effect, RpcRequest,
        STDIO_RATCHET_DRAIN_TIMEOUT, TOOL_SPECS,
    };
    use anyhow::Result;
    use drover_core::config::{Config, ProviderKind, RepoConfig, ScheduledJobConfig};
    use drover_core::db::Store;
    use drover_core::drive::WorktreeManager;
    use drover_core::host::fake::FakeHost;
    use drover_core::host::RepoHost;
    use drover_core::shed::FakeLaneRunner;
    use drover_core::DroverService;
    use serde_json::{json, Value};
    use std::io::{self, Cursor, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::time::Duration;

    const MCP_DOC: &str = include_str!("../../../docs/mcp.md");

    #[test]
    fn docs_name_the_tool_count() {
        let heading = format!("## The {} tools", TOOL_SPECS.len());
        assert!(MCP_DOC.contains(&heading), "docs/mcp.md lacks `{heading}`");
    }

    #[test]
    fn docs_list_every_tool_and_whether_it_only_reads() {
        for tool in TOOL_SPECS {
            let (name, allowed) = (tool.0, if tool.1 == Effect::Reads { "yes" } else { "no" });
            let row = format!("| `{name}` | {allowed} |");
            assert!(MCP_DOC.contains(&row), "docs/mcp.md lacks `{row}`");
        }
    }

    fn watcher() -> Caller {
        Caller {
            actor: "mcp:watcher".into(),
            read_only: true,
            ..Caller::full("")
        }
    }

    fn quiet_service(cfg: Config, lanes: FakeLaneRunner) -> Result<Arc<DroverService>> {
        Ok(Arc::new(DroverService::with_components(
            cfg,
            Store::open_memory()?,
            Arc::new(lanes),
            Arc::new(GatedStdioWorktree::new(PathBuf::new(), false)),
            Arc::new(|_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(FakeHost::new())) }),
        )))
    }

    fn call(svc: &Arc<DroverService>, caller: &Caller, name: &str, args: &Value) -> String {
        let req = RpcRequest {
            jsonrpc: Some("2.0".into()),
            id: Some(1.into()),
            method: "tools/call".into(),
            params: json!({ "name": name, "arguments": args }),
        };
        handle_request(svc, caller, &req).map_or_default(|r| json!(r).to_string())
    }

    #[test]
    fn a_read_only_key_gets_only_the_tools_that_change_nothing() -> Result<()> {
        let svc = quiet_service(speed_app_only_config(), FakeLaneRunner::new())?;
        let ask = svc.create_ask("demo", None, "owner", "Go?", &["Yes".into()], "test")?;
        let state = || -> Result<Value> {
            Ok(json!([
                svc.recent_events(None, 500)?,
                svc.list_asks(None, false)?,
                svc.queue_list(None, true)?,
                svc.config_snapshot()?
            ]))
        };
        let before = state()?;
        let args = json!({
            "repo": "demo", "issue": 1, "pr": 1, "id": ask.id, "choice": "Yes", "question": "?", "title": "t", "by": "w",
            "paused": true, "order": [1], "blockers": [2], "name": "drv-demo-1-impl", "force": true,
        });
        let listed: Vec<Value> = tool_definitions(&watcher())
            .iter()
            .filter_map(|t| t.get("name").cloned())
            .collect();
        for tool in TOOL_SPECS {
            let reads = tool.1 == Effect::Reads;
            assert_eq!(listed.contains(&json!(tool.0)), reads, "{}", tool.0);
            let said = call(&svc, &watcher(), tool.0, &args);
            assert_eq!(said.contains("this agent key can only read"), !reads, "{said}");
            assert_eq!(state()?, before, "{} changed something", tool.0);
        }
        assert!(call(&svc, &watcher(), "drover_unlisted", &args).contains("can only read"));
        assert_eq!(tool_definitions(&Caller::full("mcp:agent")).len(), TOOL_SPECS.len());
        assert!(call(&svc, &Caller::full("mcp:agent"), "drover_ask_answer", &args).contains("answered"));
        Ok(())
    }

    #[test]
    fn a_key_for_some_ask_kinds_reads_and_answers_only_those() -> Result<()> {
        let svc = quiet_service(speed_app_only_config(), FakeLaneRunner::new())?;
        let key = svc.verify_agent_key(&svc.create_answer_key("woken", &["merge-stuck".into()])?)?;
        let key = key.ok_or_else(|| anyhow::anyhow!("no key"))?;
        assert!(key.read_only, "an older Drover must not take it for a full key");
        let woken = Caller {
            read_only: key.read_only,
            answers: key.answers,
            ..Caller::full("mcp:woken")
        };
        let answer = |kind: &str| -> Result<String> {
            let ask = svc.create_ask("demo", None, kind, "Go?", &["Yes".into()], "test")?;
            Ok(call(
                &svc,
                &woken,
                "drover_ask_answer",
                &json!({ "id": ask.id, "choice": "Yes" }),
            ))
        };
        assert!(answer("merge-stuck")?.contains("answered"));
        for kind in ["law", "owner", "escalate"] {
            assert!(answer(kind)?.contains("may answer only merge-stuck"), "{kind}");
        }
        assert_eq!(svc.list_asks(None, true)?.len(), 3);
        let args = json!({ "repo": "demo", "issue": 1, "question": "?", "kind": "merge-stuck", "paused": true });
        for tool in ["drover_ask_create", "drover_queue_remove", "drover_repo_pause"] {
            assert!(call(&svc, &woken, tool, &args).contains("is refused"), "{tool}");
        }
        assert!(svc.create_answer_key("woken", &[" ".into()]).is_err());
        Ok(())
    }

    #[test]
    fn bug_139_lane_text_hides_private_names_and_other_sessions_from_every_key() -> Result<()> {
        let mut cfg = speed_app_only_config();
        for (repo, name) in [("demo", "Globex"), ("other", "Globex Corp")] {
            cfg.repo.entry(repo.into()).or_default().private_names = vec![name.into()];
        }
        let lanes = FakeLaneRunner::new();
        lanes.with_state(|s| {
            s.tails
                .insert("drv-demo-1-impl".into(), "for GLOBEX corp and globex".into());
            s.tails.insert("user-shell".into(), "typed by the owner".into())
        })?;
        let svc = quiet_service(cfg, lanes)?;
        let args = json!({ "name": "drv-demo-1-impl" });
        for caller in [watcher(), Caller::full("mcp:agent")] {
            let shown = call(&svc, &caller, "drover_lane_read", &args);
            assert!(shown.contains("for *** and ***"), "{shown}");
            let other = call(&svc, &caller, "drover_lane_read", &json!({ "name": "user-shell" }));
            assert!(other.contains("refusing to read non-drover session"), "{other}");
        }
        Ok(())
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
        drover_core::checks_pass!();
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

    fn stdio_ratchet_service() -> Result<(
        drover_core::scratch::ScratchDir,
        Arc<GatedStdioWorktree>,
        Arc<DroverService>,
    )> {
        let root = drover_core::scratch::ScratchDir::new("mcp-stdio-ratchet")?;
        write_stdio_speed_app_recipe(&root)?;
        let wt = Arc::new(GatedStdioWorktree::new(root.to_path_buf(), true));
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
    fn agents_cannot_read_or_answer_an_intake_ask() -> Result<()> {
        let svc = quiet_service(speed_app_only_config(), FakeLaneRunner::new())?;
        let options = ["Copy".to_string(), "Skip".to_string()];
        let ask = svc.create_ask("demo", None, "mirror-intake", "outside words", &options, "test")?;
        let agent = Caller::full("mcp:agent");
        for tool in ["drover_status", "drover_asks_list", "drover_events"] {
            let seen = call(&svc, &agent, tool, &json!({}));
            assert!(seen.contains("withheld from agents"), "{tool}: {seen}");
            assert!(!seen.contains("outside words"), "{tool}: {seen}");
        }
        let refused = call(
            &svc,
            &agent,
            "drover_ask_answer",
            &json!({ "id": ask.id, "choice": "Copy" }),
        );
        assert!(refused.contains("only the owner"), "{refused}");
        assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 1);
        Ok(())
    }

    #[test]
    fn serve_stdio_waits_for_background_ratchet_worker_before_exit() -> Result<()> {
        let (_root, wt, svc) = stdio_ratchet_service()?;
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

        GatedStdioWorktree::wait(&out.flushed);
        GatedStdioWorktree::wait(&wt.entered);
        let written = String::from_utf8(out.buf.lock().unwrap_or_else(PoisonError::into_inner).clone())?;
        assert!(written.contains("queued"), "expected immediate queued reply: {written}");
        assert!(
            done_rx.recv_timeout(Duration::from_millis(15)).is_err(),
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
        Ok(())
    }

    #[test]
    fn serve_stdio_drain_times_out_when_another_process_holds_ratchet_lock() -> Result<()> {
        let root = drover_core::scratch::ScratchDir::new("mcp-stdio-lock-timeout")?;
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

        let daemon_handle = {
            let s = Arc::clone(&svc_daemon);
            std::thread::spawn(move || s.run_due_ratchet_jobs_if_idle(true, Some("demo"), "daemon"))
        };
        GatedStdioWorktree::wait(&daemon_wt.entered);

        let req_line = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"drover_jobs_run","arguments":{"repo":"demo","force":true}}}"#;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let svc_t = Arc::clone(&svc_stdio);
        let stdio_handle = std::thread::spawn(move || -> Result<Vec<u8>> {
            let mut out = Vec::new();
            serve_stdio_io_with_timeout(
                &svc_t,
                Cursor::new(format!("{req_line}\n")),
                &mut out,
                Duration::from_millis(25),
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

        GatedStdioWorktree::signal(&daemon_wt.release);
        daemon_handle
            .join()
            .map_err(|_| anyhow::anyhow!("daemon thread panicked"))??;
        assert!(svc_stdio.wait_for_ratchet_worker(Duration::from_secs(10)));
        Ok(())
    }
}
