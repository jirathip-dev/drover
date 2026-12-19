use crate::model::{AccountInfo, LaneInfo};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};
use shed_client::proto::{
    Event, EventKind, EventsParams, LsParams, Policy, ReadParams, RunParams, SendParams, TerminalInfo,
};
use shed_client::{Calls, Shed, Streamed};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const OWNER_LABEL_KEY: &str = "owner";
pub const OWNER_LABEL_VAL: &str = "drover";

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub name: String,
    pub repo: String,
    pub issue: u64,
    pub role: String,
    pub cwd: PathBuf,
    pub agent: String,
    pub model: Option<String>,
    pub account: Option<String>,
    pub prompt: String,
    pub env: BTreeMap<String, String>,
    /// The lane's MCP servers in ACP's shapes ([`lane_mcp_servers`]). The lane gets these and no others.
    pub mcp_servers: Vec<Value>,
}

pub trait LaneRunner: Send + Sync {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>>;
    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo>;
    fn read_lane(&self, name: &str, lines: usize) -> Result<String>;
    fn close_lane(&self, name: &str) -> Result<()>;

    /// Type `text` into lane `name` as a new prompt (owner notes, the stall nudge).
    fn send_lane(&self, name: &str, text: &str) -> Result<()>;

    /// `provider`'s accounts as Shed lists them (`shed account ls`), in Shed's order.
    fn accounts(&self, _provider: &str) -> Result<Vec<AccountInfo>> {
        Ok(Vec::new())
    }
}

/// The Shed account provider for an agent: `claude` and `claude-acp` are both `claude`.
#[must_use]
pub(crate) fn provider_of(agent: &str) -> String {
    let acp = resolve_acp_agent(agent);
    acp.strip_suffix("-acp").map_or_else(|| acp.clone(), ToOwned::to_owned)
}

/// One `shed account ls` row as drover reads it.
fn map_account(a: shed_client::proto::Account) -> AccountInfo {
    let state = a
        .flow
        .as_ref()
        .and_then(|f| serde_json::to_value(f.state).ok())
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "unknown".into());
    AccountInfo {
        name: a.name,
        state,
        limited_until: a.limited_until,
        max_used_pct: a
            .usage
            .as_ref()
            .and_then(|u| u.windows.iter().map(|w| w.used_pct).max()),
        ending: a
            .ends
            .as_ref()
            .is_some_and(|e| !matches!(e.phase, shed_client::proto::EndPhase::Ends)),
        runs: a.runs,
    }
}

pub struct ShedRunner {
    socket: PathBuf,
}

impl ShedRunner {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self { socket: socket.into() }
    }

    fn client(&self) -> Shed {
        Shed::at(&self.socket)
            .client("drover")
            .timeout(Some(Duration::from_secs(15)))
    }

    fn map_terminal(t: TerminalInfo) -> LaneInfo {
        let flow_state = serde_json::to_value(t.flow.state)
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| if t.live() { "running".into() } else { "exited".into() });
        let is_active_reported = t.reported.as_ref().is_some_and(|r| {
            let bg_child_fallback =
                r.state == "running" && r.note.as_deref().is_some_and(|n| n.starts_with("running: "));
            !bg_child_fallback
                && matches!(
                    r.state.as_str(),
                    "working" | "running" | "blocked" | "waiting-approval" | "rate-limited"
                )
        });
        let turn_done = t.session.as_ref().and_then(|s| s.turn_ended).is_some() && !is_active_reported;
        let state = if !t.live() || matches!(flow_state.as_str(), "done" | "asleep" | "exited" | "gone") {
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
        }
    }
}

fn resolve_acp_agent(agent: &str) -> String {
    match agent.trim() {
        "claude" => "claude-acp".into(),
        "codex" => "codex-acp".into(),
        "antigravity" => "antigravity-acp".into(),
        other => other.to_string(),
    }
}

/// The ACP session options for `acp`: Claude lanes load only the MCP servers drover passes (`strictMcpConfig`),
/// never the user's global stdio servers from `~/.claude.json`, whose wrappers outlive the turn.
fn acp_meta(acp: &str) -> Option<Map<String, Value>> {
    if acp != "claude-acp" {
        return None;
    }
    let mut meta = Map::new();
    meta.insert("claudeCode".into(), json!({"options": {"strictMcpConfig": true}}));
    Some(meta)
}

/// `{"K": "v"}` as ACP's `[{"name": "K", "value": "v"}]`.
fn name_values(v: Option<&Value>) -> Value {
    let pairs: Vec<Value> = v
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, val)| json!({"name": k, "value": val.as_str().map_or_else(|| val.to_string(), ToOwned::to_owned)}))
        .collect();
    Value::Array(pairs)
}

