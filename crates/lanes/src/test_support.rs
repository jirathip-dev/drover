use crate::model::{AccountInfo, LaneInfo};
use crate::shed::lane_tmp::LaneTmp;
use crate::shed::{
    Closed, FakeLaneRunner, LaneRunner, ShedRunner, SpawnSpec, StillOpen, Transcript, OWNER_LABEL_KEY, OWNER_LABEL_VAL,
};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use shed_client::fake::{Server, World};
use shed_client::proto::flow::{Flow, Life};
use shed_client::proto::{
    AcpSession, EventKind, Logged, MatchParams, Matched, Method, ReadParams, ReadResult, Reported, RpcError, RunParams,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub const LIMIT_TEXT: &str = "You've hit your limit · resets 3pm";

pub const UNSAVED: &str = "cloud: vm-1 had uncommitted changes, which are lost";

pub const KEPT: &str = "cloud: the cloud lane's commits are kept at refs/shed-cloud/abc, not on the branch: the local \
     worktree has uncommitted changes";

pub const NOT_COPIED: &str =
    "cloud: vm-1 stays up until its TTL, its commits could not be copied: reading VM branch failed: network";

pub fn lane_spec(name: &str, role: &str, agent: &str) -> SpawnSpec {
    SpawnSpec {
        name: name.into(),
        repo: "demo".into(),
        issue: 1,
        role: role.into(),
        cwd: "/tmp".into(),
        agent: agent.into(),
        model: None,
        effort: None,
        account: None,
        prompt: "go".into(),
        env: BTreeMap::new(),
        mcp_servers: Vec::new(),
    }
}

/// How `spawn_lane` fails when a first prompt fails with `why` and Shed can't close the lane because of `open`.
pub fn refused_prompt(why: &'static str, open: &str) -> Result<()> {
    Err(anyhow!(why).context(StillOpen(open.into())))
}

/// A fake Shed that runs a hook after each start of a lane. An error of the hook fails the start.
pub struct AfterStart<'a> {
    inner: FakeLaneRunner,
    hook: &'a (dyn Fn() -> Result<()> + Sync),
}

impl<'a> AfterStart<'a> {
    pub fn new(inner: FakeLaneRunner, hook: &'a (dyn Fn() -> Result<()> + Sync)) -> Self {
        Self { inner, hook }
    }
}

impl LaneRunner for AfterStart<'_> {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        self.inner.list_lanes(repo)
    }
    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        let lane = self.inner.spawn_lane(spec)?;
        (self.hook)().map(|()| lane)
    }
    fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
        self.inner.read_lane(name, lines)
    }
    fn close_lane(&self, name: &str) -> Result<Closed> {
        self.inner.close_lane(name)
    }
    fn send_lane(&self, name: &str, text: &str) -> Result<()> {
        self.inner.send_lane(name, text)
    }
    fn accounts(&self, provider: &str) -> Result<Vec<AccountInfo>> {
        self.inner.accounts(provider)
    }
}

pub fn drover_labels() -> BTreeMap<String, String> {
    BTreeMap::from([
        (OWNER_LABEL_KEY.to_string(), OWNER_LABEL_VAL.to_string()),
        ("repo".to_string(), "plush".to_string()),
        ("issue".to_string(), "50".to_string()),
        ("role".to_string(), "fix".to_string()),
    ])
}

pub fn flow(state: Life) -> Flow<Life> {
    Flow {
        state,
        since: 0,
        row: String::new(),
        stuck: None,
    }
}

pub fn lane_from_shed(flow: &str, turn_ended: Option<u64>, reported: &Value) -> Result<LaneInfo> {
    let is_over = matches!(flow, "exited" | "gone");
    let terminal = json!({
        "name": "drv-demo-1-review",
        "id": "t1",
        "labels": {"owner": "drover", "repo": "demo", "issue": "1", "role": "review"},
        "cwd": "/tmp",
        "cmd": ["shed", "acp-bridge"],
        "keep": false,
        "flow": {"state": flow, "since": 0, "row": ""},
        "exit": is_over.then_some(137),
        "pid": (!is_over).then_some(1),
        "reported": reported,
        "session": {"id": "s1", "turn_ended": turn_ended},
    });
    Ok(ShedRunner::map_terminal(serde_json::from_value(terminal)?))
}

