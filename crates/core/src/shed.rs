mod background;
pub(crate) mod cloud_close;
mod lane_tmp;

use crate::model::{binding_window, normalize_windows, AccountInfo, LaneInfo, QuotaWindow};
use anyhow::{anyhow, Context, Result};
use background::{background_child, background_held, Processes};
pub use cloud_close::Closed;
use serde_json::{json, Map, Value};
use shed_client::proto::{
    CloudPlace, CloudRun, CloudWorkspace, ErrorCode, Event, EventKind, EventsParams, LsParams, Policy, ReadParams,
    RunParams, TerminalInfo,
};
use shed_client::{Calls, Shed, Streamed};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const OWNER_LABEL_KEY: &str = "owner";
pub const OWNER_LABEL_VAL: &str = "drover";
const LANE_NAME_PREFIX: &str = "drv-";
const MANAGED_LANE_ENV: &str = "DROVER_MANAGED_LANE";
const CLOUD_WAIT: Duration = Duration::from_mins(3);
const VM_LIMIT: &str = " cloud machine(s) in use, limit is ";

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub name: String,
    pub repo: String,
    pub issue: u64,
    pub role: String,
    pub cwd: PathBuf,
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub account: Option<String>,
    pub prompt: String,
    pub env: BTreeMap<String, String>,
    /// The lane's MCP servers in ACP's shapes ([`lane_mcp_servers`]). The lane gets these and no others.
    pub mcp_servers: Vec<Value>,
}

#[derive(Debug, Default)]
pub struct PrunedLaneTmp {
    pub removed: Vec<String>,
    pub held: Vec<crate::ops::HeldWorktree>,
}

pub trait LaneRunner: Send + Sync {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>>;
    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo>;

    fn spawn_cloud_lane(&self, _spec: &SpawnSpec, _upstream: &str) -> Result<LaneInfo> {
        Err(anyhow!("this lane runner has no cloud"))
    }

    fn read_lane(&self, name: &str, lines: usize) -> Result<String>;

    fn lane_messages(&self, _name: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn close_lane(&self, name: &str) -> Result<Closed>;

    fn stop_lane(&self, name: &str) -> Result<()> {
        self.close_lane(name).map(|_| ())
    }

    fn kill_lane(&self, name: &str) -> Result<Closed> {
        self.close_lane(name)
    }

    fn send_lane(&self, name: &str, text: &str) -> Result<()>;

    fn prune_lane_tmp(&self) -> Result<PrunedLaneTmp> {
        Ok(PrunedLaneTmp::default())
    }

    fn accounts(&self, _provider: &str) -> Result<Vec<AccountInfo>> {
        Ok(Vec::new())
    }

    fn all_accounts(&self) -> Result<BTreeMap<String, Vec<AccountInfo>>> {
        Ok(BTreeMap::new())
    }
}

#[must_use]
pub(crate) fn provider_of(agent: &str) -> String {
    match resolve_acp_agent(agent).as_str() {
        "claude-acp" => "claude".into(),
        "codex-acp" => "codex".into(),
        other => other.to_string(),
    }
}

fn map_account(a: shed_client::proto::Account) -> AccountInfo {
    let state = a
        .flow
        .as_ref()
        .and_then(|f| serde_json::to_value(f.state).ok())
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "unknown".into());
    let raw_windows: Vec<QuotaWindow> = a.usage.map_or_default(|u| {
        u.windows
            .into_iter()
            .map(|w| QuotaWindow::new(w.id, w.used_pct, w.resets_at))
            .collect()
    });
    let windows = normalize_windows(raw_windows);
    let binding = binding_window(&windows);
    let used_pct = binding.map(|w| w.used_pct);
    let resets_at = binding.and_then(|w| w.resets_at);
    AccountInfo {
        name: a.name,
        state,
        limited_until: a.limited_until,
        used_pct,
        resets_at,
        max_used_pct: used_pct,
        left_pct: used_pct.map(|p| 100_u32.saturating_sub(p)),
        windows,
        ending: a
            .ends
            .as_ref()
            .is_some_and(|e| !matches!(e.phase, shed_client::proto::EndPhase::Ends)),
        runs: a.runs,
    }
}

pub struct ShedRunner {
    socket: PathBuf,
    tmp: lane_tmp::LaneTmp,
    vm_ttl: Duration,
}

impl ShedRunner {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        let socket = socket.into();
        let tmp = lane_tmp::LaneTmp::for_host(&socket);
        Self {
            socket,
            tmp,
            vm_ttl: crate::config::cloud::CloudConfig::default().vm_ttl(),
        }
    }

    pub(crate) fn sharing_tmp_bases(self, file: PathBuf) -> Self {
        Self {
            tmp: self.tmp.sharing_bases(file),
            ..self
        }
    }

    pub(crate) fn vm_ttl(self, vm_ttl: Duration) -> Self {
        Self { vm_ttl, ..self }
    }

    fn client(&self) -> Shed {
        Shed::at(&self.socket)
            .client("drover")
            .timeout(Some(Duration::from_secs(15)))
    }

    pub(crate) fn map_terminal(t: TerminalInfo) -> LaneInfo {
        Self::map_terminal_among(t, &Processes::default())
    }

    fn map_terminal_among(t: TerminalInfo, processes: &Processes) -> LaneInfo {
        let background = background_held(&t, crate::db::Store::now_ts(), processes);
        let (state, since) = terminal_state_and_since(&t, background);
        let (model, effort, tok_s) = acp_session_telemetry(t.session.as_ref());
        let model_name = t.session.as_ref().and_then(menu_model_name);
        let rss_bytes = t.resources.map(|r| r.rss_mb.saturating_mul(1024 * 1024));
        let cpu_pct = t.resources.map(|r| r.cpu_pct);
        let branch = t.labels.get("branch").filter(|s| !s.is_empty()).cloned();
        let pr_number = t
            .labels
            .get("pr")
            .or_else(|| t.labels.get("pr_number"))
            .and_then(|s| s.parse::<u64>().ok());
        let background = background && !is_reapable_lane_state(&state);
        let cloud = on_cloud(&t);
        LaneInfo {
            name: t.name,
            repo: t.labels.get("repo").cloned(),
            issue: t.labels.get("issue").and_then(|s| s.parse::<u64>().ok()),
            role: t.labels.get("role").cloned(),
            state,
            cwd: t.cwd.to_string_lossy().into_owned(),
            exit: t.exit,
            acp: t.acp,
            account: t.account,
            model,
            model_name,
            effort,
            since,
            tok_s,
            rss_bytes,
            cpu_pct,
            branch,
            pr_number,
            background,
            cloud,
        }
    }

    fn close_and_clean(&self, name: &str) -> Result<Closed> {
        let mut client = self.client();
        let cloud = client.get(name).ok().filter(on_cloud);
        if cloud.is_some() {
            client = client.timeout(Some(CLOUD_WAIT));
        }
        let claimed = self.tmp.claim(name);
        let closed = cloud_close::close(&client, name, self.vm_ttl);
        if closed.is_ok() {
            claimed.remove();
        }
        if !cloud.as_ref().is_some_and(cloud_close::at_limit) {
            return closed;
        }
        let mut closed = closed.context(cloud_close::AtLimit)?;
        closed.unfinished = true;
        Ok(closed)
    }

    fn verify_drover_lane(client: &Shed, name: &str, action: &str) -> Result<TerminalInfo> {
        if !is_drover_lane_name(name) {
            return Err(anyhow!(
                "refusing to {action} non-drover session `{name}`: lane name must start with `{LANE_NAME_PREFIX}`"
            ));
        }
        let term = match client.get(name) {
            Ok(term) => term,
            Err(e) if e.is(ErrorCode::NoSuchTerminal) => {
                return Err(anyhow!("no such lane `{name}`"));
            }
            Err(e) => return Err(e).with_context(|| format!("inspecting shed lane `{name}` before {action}")),
        };
        if let Some(owner) = term
            .labels
            .get(OWNER_LABEL_KEY)
            .filter(|v| v.as_str() != OWNER_LABEL_VAL)
        {
            return Err(anyhow!(
                "refusing to {action} lane `{name}`: owned by `{owner}`, not `{OWNER_LABEL_VAL}`"
            ));
        }
        Ok(term)
    }

    fn run_lane(&self, client: &Shed, params: &RunParams, name: &str) -> Result<TerminalInfo> {
        match client.run(params) {
            Err(err) if err.is(ErrorCode::NameTaken) && is_drover_lane_name(name) => {
                self.reap_stale_and_retry(client, params, name, err)
            }
            run => run.with_context(|| format!("spawning shed lane `{name}`")),
        }
    }

    fn reap_stale_and_retry(
        &self,
        client: &Shed,
        params: &RunParams,
        name: &str,
        name_taken: shed_client::Error,
    ) -> Result<TerminalInfo> {
        let should_reap = match client.get(name) {
            Ok(existing) => is_reapable_terminal(existing),
            Err(e) if e.is(ErrorCode::NoSuchTerminal) => {
                return client
                    .run(params)
                    .with_context(|| format!("spawning shed lane `{name}`"));
            }
            Err(_) => name_taken_flow_state(&name_taken).is_some_and(is_reapable_lane_state),
        };

        if !should_reap {
            return Err(name_taken).with_context(|| format!("spawning shed lane `{name}`"));
        }

        let closed = cloud_close::close(client, name, self.vm_ttl)
            .with_context(|| format!("reaping stale shed lane `{name}` before respawn"))?;
        if let Some(note) = closed.note.filter(|_| closed.partial) {
            return Err(anyhow!("the stale cloud lane `{name}` left commits behind: {note}"));
        }
        client
            .run(params)
            .with_context(|| format!("spawning shed lane `{name}` after reaping stale session"))
    }
}

