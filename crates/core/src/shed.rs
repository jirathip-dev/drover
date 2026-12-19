use crate::model::LaneInfo;
use anyhow::{anyhow, Context, Result};
use shed_client::proto::{LsParams, Policy, ReadParams, RunParams, SendParams, TerminalInfo};
use shed_client::{Calls, Shed};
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
}

pub trait LaneRunner: Send + Sync {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>>;
    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo>;
    fn read_lane(&self, name: &str, lines: usize) -> Result<String>;
    fn close_lane(&self, name: &str) -> Result<()>;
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

        let params = RunParams {
            name: Some(spec.name.clone()),
            replace: true,
            labels,
            cwd: spec.cwd.clone(),
            acp: Some(resolve_acp_agent(&spec.agent)),
            model: spec.model.clone(),
            account: spec.account.clone(),
            policy: Some(Policy::Allow),
            env: spec.env.clone(),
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
}

#[derive(Debug, Default)]
pub struct FakeLaneState {
    pub lanes: BTreeMap<String, LaneInfo>,
    pub tails: BTreeMap<String, String>,
    pub spawned: Vec<SpawnSpec>,
    /// When set, `list_lanes` fails, as a shed outage would.
    pub fail_list: bool,
    /// When set, `read_lane` fails, as a shed outage would.
    pub fail_read: bool,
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