pub(crate) fn seed_terminal(server: &Server, name: &str, labels: BTreeMap<String, String>) -> Result<String> {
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

pub fn seed_paused_lane(server: &Server, name: &str, state: Life, labels: BTreeMap<String, String>) -> Result<()> {
    seed_terminal(server, name, labels)?;
    server.with(|w| {
        let term = w.terminal(name).map_err(|e| anyhow!("{e}"))?;
        term.flow = flow(state);
        Ok(())
    })
}

fn cloud_info(place: &str) -> Value {
    json!({"place": place, "name": "vm-1", "workspace": "git"})
}

pub fn run_at(world: &mut World, value: Value, place: &str) -> Result<Value, RpcError> {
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

pub fn cloud_server(place: &'static str) -> Result<Server> {
    let server = Server::start()?;
    server.handle(Method::Run, move |world, value| run_at(world, value, place));
    server.answer(Method::AgentsMatch, json!(Matched::default()));
    Ok(server)
}

pub type Said = Arc<Mutex<(Option<String>, u64)>>;

pub fn said(server: &Server) -> Said {
    let said = Said::default();
    let given = said.clone();
    server.handle(Method::Kill, move |world, value| {
        let name = value
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or_default()
            .to_owned();
        world.exit(&name, 143)?;
        let term = world.terminal(&name)?;
        if let Ok(given) = given.lock() {
            term.flow.since = given.1;
            if let Some(note) = &given.0 {
                term.reported = Some(Reported {
                    state: "error".into(),
                    note: Some(note.clone()),
                    ..Reported::default()
                });
            }
        }
        Ok(json!(term))
    });
    said
}

pub fn say(said: &Said, note: &str, since: u64) {
    if let Ok(mut said) = said.lock() {
        *said = (Some(note.into()), since);
    }
}

pub(crate) fn logs(server: &Server, events: Vec<EventKind>) {
    server.handle(Method::Read, move |world, value| {
        let asked: ReadParams = serde_json::from_value(value).unwrap_or_default();
        let logged = events.iter().filter(|_| asked.events).cloned().zip(1..);
        Ok(json!(ReadResult {
            text: world.screen(&asked.name).to_owned(),
            events: logged.map(|(kind, seq)| Logged { seq, kind }).collect(),
            ..ReadResult::default()
        }))
    });
    server.handle(Method::AgentsMatch, |_, value| {
        let asked: MatchParams = serde_json::from_value(value).unwrap_or_default();
        let limit = (asked.id.ends_with("-acp") && asked.text == LIMIT_TEXT).then_some(asked.text);
        Ok(json!(Matched {
            limit,
            ..Matched::default()
        }))
    });
}

pub fn transcript(events: &[EventKind]) -> Transcript {
    crate::shed::turn::transcript(events)
}

pub fn turn() -> EventKind {
    EventKind::Turn {
        prompt: "go on".into(),
        agent: Vec::new(),
    }
}

pub fn reply(text: &str, stop: &str) -> EventKind {
    EventKind::Reply {
        text: text.into(),
        stop_reason: stop.into(),
    }
}

pub fn end_turn(server: &Server, lane: &str, text: &str, stop: &str) -> Result<()> {
    logs(server, vec![turn(), reply(text, stop)]);
    let session = AcpSession {
        turn_ended: Some(1),
        ..AcpSession::default()
    };
    let set = server.with(|w| w.terminal(lane).map(|t| t.session = Some(session)));
    set.map_err(|e| anyhow::anyhow!("{e}"))
}

pub fn at_limit(server: &Server, lane: &str) -> Result<()> {
    let limited = Reported {
        state: "rate-limited".into(),
        ..Reported::default()
    };
    let set = server.with(|w| w.report(lane, limited).map(drop));
    set.map_err(|e| anyhow::anyhow!("{e}"))
}

pub fn script(at: &Path, body: &str) -> Result<()> {
    fs::write(at, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(at, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn leave_lane_tmp(server: &Server, lane: &str) -> Result<()> {
    let base = server.socket().parent().unwrap_or(server.socket());
    let scratch = LaneTmp::in_base(server.socket(), base.into(), base.into());
    let made = scratch.create(lane, Path::new("/"), &mut BTreeMap::new())?;
    made.ok_or_else(|| anyhow!("no lane TMPDIR"))?.keep();
    Ok(())
}