/// One `.mcp.json` entry in ACP's shape: stdio `{name, command, args, env}`, or `{type, name, url, headers}`.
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

/// The MCP servers named in `names`, read from `<cwd>/.mcp.json` and turned into ACP's shapes. No names gives no
/// servers (the file is not read); a name the file lacks is an error, so a lane never starts without a server it
/// was configured to have.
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

/// Why a Shed event should start a drive tick now, or `None` for an event drive need not react to: a lane's turn
/// ended (`reply`), it ran `git push`, or its program exited. Replayed history never kicks.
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

/// Follow Shed's event stream for drover's lanes and call `kick(repo, reason)` for each event [`kick_reason`]
/// names, `repo` being the lane's `repo` label. Reconnects after `retry` when the stream ends or Shed is down,
/// resuming after the last event seen. Runs until `keep_going` returns false (checked at least every `retry`).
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
                    // A gap: something may have finished unseen, so look now.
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
        Ok(terms.into_iter().map(Self::map_terminal).collect())
    }

    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        let mut labels = BTreeMap::new();
        labels.insert(OWNER_LABEL_KEY.to_string(), OWNER_LABEL_VAL.to_string());
        labels.insert("repo".to_string(), spec.repo.clone());
        labels.insert("issue".to_string(), spec.issue.to_string());
        labels.insert("role".to_string(), spec.role.clone());
        let acp = resolve_acp_agent(&spec.agent);

        let params = RunParams {
            name: Some(spec.name.clone()),
            replace: true,
            labels,
            cwd: spec.cwd.clone(),
            acp: Some(acp.clone()),
            model: spec.model.clone(),
            account: spec.account.clone(),
            policy: Some(Policy::Allow),
            env: spec.env.clone(),
            mcp_servers: spec.mcp_servers.clone(),
            meta: acp_meta(&acp),
            ..RunParams::default()
        };

        let client = self.client();
        let term = client
            .run(&params)
            .with_context(|| format!("spawning shed lane `{}`", spec.name))?;
        client
            .send(&SendParams {
                name: spec.name.clone(),
                text: spec.prompt.clone(),
                ..SendParams::default()
            })
            .with_context(|| format!("sending prompt to shed lane `{}`", spec.name))?;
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

    fn close_lane(&self, name: &str) -> Result<()> {
        self.client()
            .close(name)
            .with_context(|| format!("closing shed lane `{name}`"))
    }

    fn send_lane(&self, name: &str, text: &str) -> Result<()> {
        self.client()
            .send(&SendParams {
                name: name.to_string(),
                text: text.to_string(),
                ..SendParams::default()
            })
            .with_context(|| format!("sending to shed lane `{name}`"))
    }

    fn accounts(&self, provider: &str) -> Result<Vec<AccountInfo>> {
        let rows = self
            .client()
            .accounts(Some(provider))
            .with_context(|| format!("listing shed `{provider}` accounts"))?;
        Ok(rows.into_iter().map(map_account).collect())
    }
}

#[derive(Debug, Default)]
pub struct FakeLaneState {
    pub lanes: BTreeMap<String, LaneInfo>,
    pub tails: BTreeMap<String, String>,
    pub spawned: Vec<SpawnSpec>,
    /// Every `send_lane` call: `(lane, text)`.
    pub sent: Vec<(String, String)>,
    /// When set, `list_lanes` fails, as a shed outage would.
    pub fail_list: bool,
    /// When set, `read_lane` fails, as a shed outage would.
    pub fail_read: bool,
    /// `accounts`' rows, per provider.
    pub accounts: BTreeMap<String, Vec<AccountInfo>>,
}

#[derive(Clone, Default)]
pub struct FakeLaneRunner {
    pub state: Arc<Mutex<FakeLaneState>>,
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
            }
            s.tails.insert(name.to_string(), output.to_string());
        })
    }
}

impl LaneRunner for FakeLaneRunner {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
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
            };
            s.lanes.insert(spec.name.clone(), info.clone());
            s.spawned.push(spec.clone());
            info
        })
    }

    fn read_lane(&self, name: &str, _lines: usize) -> Result<String> {
        if self.with_state(|s| s.fail_read)? {
            return Err(anyhow!("fake lane read failed"));
        }
        self.with_state(|s| s.tails.get(name).cloned().unwrap_or_default())
    }

    fn close_lane(&self, name: &str) -> Result<()> {
        self.with_state(|s| {
            s.lanes.remove(name);
        })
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
        self.with_state(|s| s.accounts.get(provider).cloned().unwrap_or_default())
    }
}

#[must_use]
pub fn default_lane_name(repo: &str, issue: u64, role: &str) -> String {
    let clean: String = repo
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("drv-{clean}-{issue}-{role}")
}

#[must_use]
pub fn shed_socket_exists(path: &Path) -> bool {
    path.exists()
}