fn on_cloud(t: &TerminalInfo) -> bool {
    t.cloud.as_ref().is_some_and(|c| c.place == CloudPlace::Cloud)
}

fn lane_params(spec: &SpawnSpec) -> RunParams {
    let acp = resolve_acp_agent(&spec.agent);
    let labels = [
        (OWNER_LABEL_KEY, OWNER_LABEL_VAL.to_string()),
        ("repo", spec.repo.clone()),
        ("issue", spec.issue.to_string()),
        ("role", spec.role.clone()),
    ];
    RunParams {
        name: Some(spec.name.clone()),
        labels: labels.map(|(key, value)| (key.to_string(), value)).into(),
        cwd: spec.cwd.clone(),
        meta: acp_meta(&acp),
        acp: Some(acp),
        model: spec.model.clone(),
        effort: spec.effort.clone(),
        account: spec.account.clone(),
        policy: Some(Policy::Allow),
        ..RunParams::default()
    }
}

fn agent_messages(events: impl IntoIterator<Item = EventKind>) -> Vec<String> {
    let mut messages: Vec<String> = Vec::new();
    let mut tools = HashSet::new();
    let (mut open, mut said) = (false, false);
    for event in events {
        match event {
            EventKind::Text {
                text,
                parent_call: None,
            } => {
                match messages.last_mut().filter(|_| open) {
                    Some(message) => message.push_str(&text),
                    None => messages.push(text),
                }
                (open, said) = (true, true);
            }
            EventKind::ToolCall { id, parent_call, .. } => {
                if tools.insert(id) && parent_call.is_none() {
                    open = false;
                }
            }
            EventKind::Plan { parent_call: None, .. } => open = false,
            EventKind::Turn { .. } => (open, said) = (false, false),
            EventKind::Reply { text, .. } => {
                if !said {
                    messages.push(text);
                }
                (open, said) = (false, false);
            }
            _ => {}
        }
    }
    messages.retain(|m| !m.trim().is_empty());
    messages
}

fn may_have_started(err: &anyhow::Error) -> bool {
    !matches!(err.downcast_ref(), Some(shed_client::Error::Rpc(_)))
}

pub(crate) fn is_vm_limit(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.to_string().contains(VM_LIMIT))
}

#[must_use]
pub(crate) fn is_reapable_lane_state(state: &str) -> bool {
    matches!(state, "asleep" | "hibernated" | "done" | "exited" | "gone")
}

fn terminal_state_and_since(t: &TerminalInfo, background: bool) -> (String, Option<i64>) {
    let flow_state = serde_json::to_value(t.flow.state)
        .ok()
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| if t.live() { "running".into() } else { "exited".into() });
    let is_active_reported = t.reported.as_ref().is_some_and(|r| {
        (background || background_child(t).is_none())
            && matches!(
                r.state.as_str(),
                "working" | "running" | "blocked" | "waiting-approval" | "rate-limited"
            )
    });
    let turn_ended = t
        .session
        .as_ref()
        .and_then(|s| s.turn_ended)
        .filter(|&ts| ts > 0)
        .and_then(|ts| i64::try_from(ts).ok());
    let turn_done = t.session.as_ref().and_then(|s| s.turn_ended).is_some() && !is_active_reported;
    let flow_terminal = !t.live() || is_reapable_lane_state(&flow_state);
    let state = if flow_terminal {
        flow_state
    } else if turn_done {
        "done".into()
    } else if let Some(rep) = t.reported.as_ref() {
        if rep.state.is_empty() {
            flow_state
        } else {
            rep.state.clone()
        }
    } else {
        flow_state
    };
    let flow_since = (t.flow.since > 0).then(|| i64::try_from(t.flow.since).ok()).flatten();
    let since = terminal_since(&state, flow_terminal, turn_done, flow_since, turn_ended);
    (state, since)
}

fn terminal_since(
    state: &str,
    flow_terminal: bool,
    turn_done: bool,
    flow_since: Option<i64>,
    turn_ended: Option<i64>,
) -> Option<i64> {
    if flow_terminal {
        if matches!(state, "done" | "exited" | "gone") {
            match (turn_ended, flow_since) {
                (Some(te), Some(fs)) => Some(te.min(fs)),
                (Some(te), None) => Some(te),
                (None, fs) => fs,
            }
        } else {
            flow_since
        }
    } else if turn_done {
        turn_ended
    } else {
        flow_since
    }
}

pub(crate) fn paused_candidate(lane: &LaneInfo, repo: &str) -> bool {
    lane.repo.as_deref() == Some(repo) && is_drover_lane_name(&lane.name) && is_reapable_lane_state(&lane.state)
}

pub(crate) fn close_paused_lane(lanes: &dyn LaneRunner, repo: &str, lane: &LaneInfo) -> Result<Option<Closed>> {
    let current = lanes.list_lanes(Some(repo))?;
    if !current.iter().any(|now| {
        now.name == lane.name
            && now.issue == lane.issue
            && now.role == lane.role
            && now.cwd == lane.cwd
            && now.since == lane.since
            && paused_candidate(now, repo)
    }) {
        return Ok(None);
    }
    lanes.close_lane(&lane.name).map(Some)
}

fn acp_session_telemetry(
    session: Option<&shed_client::proto::AcpSession>,
) -> (Option<String>, Option<String>, Option<u64>) {
    let Some(s) = session else {
        return (None, None, None);
    };
    let model = s.model.as_deref().filter(|v| !v.is_empty()).map(ToOwned::to_owned);
    let effort = s.effort.as_deref().filter(|v| !v.is_empty()).map(ToOwned::to_owned);
    let tok_s = s
        .stats
        .as_ref()
        .and_then(|st| st.turn.output_rate.or(st.total.output_rate));
    (model, effort, tok_s)
}

fn menu_model_name(session: &shed_client::proto::AcpSession) -> Option<String> {
    let model = session.model.as_deref().filter(|id| !id.is_empty())?;
    session
        .models
        .iter()
        .find(|[id, _]| id == model)
        .map(|[_, name]| name)
        .filter(|name| !name.trim().is_empty())
        .cloned()
}

#[must_use]
pub(crate) fn is_drover_lane_name(name: &str) -> bool {
    name.starts_with(LANE_NAME_PREFIX)
}

fn is_reapable_terminal(term: TerminalInfo) -> bool {
    let drover_owned = term.labels.get(OWNER_LABEL_KEY).is_none_or(|v| v == OWNER_LABEL_VAL);
    drover_owned && is_reapable_lane_state(&ShedRunner::map_terminal(term).state)
}

fn name_taken_flow_state(err: &shed_client::Error) -> Option<&str> {
    let shed_client::Error::Rpc(rpc) = err else {
        return None;
    };
    rpc.data
        .as_deref()
        .and_then(|d| d.pointer("/flow/state"))
        .and_then(Value::as_str)
}

fn resolve_acp_agent(agent: &str) -> String {
    match agent.trim() {
        "claude" => "claude-acp".into(),
        "codex" => "codex-acp".into(),
        "antigravity" => "antigravity-acp".into(),
        other => other.to_string(),
    }
}

fn acp_meta(acp: &str) -> Option<Map<String, Value>> {
    if acp != "claude-acp" {
        return None;
    }
    let mut meta = Map::new();
    meta.insert("claudeCode".into(), json!({"options": {"strictMcpConfig": true}}));
    Some(meta)
}

fn name_values(v: Option<&Value>) -> Value {
    let pairs: Vec<Value> = v
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, val)| json!({"name": k, "value": val.as_str().map_or_else(|| val.to_string(), ToOwned::to_owned)}))
        .collect();
    Value::Array(pairs)
}

fn acp_mcp_server(name: &str, entry: &Value) -> Result<Value> {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("stdio");
    if matches!(kind, "http" | "sse") {
        let url = entry
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("MCP server `{name}`: {kind} server has no url"))?;
        return Ok(json!({"type": kind, "name": name, "url": url, "headers": name_values(entry.get("headers"))}));
    }
    let command = entry
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("MCP server `{name}`: stdio server has no command"))?;
    let args = entry.get("args").cloned().unwrap_or_else(|| json!([]));
    Ok(json!({"name": name, "command": command, "args": args, "env": name_values(entry.get("env"))}))
}

pub(crate) fn lane_mcp_servers(cwd: &Path, names: &[String]) -> Result<Vec<Value>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let src = cwd.join(".mcp.json");
    let text = std::fs::read_to_string(&src).with_context(|| format!("reading {}", src.display()))?;
    let all: Value = serde_json::from_str(&text).with_context(|| format!("{}: not JSON", src.display()))?;
    names
        .iter()
        .map(|n| {
            let entry = all
                .get("mcpServers")
                .and_then(|m| m.get(n))
                .ok_or_else(|| anyhow!("MCP server `{n}` is not in {}", src.display()))?;
            acp_mcp_server(n, entry)
        })
        .collect()
}

#[must_use]
pub(crate) fn kick_reason(event: &Event) -> Option<&'static str> {
    if event.replay {
        return None;
    }
    match &event.kind {
        EventKind::Reply { .. } => Some("lane turn ended"),
        EventKind::Exited { .. } => Some("lane exited"),
        EventKind::ToolCall {
            title,
            status,
            raw_input,
            ..
        } if status == "completed" && is_git_push(title, raw_input.as_ref()) => Some("lane pushed"),
        _ => None,
    }
}

fn is_git_push(title: &str, raw_input: Option<&Value>) -> bool {
    let command = raw_input
        .and_then(|v| v.get("command"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    [title, command].iter().any(|t| t.contains("git push"))
}

/// Follow Shed's event stream for drover's lanes and call `kick(repo, reason)` for each event [`kick_reason`] names, `repo` being the lane's `repo` label.
pub fn follow_lane_events(
    socket: &Path,
    retry: Duration,
    keep_going: &dyn Fn() -> bool,
    kick: &dyn Fn(Option<&str>, &str),
) {
    let mut since: Option<u64> = None;
    while keep_going() {
        let mut labels = BTreeMap::new();
        labels.insert(OWNER_LABEL_KEY.to_string(), OWNER_LABEL_VAL.to_string());
        let params = EventsParams { labels, since };
        if let Ok(stream) = Shed::at(socket).client("drover").events(&params) {
            let mut stream = stream.tick(retry);
            for item in stream.by_ref() {
                match item {
                    Streamed::Item(event) => {
                        since = Some(event.seq);
                        if let Some(reason) = kick_reason(&event) {
                            kick(event.labels.get("repo").map(String::as_str), reason);
                        }
                    }
                    Streamed::Reset(seq) => {
                        since = Some(seq);
                        kick(None, "shed events reset");
                    }
                    Streamed::Lagged(_) => kick(None, "shed events skipped"),
                    Streamed::Quiet | Streamed::Skipped(_) => {}
                }
                if !keep_going() {
                    return;
                }
            }
            since = stream.since().or(since);
        }
        std::thread::sleep(retry);
    }
}

impl LaneRunner for ShedRunner {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        let mut labels = BTreeMap::new();
        labels.insert(OWNER_LABEL_KEY.to_string(), OWNER_LABEL_VAL.to_string());
        if let Some(r) = repo {
            labels.insert("repo".to_string(), r.to_string());
        }
        let terms = self
            .client()
            .ls(&LsParams { labels, parent: None })
            .with_context(|| format!("listing shed terminals via {}", self.socket.display()))?;
        let processes = Processes::default();
        Ok(terms
            .into_iter()
            .map(|t| Self::map_terminal_among(t, &processes))
            .collect())
    }

    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        let mut env = spec.env.clone();
        env.insert(MANAGED_LANE_ENV.to_string(), spec.name.clone());
        let previous = self.tmp.claim(&spec.name);
        let tmp = self
            .tmp
            .create(&spec.name, &spec.cwd, &mut env)
            .with_context(|| format!("creating a private TMPDIR for shed lane `{}`", spec.name))?;
        let params = RunParams {
            replace: true,
            env,
            mcp_servers: spec.mcp_servers.clone(),
            ..lane_params(spec)
        };

        let client = self.client();
        let started = self.run_lane(&client, &params, &spec.name);
        if started.as_ref().err().is_none_or(may_have_started) {
            if let Some(tmp) = tmp {
                tmp.keep();
            }
        }
        let term = started?;
        previous.remove();
        client
            .prompt(&spec.name, &spec.prompt)
            .with_context(|| format!("sending prompt to shed lane `{}`", spec.name))?;
        Ok(Self::map_terminal(term))
    }

    fn spawn_cloud_lane(&self, spec: &SpawnSpec, upstream: &str) -> Result<LaneInfo> {
        let previous = self.tmp.claim(&spec.name);
        let params = RunParams {
            env: BTreeMap::from([(MANAGED_LANE_ENV.to_string(), spec.name.clone())]),
            cloud: Some(CloudRun {
                workspace: CloudWorkspace::Git,
                fallback_local: Some(false),
                upstream: Some(upstream.to_string()),
            }),
            ..lane_params(spec)
        };
        let client = self.client().timeout(Some(CLOUD_WAIT));
        let term = match self.run_lane(&client, &params, &spec.name) {
            Ok(term) => term,
            Err(err) => {
                if may_have_started(&err) && client.get(&spec.name).is_ok_and(|t| on_cloud(&t)) {
                    drop(client.close(&spec.name));
                }
                return Err(err);
            }
        };
        let prompted = if on_cloud(&term) {
            client
                .prompt(&spec.name, &spec.prompt)
                .with_context(|| format!("sending prompt to cloud lane `{}`", spec.name))
        } else {
            Err(anyhow!("shed started `{}` on this host, not on a cloud VM", spec.name))
        };
        if let Err(err) = prompted {
            drop(client.close(&spec.name));
            return Err(err);
        }
        previous.remove();
        Ok(Self::map_terminal(term))
    }

    fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
        let res = self
            .client()
            .read(&ReadParams {
                name: name.to_string(),
                lines: Some(lines),
                history: true,
                ..ReadParams::default()
            })
            .with_context(|| format!("reading shed lane `{name}`"))?;
        Ok(res.text)
    }

    fn lane_messages(&self, name: &str) -> Result<Vec<String>> {
        let res = self
            .client()
            .read(&ReadParams {
                name: name.to_string(),
                events: true,
                ..ReadParams::default()
            })
            .with_context(|| format!("reading the transcript of shed lane `{name}`"))?;
        Ok(agent_messages(res.events.into_iter().map(|logged| logged.kind)))
    }

    fn close_lane(&self, name: &str) -> Result<Closed> {
        self.close_and_clean(name)
            .with_context(|| format!("closing shed lane `{name}`"))
    }

    fn stop_lane(&self, name: &str) -> Result<()> {
        let client = self.client();
        let term = Self::verify_drover_lane(&client, name, "stop")?;
        if term.acp.is_some() {
            client
                .cancel(name)
                .with_context(|| format!("stopping shed lane `{name}`"))
        } else {
            client
                .kill(name)
                .map(|_| ())
                .with_context(|| format!("stopping shed lane `{name}`"))
        }
    }

    fn kill_lane(&self, name: &str) -> Result<Closed> {
        let client = self.client();
        let _term = Self::verify_drover_lane(&client, name, "kill")?;
        self.close_and_clean(name)
            .with_context(|| format!("killing shed lane `{name}`"))
    }

    fn send_lane(&self, name: &str, text: &str) -> Result<()> {
        self.client()
            .prompt(name, text)
            .with_context(|| format!("sending to shed lane `{name}`"))
    }

    fn prune_lane_tmp(&self) -> Result<PrunedLaneTmp> {
        self.tmp.prune(std::time::SystemTime::now(), || self.list_lanes(None))
    }

    fn accounts(&self, provider: &str) -> Result<Vec<AccountInfo>> {
        let provider = provider_of(provider);
        let rows = self
            .client()
            .accounts(Some(&provider))
            .with_context(|| format!("listing shed `{provider}` accounts"))?;
        Ok(rows.into_iter().map(map_account).collect())
    }

    fn all_accounts(&self) -> Result<BTreeMap<String, Vec<AccountInfo>>> {
        let rows = self
            .client()
            .accounts(None)
            .with_context(|| format!("listing shed accounts via {}", self.socket.display()))?;
        let mut by_provider: BTreeMap<String, Vec<AccountInfo>> = BTreeMap::new();
        for row in rows {
            let provider = provider_of(&row.provider);
            by_provider.entry(provider).or_default().push(map_account(row));
        }
        Ok(by_provider)
    }
}

#[derive(Debug, Default)]
pub struct FakeLaneState {
    pub lanes: BTreeMap<String, LaneInfo>,
    pub tails: BTreeMap<String, String>,
    /// What `lane_messages` returns, per lane.
    pub messages: BTreeMap<String, Vec<String>>,
    pub spawned: Vec<SpawnSpec>,
    /// Every `send_lane` call: `(lane, text)`.
    pub sent: Vec<(String, String)>,
    /// Every `stop_lane` call: lane name.
    pub stopped: Vec<String>,
    /// Every `kill_lane` call: lane name.
    pub killed: Vec<String>,
    /// When set, `list_lanes` fails, as a shed outage would.
    pub fail_list: bool,
    /// When set, `read_lane` fails, as a shed outage would.
    pub fail_read: bool,
    /// When set, `close_lane` fails, as a shed outage would.
    pub fail_close: bool,
    /// Every `spawn_cloud_lane` call that started a lane: its spec and the ref sent along.
    pub cloud_spawned: Vec<(SpawnSpec, String)>,
    /// When set, `spawn_cloud_lane` fails with it.
    pub cloud_error: Option<String>,
    /// Every `spawn_cloud_lane` call, also a failed one: lane name.
    pub cloud_asked: Vec<String>,
    /// When set, `spawn_cloud_lane` fails as Shed does while this many cloud lanes are here.
    pub cloud_max: Option<usize>,
    /// `accounts`' rows, per provider.
    pub accounts: BTreeMap<String, Vec<AccountInfo>>,
}

type NextListHook = Box<dyn FnOnce() -> Result<()> + Send>;

#[derive(Clone, Default)]
pub struct FakeLaneRunner {
    pub state: Arc<Mutex<FakeLaneState>>,
    on_next_list: Arc<Mutex<Option<NextListHook>>>,
}

impl FakeLaneRunner {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_state<R>(&self, f: impl FnOnce(&mut FakeLaneState) -> R) -> Result<R> {
        let mut g = self.state.lock().map_err(|_| anyhow!("fake lane lock poisoned"))?;
        Ok(f(&mut g))
    }

    pub fn finish_lane(&self, name: &str, exit: i32, output: &str) -> Result<()> {
        self.with_state(|s| {
            if let Some(l) = s.lanes.get_mut(name) {
                l.state = "exited".into();
                l.exit = Some(exit);
                l.since = Some(crate::db::Store::now_ts());
            }
            s.tails.insert(name.to_string(), output.to_string());
        })
    }
}

impl LaneRunner for FakeLaneRunner {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        if let Some(hook) = self
            .on_next_list
            .lock()
            .map_err(|_| anyhow!("fake lane hook lock poisoned"))?
            .take()
        {
            hook()?;
        }
        if self.with_state(|s| s.fail_list)? {
            return Err(anyhow!("fake lane listing failed"));
        }
        self.with_state(|s| {
            s.lanes
                .values()
                .filter(|l| repo.is_none_or(|r| l.repo.as_deref() == Some(r)))
                .cloned()
                .collect()
        })
    }

    fn spawn_cloud_lane(&self, spec: &SpawnSpec, upstream: &str) -> Result<LaneInfo> {
        let refused = self.with_state(|s| {
            s.cloud_asked.push(spec.name.clone());
            let used = s.lanes.values().filter(|l| l.cloud).count();
            let full = s.cloud_max.filter(|max| used >= *max);
            let limit = full.map(|max| format!("cloud VM start failed: {used}{VM_LIMIT}{max}"));
            s.cloud_error.clone().or(limit)
        })?;
        if let Some(why) = refused {
            return Err(anyhow!(why));
        }
        let info = LaneInfo {
            cloud: true,
            ..self.spawn_lane(spec)?
        };
        self.with_state(|s| {
            s.lanes.insert(spec.name.clone(), info.clone());
            s.cloud_spawned.push((spec.clone(), upstream.to_string()));
            info
        })
    }

    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        self.with_state(|s| {
            let info = LaneInfo {
                name: spec.name.clone(),
                repo: Some(spec.repo.clone()),
                issue: Some(spec.issue),
                role: Some(spec.role.clone()),
                state: "running".into(),
                cwd: spec.cwd.to_string_lossy().into_owned(),
                exit: None,
                acp: Some(spec.agent.clone()),
                account: spec.account.clone(),
                model: spec.model.clone(),
                effort: spec.effort.clone(),
                since: Some(crate::db::Store::now_ts()),
                ..LaneInfo::default()
            };
            s.lanes.insert(spec.name.clone(), info.clone());
            s.spawned.push(spec.clone());
            info
        })
    }

    fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
        if self.with_state(|s| s.fail_read)? {
            return Err(anyhow!("fake lane read failed"));
        }
        let text = self.with_state(|s| s.tails.get(name).cloned().unwrap_or_default())?;
        let skip = text.lines().count().saturating_sub(lines);
        Ok(if skip == 0 {
            text
        } else {
            text.lines().skip(skip).collect::<Vec<_>>().join("\n")
        })
    }

    fn lane_messages(&self, name: &str) -> Result<Vec<String>> {
        if self.with_state(|s| s.fail_read)? {
            return Err(anyhow!("fake lane read failed"));
        }
        self.with_state(|s| s.messages.get(name).cloned().unwrap_or_default())
    }

    fn close_lane(&self, name: &str) -> Result<Closed> {
        if self.with_state(|s| s.fail_close)? {
            return Err(anyhow!("fake lane close failed"));
        }
        self.with_state(|s| {
            s.lanes.remove(name);
            Closed::default()
        })
    }

    fn stop_lane(&self, name: &str) -> Result<()> {
        if !is_drover_lane_name(name) {
            return Err(anyhow!(
                "refusing to stop non-drover session `{name}`: lane name must start with `{LANE_NAME_PREFIX}`"
            ));
        }
        self.with_state(|s| {
            if let Some(lane) = s.lanes.get_mut(name) {
                lane.state = "done".into();
                lane.since = Some(crate::db::Store::now_ts());
                s.stopped.push(name.to_string());
                Ok(())
            } else {
                Err(anyhow!("no lane `{name}`"))
            }
        })?
    }

    fn kill_lane(&self, name: &str) -> Result<Closed> {
        if !is_drover_lane_name(name) {
            return Err(anyhow!(
                "refusing to kill non-drover session `{name}`: lane name must start with `{LANE_NAME_PREFIX}`"
            ));
        }
        self.with_state(|s| {
            if s.lanes.remove(name).is_some() {
                s.killed.push(name.to_string());
                Ok(Closed::default())
            } else {
                Err(anyhow!("no lane `{name}`"))
            }
        })?
    }

    fn send_lane(&self, name: &str, text: &str) -> Result<()> {
        self.with_state(|s| {
            if s.lanes.contains_key(name) {
                s.sent.push((name.to_string(), text.to_string()));
                Ok(())
            } else {
                Err(anyhow!("no lane `{name}`"))
            }
        })?
    }

    fn accounts(&self, provider: &str) -> Result<Vec<AccountInfo>> {
        let key = provider_of(provider);
        self.with_state(|s| {
            s.accounts
                .get(&key)
                .or_else(|| s.accounts.get(provider))
                .cloned()
                .unwrap_or_default()
        })
    }

    fn all_accounts(&self) -> Result<BTreeMap<String, Vec<AccountInfo>>> {
        self.with_state(|s| {
            let mut by_provider: BTreeMap<String, Vec<AccountInfo>> = BTreeMap::new();
            for (provider, accounts) in &s.accounts {
                by_provider
                    .entry(provider_of(provider))
                    .or_default()
                    .extend(accounts.iter().cloned());
            }
            by_provider
        })
    }
}

#[must_use]
pub fn default_lane_name(repo: &str, issue: u64, role: &str) -> String {
    let clean: String = repo
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("{LANE_NAME_PREFIX}{clean}-{issue}-{role}")
}

#[must_use]
pub fn shed_socket_exists(path: &Path) -> bool {
    path.exists()
}

#[cfg(test)]
impl FakeLaneRunner {
    pub(crate) fn on_next_list(&self, hook: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
        let mut guard = self
            .on_next_list
            .lock()
            .map_err(|_| anyhow!("fake lane hook lock poisoned"))?;
        *guard = Some(Box::new(hook));
        Ok(())
    }
}

#[cfg(test)]
impl ShedRunner {
    pub(crate) fn beside(server: &shed_client::fake::Server) -> Self {
        let socket = server.socket();
        let base = socket.parent().unwrap_or(socket).to_path_buf();
        Self {
            socket: socket.to_path_buf(),
            tmp: lane_tmp::LaneTmp::in_base(socket, base.clone(), base),
            vm_ttl: crate::config::cloud::CloudConfig::default().vm_ttl(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use shed_client::fake::{Server, World};
    use shed_client::proto::flow::{Flow, Life};
    use shed_client::proto::{AcpSession, Matched, Method, Reported, RpcError};

    pub(crate) fn test_spec(name: &str) -> SpawnSpec {
        SpawnSpec {
            name: name.to_string(),
            repo: "plush".into(),
            issue: 50,
            role: "fix".into(),
            cwd: PathBuf::from("/tmp"),
            agent: "codex".into(),
            model: None,
            effort: None,
            account: None,
            prompt: "fix issue 50".into(),
            env: BTreeMap::new(),
            mcp_servers: Vec::new(),
        }
    }

    fn drover_labels() -> BTreeMap<String, String> {
        BTreeMap::from([
            (OWNER_LABEL_KEY.to_string(), OWNER_LABEL_VAL.to_string()),
            ("repo".to_string(), "plush".to_string()),
            ("issue".to_string(), "50".to_string()),
            ("role".to_string(), "fix".to_string()),
        ])
    }

    fn reported(state: &str) -> Result<Reported> {
        Ok(serde_json::from_value(json!({ "state": state }))?)
    }

    fn flow(state: Life) -> Flow<Life> {
        Flow {
            state,
            since: 0,
            row: String::new(),
            stuck: None,
        }
    }

    fn seed_terminal(server: &Server, name: &str, labels: BTreeMap<String, String>) -> Result<String> {
        let info = server
            .with(|w| {
                w.run(RunParams {
                    name: Some(name.to_string()),
                    labels,
                    ..RunParams::default()
                })
            })
            .map_err(|e| anyhow!("{e}"))?;
        Ok(info.id)
    }

    #[test]
    fn bug_365_lane_messages_keep_each_message_whole_and_apart() -> Result<()> {
        let server = Server::start()?;
        let call = |id: &str, status: &str, parent: Option<&str>| json!({"event": "tool_call", "id": id, "title": "run", "status": status, "parent_call": parent});
        let text = |text: &str| json!({"event": "text", "text": text});
        let events: Vec<Value> = [
            json!({"event": "turn", "prompt": "answer it"}),
            text("Pushing while the "),
            text("cleanup finishes."),
            call("a", "pending", None),
            json!({"event": "text", "text": "from a subagent", "parent_call": "a"}),
            text("## Spike findings\n"),
            call("a", "completed", None),
            call("b", "pending", Some("a")),
            text("### Answer\nYes."),
            json!({"event": "reply", "stop_reason": "end_turn",
                   "text": "Pushing while the cleanup finishes.## Spike findings\n### Answer\nYes."}),
            json!({"event": "turn", "prompt": "time is up"}),
            json!({"event": "reply", "text": "Done.", "stop_reason": "end_turn"}),
        ]
        .into_iter()
        .zip(1..)
        .map(|(mut event, seq)| {
            if let Some(event) = event.as_object_mut() {
                event.insert("seq".into(), json!(seq));
            }
            event
        })
        .collect();
        server.answer(
            shed_client::proto::Method::Read,
            json!({"text": "", "events": events, "cursor": {"seq": 12, "screen": 0}}),
        );
        assert_eq!(
            ShedRunner::beside(&server).lane_messages("drv-demo-1-spike")?,
            [
                "Pushing while the cleanup finishes.",
                "## Spike findings\n### Answer\nYes.",
                "Done."
            ]
        );
        let asked = server.seen().into_iter().next_back().map(|(_, params)| params);
        assert_eq!(asked.and_then(|p| p.get("events").cloned()), Some(json!(true)));
        Ok(())
    }

    #[test]
    fn map_terminal_treats_asleep_done_exited_and_gone_as_non_live_and_reapable() -> Result<()> {
        let server = Server::start()?;
        let name = "drv-plush-50-fix";
        seed_terminal(&server, name, drover_labels())?;
        let working_rep = reported("working")?;

        for (life, expected_state, pid) in [
            (Life::Asleep, "asleep", Some(1)),
            (Life::Done, "done", Some(1)),
            (Life::Exited, "exited", None),
            (Life::Gone, "gone", None),
        ] {
            let term = server.with(|w| {
                let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
                t.flow = flow(life);
                t.reported = Some(working_rep.clone());
                t.pid = pid;
                Ok::<_, anyhow::Error>(t.clone())
            })?;
            let lane = ShedRunner::map_terminal(term.clone());
            assert_eq!(lane.state, expected_state);
            assert!(!lane.is_live(), "{expected_state} lane must be non-live / harvestable");
            assert!(is_reapable_lane_state(&lane.state));
            assert!(is_reapable_terminal(term));
        }

        let session: AcpSession = serde_json::from_value(json!({ "id": "s1", "turn_ended": 100 }))?;
        let turn_ended_term = server.with(|w| {
            let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
            t.flow = flow(Life::Running);
            t.reported = None;
            t.pid = Some(1);
            t.session = Some(session);
            Ok::<_, anyhow::Error>(t.clone())
        })?;
        let turn_ended_lane = ShedRunner::map_terminal(turn_ended_term.clone());
        assert_eq!(turn_ended_lane.state, "done");
        assert!(!turn_ended_lane.is_live());
        assert!(is_reapable_terminal(turn_ended_term));
        Ok(())
    }

    #[test]
    fn map_terminal_keeps_active_lane_states_live_and_non_reapable() -> Result<()> {
        let server = Server::start()?;
        let name = "drv-plush-50-fix";
        seed_terminal(&server, name, drover_labels())?;

        for (life, rep, expected_state) in [
            (Life::Running, Some("working"), "working"),
            (Life::Running, None, "running"),
            (Life::Starting, None, "starting"),
            (Life::Running, Some("rate-limited"), "rate-limited"),
            (Life::Running, Some("blocked"), "blocked"),
        ] {
            let rep_val = rep.map(reported).transpose()?;
            let active_term = server.with(|w| {
                let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
                t.flow = flow(life);
                t.reported = rep_val;
                t.session = None;
                Ok::<_, anyhow::Error>(t.clone())
            })?;
            let lane = ShedRunner::map_terminal(active_term.clone());
            assert_eq!(lane.state, expected_state);
            assert!(lane.is_live(), "{expected_state} must stay live");
            assert!(
                !is_reapable_terminal(active_term),
                "{expected_state} must not be reapable"
            );
        }
        Ok(())
    }

    fn seed_paused_lane(server: &Server, name: &str, state: Life, labels: BTreeMap<String, String>) -> Result<()> {
        seed_terminal(server, name, labels)?;
        server.with(|w| {
            let term = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
            term.flow = flow(state);
            Ok(())
        })
    }

    fn plush_service(server: &Server) -> Result<crate::DroverService> {
        use crate::config::{Config, RepoConfig};

        let work_dir = server.socket().with_extension("work");
        let mut cfg = Config {
            work_dir: work_dir.clone(),
            derived_data_max_age_hours: 0,
            min_free_disk_gb: Some(0),
            ..Config::default()
        };
        cfg.repo.insert("plush".into(), RepoConfig::default());
        let store = crate::db::Store::open_memory()?;
        store.queue_add("plush", 51, Some("waiting"), None, "test")?;
        Ok(crate::DroverService::with_components(
            cfg,
            store,
            Arc::new(ShedRunner::beside(server)),
            Arc::new(crate::drive::GitWorktreeManager { work_dir }),
            Arc::new(|_| Ok(Box::new(crate::host::fake::FakeHost::new()))),
        ))
    }

    #[test]
    fn housekeep_reports_and_records_pruned_lane_tmpdirs() -> Result<()> {
        let server = Server::start()?;
        let svc = plush_service(&server)?;
        seed_paused_lane(&server, "drv-plush-51-impl", Life::Running, drover_labels())?;
        let base = server.socket().parent().unwrap_or(server.socket());
        let scratch = lane_tmp::LaneTmp::in_base(server.socket(), base.into(), base.into());
        for lane in ["drv-plush-51-impl", "drv-plush-60-impl"] {
            let made = scratch.create(lane, Path::new("/"), &mut BTreeMap::new())?;
            made.ok_or_else(|| anyhow!("no lane TMPDIR"))?.keep();
        }
        assert_eq!(svc.housekeep("test")?.removed_lane_tmp.len(), 0);
        for dir in std::fs::read_dir(base)? {
            if let Ok(owner) = std::fs::File::open(dir?.path().join("owner.json")) {
                owner.set_modified(std::time::UNIX_EPOCH)?;
            }
        }
        assert_eq!(svc.housekeep("test")?.removed_lane_tmp.len(), 1);
        let events = svc.list_events(Some("drover"), None, &["housekeep".into()], 1)?;
        let data = &events.first().ok_or_else(|| anyhow!("no housekeep event"))?.data;
        assert_eq!(
            (&data["removed_lane_tmp"], &data["outcome"]),
            (&json!(1), &json!("reclaimed"))
        );
        Ok(())
    }

    #[test]
    fn pause_drive_and_housekeep_reap_only_idle_owned_lanes_without_starting_work() -> Result<()> {
        let server = Server::start()?;
        let svc = plush_service(&server)?;
        let seed = |name, state| seed_paused_lane(&server, name, state, drover_labels());
        seed("drv-plush-50-fix", Life::Asleep)?;
        seed("drv-plush-51-impl", Life::Running)?;
        seed("manual", Life::Done)?;
        for (key, value) in [(OWNER_LABEL_KEY, "elsewhere"), ("repo", "other")] {
            let mut labels = drover_labels();
            labels.insert(key.into(), value.into());
            seed_paused_lane(&server, &format!("drv-{value}"), Life::Done, labels)?;
        }
        let exists = |name: &str| server.with(|w| w.terminal(name).is_ok());
        svc.set_repo_paused("plush", true, "test")?;
        assert!(!exists("drv-plush-50-fix"));
        seed("drv-plush-52-fix", Life::Done)?;
        seed("drv-plush-53-fix", Life::Gone)?;
        assert!(svc.drive_now(Some("plush"), "test")?.is_empty());
        assert!(!exists("drv-plush-52-fix") && !exists("drv-plush-53-fix"));
        seed("drv-plush-54-fix", Life::Exited)?;
        svc.housekeep("test")?;
        assert!(!exists("drv-plush-54-fix"));
        for kept in ["manual", "drv-elsewhere", "drv-other", "drv-plush-51-impl"] {
            assert!(exists(kept), "removed {kept}");
        }
        assert!(!server
            .seen()
            .iter()
            .any(|(m, _)| matches!(m, Method::Run | Method::Send)));
        Ok(())
    }

    #[test]
    fn spawn_lane_reaps_asleep_drv_session_on_name_taken_and_succeeds() -> Result<()> {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let name = "drv-plush-50-fix";

        let old_id = seed_terminal(&server, name, drover_labels())?;
        let working_rep = reported("working")?;
        server.with(|w| {
            let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
            t.flow = flow(Life::Asleep);
            t.reported = Some(working_rep);
            Ok::<_, anyhow::Error>(())
        })?;

        let listed = runner.list_lanes(Some("plush"))?;
        assert_eq!(listed.len(), 1);
        let first = listed.first().ok_or_else(|| anyhow!("expected listed lane"))?;
        assert_eq!(first.state, "asleep");
        assert!(!first.is_live());

        let spawned = runner.spawn_lane(&test_spec(name))?;
        assert_eq!(spawned.name, name);
        assert_eq!(spawned.state, "running");
        assert!(spawned.is_live());

        let new_id = server.with(|w| w.terminal(name).map(|t| t.id.clone()).map_err(|e| anyhow!("{e}")))?;
        assert_ne!(new_id, old_id, "must have created a fresh terminal run");

        let methods: Vec<Method> = server.seen().into_iter().map(|(m, _)| m).collect();
        assert!(methods.contains(&Method::Get), "expected inspect via get: {methods:?}");
        assert!(
            methods.contains(&Method::Kill),
            "expected kill during reap: {methods:?}"
        );
        assert!(methods.contains(&Method::Rm), "expected rm during reap: {methods:?}");
        assert!(
            methods.contains(&Method::Send),
            "expected prompt send after respawn: {methods:?}"
        );
        Ok(())
    }

    #[test]
    fn spawn_lane_reaps_done_drv_session_on_name_taken_and_succeeds() -> Result<()> {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let name = "drv-loom-136-fix";

        let old_id = seed_terminal(&server, name, drover_labels())?;
        let done_rep = reported("done")?;
        server.with(|w| w.report(name, done_rep)).map_err(|e| anyhow!("{e}"))?;

        let spawned = runner.spawn_lane(&test_spec(name))?;
        assert_eq!(spawned.name, name);
        assert_eq!(spawned.state, "running");

        let new_id = server.with(|w| w.terminal(name).map(|t| t.id.clone()).map_err(|e| anyhow!("{e}")))?;
        assert_ne!(new_id, old_id);
        Ok(())
    }

    #[test]
    fn spawn_lane_never_kills_actively_working_or_running_session_on_name_taken() -> Result<()> {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let name = "drv-plush-50-fix";

        let old_id = seed_terminal(&server, name, drover_labels())?;
        let working_rep = reported("working")?;
        server
            .with(|w| w.report(name, working_rep))
            .map_err(|e| anyhow!("{e}"))?;

        let err = runner
            .spawn_lane(&test_spec(name))
            .err()
            .ok_or_else(|| anyhow!("expected NAME_TAKEN error for active working lane"))?;
        assert!(
            err.to_string().contains("spawning shed lane") && format!("{err:#}").contains("NAME_TAKEN"),
            "unexpected error: {err:#}"
        );

        let methods: Vec<Method> = server.seen().into_iter().map(|(m, _)| m).collect();
        assert!(
            !methods.contains(&Method::Kill),
            "must never kill a working lane: {methods:?}"
        );
        assert!(
            !methods.contains(&Method::Rm),
            "must never rm a working lane: {methods:?}"
        );
        assert!(
            !methods.contains(&Method::Send),
            "must not send prompt on failed spawn: {methods:?}"
        );

        let still_id = server.with(|w| w.terminal(name).map(|t| t.id.clone()).map_err(|e| anyhow!("{e}")))?;
        assert_eq!(still_id, old_id, "working lane must remain untouched");
        Ok(())
    }

    #[test]
    fn spawn_lane_never_reaps_non_drv_or_foreign_owner_asleep_session() -> Result<()> {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let hibernated = reported("hibernated")?;

        let shell_name = "user-shell";
        seed_terminal(&server, shell_name, BTreeMap::new())?;
        server
            .with(|w| w.report(shell_name, hibernated.clone()))
            .map_err(|e| anyhow!("{e}"))?;
        assert!(runner.spawn_lane(&test_spec(shell_name)).is_err());

        let foreign_name = "drv-foreign-1-impl";
        seed_terminal(
            &server,
            foreign_name,
            BTreeMap::from([(OWNER_LABEL_KEY.to_string(), "someone-else".to_string())]),
        )?;
        server
            .with(|w| w.report(foreign_name, hibernated))
            .map_err(|e| anyhow!("{e}"))?;
        assert!(runner.spawn_lane(&test_spec(foreign_name)).is_err());

        let methods: Vec<Method> = server.seen().into_iter().map(|(m, _)| m).collect();
        assert!(
            !methods.contains(&Method::Kill),
            "must not kill non-drover sessions: {methods:?}"
        );
        assert!(
            !methods.contains(&Method::Rm),
            "must not rm non-drover sessions: {methods:?}"
        );
        Ok(())
    }

    #[test]
    fn spawn_lane_falls_back_to_name_taken_payload_when_get_fails() -> Result<()> {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let name = "drv-plush-50-fix";

        seed_terminal(&server, name, drover_labels())?;
        let hibernated = reported("hibernated")?;
        server
            .with(|w| w.report(name, hibernated))
            .map_err(|e| anyhow!("{e}"))?;
        server.fail(Method::Get, RpcError::new(ErrorCode::Internal, "get unavailable"));

        let spawned = runner.spawn_lane(&test_spec(name))?;
        assert_eq!(spawned.name, name);
        assert_eq!(spawned.state, "running");

        let err = runner
            .spawn_lane(&test_spec(name))
            .err()
            .ok_or_else(|| anyhow!("expected NAME_TAKEN error for running lane"))?;
        assert!(format!("{err:#}").contains("NAME_TAKEN"), "unexpected error: {err:#}");
        Ok(())
    }

    fn cloud_info(place: &str) -> Value {
        json!({"place": place, "name": "vm-1", "workspace": "git"})
    }

    pub(crate) fn run_at(world: &mut World, value: Value, place: &str) -> Result<Value, RpcError> {
        let run: RunParams = serde_json::from_value(value).unwrap_or_default();
        let name = run.name.clone().unwrap_or_default();
        let on_vm = run.cloud.is_some();
        world.run(run)?;
        let term = world.terminal(&name)?;
        if on_vm {
            term.cloud = serde_json::from_value(cloud_info(place)).ok();
        }
        Ok(json!(term))
    }

    pub(crate) fn cloud_server(place: &'static str) -> Result<Server> {
        let server = Server::start()?;
        server.handle(Method::Run, move |world, value| run_at(world, value, place));
        server.answer(Method::AgentsMatch, json!(Matched::default()));
        Ok(server)
    }

    fn last_run(server: &Server) -> Result<RunParams> {
        let seen = server.seen();
        let (_, params) = seen.iter().rfind(|(m, _)| *m == Method::Run).context("no run")?;
        Ok(serde_json::from_value(params.clone())?)
    }

    #[test]
    fn a_cloud_lane_asks_shed_for_a_git_workspace_without_its_own_fallback() -> Result<()> {
        let server = cloud_server("cloud")?;
        let runner = ShedRunner::beside(&server);
        let mut spec = test_spec("drv-plush-50-impl");
        spec.env.insert("SECRET".into(), "value".into());
        let lane = runner.spawn_cloud_lane(&spec, "refs/remotes/origin/staging")?;
        assert!(lane.cloud);
        let run = last_run(&server)?;
        let cloud = run.cloud.context("no cloud")?;
        assert_eq!(cloud.workspace, CloudWorkspace::Git);
        assert_eq!(cloud.fallback_local, Some(false));
        assert_eq!(cloud.upstream.as_deref(), Some("refs/remotes/origin/staging"));
        assert_eq!(
            run.env.keys().collect::<Vec<_>>(),
            [MANAGED_LANE_ENV],
            "the lane's own env stays here"
        );
        assert!(!run.replace, "a start that finishes late must not replace a local lane");
        assert_eq!(run.labels, drover_labels());

        runner.close_lane(&spec.name)?;
        assert_eq!(runner.list_lanes(None)?.len(), 0);
        runner.spawn_lane(&spec)?;
        let run = last_run(&server)?;
        assert!(run.cloud.is_none() && run.replace && run.env.contains_key("SECRET"));
        assert!(!runner.list_lanes(None)?.iter().any(|l| l.cloud));
        Ok(())
    }

    #[test]
    fn a_failed_cloud_start_leaves_no_lane_behind() -> Result<()> {
        let spec = test_spec("drv-plush-50-impl");
        let start = |server: &Server| {
            let runner = ShedRunner::beside(server);
            let failed = runner.spawn_cloud_lane(&spec, "refs/remotes/origin/staging").is_err();
            Ok::<_, anyhow::Error>((failed, runner.list_lanes(None)?.len()))
        };
        let refused = Server::start()?;
        refused.fail(Method::Run, RpcError::new(ErrorCode::Internal, "cloud VM start failed"));
        assert_eq!(start(&refused)?, (true, 0));

        let full = Server::start()?;
        let said = "cloud VM start failed: 2 cloud machine(s) in use, limit is 2";
        full.fail(Method::Run, RpcError::new(ErrorCode::Internal, said));
        for (server, limit) in [(&refused, false), (&full, true)] {
            let runner = ShedRunner::beside(server);
            let err = runner.spawn_cloud_lane(&spec, "refs/remotes/origin/staging").err();
            assert_eq!(err.as_ref().map(super::is_vm_limit), Some(limit), "{err:?}");
        }

        let ignored = cloud_server("host")?;
        assert_eq!(start(&ignored)?, (true, 0), "a lane on this host is not a cloud lane");

        let mute = cloud_server("cloud")?;
        mute.fail(Method::Send, RpcError::new(ErrorCode::Internal, "no input"));
        assert_eq!(start(&mute)?, (true, 0));

        let busy = cloud_server("cloud")?;
        ShedRunner::beside(&busy).spawn_lane(&spec)?;
        assert_eq!(start(&busy)?, (true, 1), "a live lane of that name is kept");
        Ok(())
    }

    #[test]
    fn spawn_lane_retries_when_colliding_session_vanishes_before_get() -> Result<()> {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let name = "drv-plush-50-fix";

        seed_terminal(&server, name, drover_labels())?;
        let hibernated = reported("hibernated")?;
        server
            .with(|w| w.report(name, hibernated))
            .map_err(|e| anyhow!("{e}"))?;

        server.handle(Method::Get, move |w, _params| {
            w.terminals.remove(name);
            Err(RpcError::new(ErrorCode::NoSuchTerminal, name))
        });

        let spawned = runner.spawn_lane(&test_spec(name))?;
        assert_eq!(spawned.name, name);
        assert_eq!(spawned.state, "running");

        let methods: Vec<Method> = server.seen().into_iter().map(|(m, _)| m).collect();
        assert!(
            !methods.contains(&Method::Kill),
            "no kill needed once vanished: {methods:?}"
        );
        assert!(
            !methods.contains(&Method::Rm),
            "no rm needed once vanished: {methods:?}"
        );
        Ok(())
    }

    fn stats_json(turn_rate: Option<u64>, total_rate: Option<u64>) -> Value {
        json!({
            "turns": 1,
            "turn": { "generating_ms": 1000, "tools_ms": 0, "waiting_ms": 0, "output_rate": turn_rate },
            "total": { "generating_ms": 2000, "tools_ms": 0, "waiting_ms": 0, "output_rate": total_rate }
        })
    }

    #[test]
    fn map_terminal_populates_telemetry_fields_from_shed_session_and_resources() -> Result<()> {
        let server = Server::start()?;
        let name = "drv-drover-96-impl";
        let mut labels = drover_labels();
        labels.insert("branch".into(), "drover/issue-96".into());
        labels.insert("pr_number".into(), "142".into());
        seed_terminal(&server, name, labels)?;

        let session: AcpSession = serde_json::from_value(json!({
            "id": "sess-1",
            "model": "claude-opus-4-6",
            "effort": "high",
            "stats": stats_json(Some(42), Some(31))
        }))?;
        let resources: shed_client::proto::Resources = serde_json::from_value(json!({
            "rss_mb": 256,
            "cpu_pct": 18
        }))?;
        let term = server.with(|w| {
            let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
            t.flow = Flow {
                state: Life::Running,
                since: 1_797_700_123,
                row: String::new(),
                stuck: None,
            };
            t.acp = Some("claude-acp".into());
            t.session = Some(session);
            t.resources = Some(resources);
            Ok::<_, anyhow::Error>(t.clone())
        })?;
        let lane = ShedRunner::map_terminal(term);
        assert_eq!(lane.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(lane.effort.as_deref(), Some("high"));
        assert_eq!(lane.since, Some(1_797_700_123));
        assert_eq!(lane.tok_s, Some(42), "turn output_rate takes precedence");
        assert_eq!(lane.rss_bytes, Some(256 * 1024 * 1024));
        assert_eq!(lane.cpu_pct, Some(18));
        assert_eq!(lane.branch.as_deref(), Some("drover/issue-96"));
        assert_eq!(lane.pr_number, Some(142));
        Ok(())
    }

    #[test]
    fn map_terminal_falls_back_to_total_tok_s_and_omits_absent_fields() -> Result<()> {
        let server = Server::start()?;
        let name = "drv-drover-96-fallback";
        seed_terminal(&server, name, drover_labels())?;
        let session: AcpSession = serde_json::from_value(json!({
            "id": "sess-2",
            "stats": stats_json(None, Some(29))
        }))?;
        let term = server.with(|w| {
            let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
            t.flow = flow(Life::Running);
            t.session = Some(session);
            t.resources = None;
            Ok::<_, anyhow::Error>(t.clone())
        })?;
        let lane = ShedRunner::map_terminal(term);
        assert_eq!(lane.tok_s, Some(29));
        assert_eq!(lane.since, None, "since == 0 maps to None");
        let serialized = serde_json::to_value(&lane)?;
        let obj = serialized
            .as_object()
            .ok_or_else(|| anyhow!("LaneInfo must serialize to an object"))?;
        for absent in [
            "model",
            "effort",
            "since",
            "rss_bytes",
            "cpu_pct",
            "branch",
            "pr_number",
        ] {
            assert!(!obj.contains_key(absent), "absent `{absent}` must be omitted: {obj:?}");
        }
        assert_eq!(obj.get("tok_s"), Some(&json!(29)));
        Ok(())
    }

    fn listed_lane_json(acp: &str, session: Option<Value>) -> Result<Value> {
        let server = Server::start()?;
        let name = "drv-drover-375-impl";
        seed_terminal(&server, name, drover_labels())?;
        let session: Option<AcpSession> = session.map(serde_json::from_value).transpose()?;
        server.with(|w| {
            let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
            t.acp = Some(acp.into());
            t.session = session;
            Ok::<_, anyhow::Error>(())
        })?;
        let lanes = ShedRunner::beside(&server).list_lanes(None)?;
        let lane = lanes.first().ok_or_else(|| anyhow!("missing lane"))?;
        Ok(serde_json::to_value(lane)?)
    }

    #[test]
    fn lanes_carry_the_menu_name_of_their_model_for_every_provider() -> Result<()> {
        for (acp, model, name) in [
            ("claude-acp", "opus", "Opus 5.6"),
            ("codex-acp", "gpt-6-luna", "6 Luna"),
            ("antigravity-acp", "gemini-4-neon", "Gemini Neon"),
            ("made-up-acp", "zz/quokka:9", "  Quokka (Nine)  "),
        ] {
            let lane = listed_lane_json(
                acp,
                Some(json!({
                    "id": "sess-1",
                    "model": model,
                    "models": [["other", "Other"], [model, name], ["last", "Last"]]
                })),
            )?;
            assert_eq!(lane.get("model"), Some(&json!(model)), "{acp}: {lane}");
            assert_eq!(lane.get("model_name"), Some(&json!(name)), "{acp}: {lane}");
        }
        Ok(())
    }

    #[test]
    fn lanes_leave_out_a_menu_name_shed_does_not_give() -> Result<()> {
        for (case, model, models) in [
            ("no match", Some("opus"), json!([["opus-old", "Old"], ["Opus", "Case"]])),
            ("empty list", Some("opus"), json!([])),
            ("empty name", Some("opus"), json!([["opus", ""]])),
            ("blank name", Some("opus"), json!([["opus", " \t"]])),
            ("no model", None, json!([["opus", "Opus 5.6"]])),
            ("empty model", Some(""), json!([["", "Default"]])),
        ] {
            let lane = listed_lane_json(
                "claude-acp",
                Some(json!({ "id": "sess-1", "model": model, "models": models })),
            )?;
            let expected = model.filter(|id| !id.is_empty()).map(|id| json!(id));
            assert_eq!(lane.get("model"), expected.as_ref(), "{case}: {lane}");
            assert_eq!(lane.get("model_name"), None, "{case}: {lane}");
        }
        let lane = listed_lane_json("claude-acp", None)?;
        assert_eq!(lane.get("model"), None, "no session: {lane}");
        assert_eq!(lane.get("model_name"), None, "no session: {lane}");
        Ok(())
    }

    #[test]
    fn stop_lane_cancels_acp_kills_non_acp_and_rejects_unowned_sessions() -> Result<()> {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);

        let acp_name = "drv-drover-96-impl";
        seed_terminal(&server, acp_name, drover_labels())?;
        server.with(|w| {
            let t = w.terminal(acp_name).map_err(|e| anyhow!("{e}"))?;
            t.acp = Some("claude-acp".into());
            Ok::<_, anyhow::Error>(())
        })?;
        runner.stop_lane(acp_name)?;
        let seen = server.seen();
        assert!(seen.iter().any(|(m, _)| *m == Method::Get));
        assert!(seen.iter().any(|(m, _)| *m == Method::Send));
        assert!(!seen.iter().any(|(m, _)| *m == Method::Kill || *m == Method::Rm));

        let raw_name = "drv-drover-96-raw";
        seed_terminal(&server, raw_name, drover_labels())?;
        let before_raw = server.seen().len();
        runner.stop_lane(raw_name)?;
        let raw_methods: Vec<Method> = server.seen().into_iter().skip(before_raw).map(|(m, _)| m).collect();
        assert!(raw_methods.contains(&Method::Kill), "{raw_methods:?}");
        assert!(!raw_methods.contains(&Method::Rm), "{raw_methods:?}");

        seed_terminal(&server, "user-shell", BTreeMap::new())?;
        seed_terminal(
            &server,
            "drv-foreign-1-impl",
            BTreeMap::from([(OWNER_LABEL_KEY.to_string(), "someone-else".to_string())]),
        )?;
        let before_refuse = server.seen().len();
        assert!(runner.stop_lane("user-shell").is_err());
        assert!(runner.stop_lane("drv-foreign-1-impl").is_err());
        let refused_methods: Vec<Method> = server.seen().into_iter().skip(before_refuse).map(|(m, _)| m).collect();
        assert!(
            !refused_methods
                .iter()
                .any(|m| matches!(m, Method::Send | Method::Kill | Method::Rm)),
            "refused stop must not mutate terminals: {refused_methods:?}"
        );
        Ok(())
    }

    #[test]
    fn kill_lane_closes_drover_lane_and_rejects_unowned_sessions() -> Result<()> {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);

        let name = "drv-drover-96-review";
        seed_terminal(&server, name, drover_labels())?;
        runner.kill_lane(name)?;
        let methods: Vec<Method> = server.seen().into_iter().map(|(m, _)| m).collect();
        assert!(methods.contains(&Method::Get), "{methods:?}");
        assert!(methods.contains(&Method::Kill), "{methods:?}");
        assert!(methods.contains(&Method::Rm), "{methods:?}");

        seed_terminal(&server, "user-shell", BTreeMap::new())?;
        seed_terminal(
            &server,
            "drv-foreign-2-impl",
            BTreeMap::from([(OWNER_LABEL_KEY.to_string(), "other".to_string())]),
        )?;
        let before_refuse = server.seen().len();
        assert!(runner.kill_lane("user-shell").is_err());
        assert!(runner.kill_lane("drv-foreign-2-impl").is_err());
        let refused_methods: Vec<Method> = server.seen().into_iter().skip(before_refuse).map(|(m, _)| m).collect();
        assert!(
            !refused_methods.iter().any(|m| matches!(m, Method::Kill | Method::Rm)),
            "refused kill must not kill/rm terminals: {refused_methods:?}"
        );
        Ok(())
    }

    #[test]
    fn bug_131_spawn_and_send_lane_frame_multiline_prompts_as_single_acp_turn() -> Result<()> {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let name = "drv-drover-131-review";
        let mut spec = test_spec(name);
        spec.prompt = "Review PR #1\nline two\n+ diff line\nVERDICT: PASS".to_string();

        runner.spawn_lane(&spec)?;
        let followup = "Owner note line 1\nOwner note line 2";
        runner.send_lane(name, followup)?;

        let sent_texts: Vec<String> = server
            .seen()
            .into_iter()
            .filter_map(|(m, params)| {
                if m == Method::Send {
                    params.get("text").and_then(Value::as_str).map(ToOwned::to_owned)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            sent_texts.len(),
            2,
            "expected one framed send per prompt: {sent_texts:?}"
        );

        for (raw, expected) in sent_texts.iter().zip([spec.prompt.as_str(), followup]) {
            let json_line = raw
                .strip_prefix('\x1e')
                .and_then(|rest| rest.strip_suffix('\n'))
                .ok_or_else(|| anyhow!("prompt must be RS-framed single JSON line: {raw:?}"))?;
            assert!(
                !json_line.contains('\n'),
                "framed prompt payload must not contain raw newlines: {json_line:?}"
            );
            let parsed: Value = serde_json::from_str(json_line)?;
            assert_eq!(parsed.get("prompt").and_then(Value::as_str), Some(expected));
        }
        Ok(())
    }

    #[test]
    fn map_terminal_uses_turn_ended_for_running_turn_done_and_terminal_states() -> Result<()> {
        let server = Server::start()?;
        let name = "drv-drover-104-impl";
        seed_terminal(&server, name, drover_labels())?;

        let session: AcpSession = serde_json::from_value(json!({ "id": "s1", "turn_ended": 1_700_000_005 }))?;
        let term = server.with(|w| {
            let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
            t.flow = Flow {
                state: Life::Running,
                since: 1_700_000_000,
                row: String::new(),
                stuck: None,
            };
            t.reported = None;
            t.pid = Some(1);
            t.session = Some(session);
            Ok::<_, anyhow::Error>(t.clone())
        })?;
        let lane = ShedRunner::map_terminal(term);
        assert_eq!(lane.state, "done");
        assert_eq!(lane.since, Some(1_700_000_005));

        let zero_session: AcpSession = serde_json::from_value(json!({ "id": "s2", "turn_ended": 0 }))?;
        let zero_term = server.with(|w| {
            let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
            t.flow.since = 1_700_000_000;
            t.session = Some(zero_session);
            Ok::<_, anyhow::Error>(t.clone())
        })?;
        let zero_lane = ShedRunner::map_terminal(zero_term);
        assert_eq!(zero_lane.state, "done");
        assert_eq!(zero_lane.since, None);

        let exited_session: AcpSession = serde_json::from_value(json!({ "id": "s3", "turn_ended": 1_700_000_005 }))?;
        let exited_term = server.with(|w| {
            let t = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
            t.flow = Flow {
                state: Life::Exited,
                since: 1_700_000_500,
                row: String::new(),
                stuck: None,
            };
            t.exit = Some(0);
            t.pid = None;
            t.session = Some(exited_session);
            Ok::<_, anyhow::Error>(t.clone())
        })?;
        let exited_lane = ShedRunner::map_terminal(exited_term);
        assert_eq!(exited_lane.state, "exited");
        assert_eq!(exited_lane.since, Some(1_700_000_005));
        Ok(())
    }
}
