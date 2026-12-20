//! v1 parity (#18): event-driven drive kicks, `private_names`, scoped lane MCP, extra-round answers, and the
//! Anvil PR prompt.

use super::{acted, demo_service_with, finish, sample_entry};
use crate::config::{scrub_names, ProviderKind, RepoConfig, PRIVATE_NAMES_ENV};
use crate::db::{is_round_grant_answer, Store};
use crate::drive::{anvil_pr_howto, WorktreeManager};
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::service::DroverService;
use crate::shed::{
    follow_lane_events, kick_reason, lane_mcp_servers, FakeLaneRunner, LaneRunner, ShedRunner, SpawnSpec,
};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use shed_client::fake::Server;
use shed_client::proto::{EventKind, Method, RunParams};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// A fresh, empty temp folder for test `name`.
fn tmpdir(name: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("drv-parity-{}-{name}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Worktrees in one real folder; check runs fail, print a private name, and record the env they got.
struct RecordingWorktree {
    dir: PathBuf,
    check_env: Mutex<Vec<BTreeMap<String, String>>>,
}

impl WorktreeManager for RecordingWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, _issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(self.dir.clone())
    }

    fn run_checks(&self, _cwd: &Path, _check_cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.check_env
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .push(env.clone());
        Ok((
            false,
            "error: test acme_corp_fixture leaked Acme Corp into the log".into(),
        ))
    }

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, _job: &str) -> Result<PathBuf> {
        Ok(self.dir.clone())
    }
}

fn private_repo() -> RepoConfig {
    let mut env = BTreeMap::new();
    env.insert("EXTRA".to_string(), "1".to_string());
    RepoConfig {
        private_names: vec!["Acme Corp".into(), "  ".into(), "Initech".into()],
        env,
        ci_flaky_retries: 0,
        ..RepoConfig::default()
    }
}

#[test]
fn private_names_env_joins_trimmed_names_and_wins_over_env() {
    let mut cfg = private_repo();
    cfg.env.insert(PRIVATE_NAMES_ENV.into(), "stale".into());
    let env = cfg.lane_env();
    assert_eq!(
        env.get(PRIVATE_NAMES_ENV).map(String::as_str),
        Some("Acme Corp\nInitech")
    );
    assert_eq!(env.get("EXTRA").map(String::as_str), Some("1"));
    // No names: no variable at all.
    assert!(!RepoConfig::default().lane_env().contains_key(PRIVATE_NAMES_ENV));
}

#[test]
fn scrub_replaces_every_name_case_insensitively() {
    let names = vec!["Acme Corp".to_string(), "Initech".to_string(), String::new()];
    assert_eq!(
        scrub_names("ACME CORP and initech, again acme corp — ünïcode ok", &names),
        "*** and ***, again *** — ünïcode ok"
    );
    assert_eq!(scrub_names("nothing here", &names), "nothing here");
}

#[test]
fn private_names_parse_from_repo_toml_and_round_trip() -> Result<()> {
    let raw = r#"
[repo.demo]
provider = "anvil"
slug = "demo"
private_names = ["Acme Corp"]
mcp = ["docs"]
hook_secret = "s3cret"

[repo.demo.env]
FOO = "bar"
"#;
    let cfg: crate::config::Config = toml::from_str(raw)?;
    let repo = cfg.repo("demo")?;
    assert_eq!(repo.private_names, vec!["Acme Corp".to_string()]);
    assert_eq!(repo.env.get("FOO").map(String::as_str), Some("bar"));
    assert_eq!(repo.mcp, vec!["docs".to_string()]);
    assert_eq!(repo.hook_secret.as_deref(), Some("s3cret"));
    // `Config::save` (pause/resume) must not drop them.
    let back: crate::config::Config = toml::from_str(&toml::to_string_pretty(&cfg)?)?;
    assert_eq!(back.repo("demo")?.private_names, repo.private_names);
    assert_eq!(back.repo("demo")?.env, repo.env);
    Ok(())
}

/// Put `issue` in review with a finished review lane that printed `out`, for the next drive tick to harvest.
fn finish_review_lane(svc: &DroverService, lanes: &FakeLaneRunner, issue: u64, out: &str) -> Result<()> {
    let mut entry = svc
        .with_store_ro(|s| s.queue_get("demo", issue))??
        .ok_or_else(|| anyhow!("queue row missing"))?;
    entry.stage = IssueStage::Review;
    entry.lane = Some("drv-demo-1-review".into());
    svc.with_store_ro(|s| s.queue_upsert(&entry))??;
    lanes.spawn_lane(&SpawnSpec {
        name: "drv-demo-1-review".into(),
        repo: "demo".into(),
        issue,
        role: "review".into(),
        cwd: PathBuf::from("/tmp"),
        agent: "claude".into(),
        model: None,
        effort: None,
        account: None,
        prompt: String::new(),
        env: BTreeMap::new(),
        mcp_servers: Vec::new(),
    })?;
    finish(lanes, "drv-demo-1-review", out)
}

/// Checks and lanes get `$DROVER_PRIVATE_NAMES`; the stored check tail, verdict tail, failure notes and the
/// issue comment drive posts never carry a private name.
#[test]
fn drive_injects_private_names_and_scrubs_stored_logs() -> Result<()> {
    let dir = tmpdir("private")?;
    let worktrees = Arc::new(RecordingWorktree {
        dir,
        check_env: Mutex::new(Vec::new()),
    });
    let (svc, host, lanes) = demo_service_with(private_repo(), worktrees.clone())?;
    let issue = host.create_issue("Widget", "body", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    let impl_env = lanes
        .with_state(|s| s.spawned.first().map(|l| l.env.clone()))?
        .unwrap_or_default();
    assert_eq!(
        impl_env.get(PRIVATE_NAMES_ENV).map(String::as_str),
        Some("Acme Corp\nInitech")
    );
    assert!(
        lanes.with_state(|s| s.spawned.iter().all(|l| !l.prompt.contains("Acme Corp")))?,
        "the names are never put in a prompt"
    );

    host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks failed"));
    let check_env = worktrees.check_env.lock().map_err(|_| anyhow!("poisoned"))?.clone();
    assert!(
        check_env
            .iter()
            .all(|e| e.get(PRIVATE_NAMES_ENV).map(String::as_str) == Some("Acme Corp\nInitech")),
        "{check_env:?}"
    );

    finish_review_lane(
        &svc,
        &lanes,
        issue.number,
        "Initech's API is wrong here.\nVERDICT: FAIL",
    )?;
    svc.drive_now(Some("demo"), "test")?;

    let events = serde_json::to_string(&svc.recent_events(Some("demo"), 100)?)?;
    let comments = serde_json::to_string(&host.with_state(|s| s.comments.clone())?)?;
    let notes = serde_json::to_string(
        &svc.with_store_ro(|s| s.queue_get("demo", issue.number))??
            .map(|e| e.workflow.notes),
    )?;
    assert!(
        events.contains("checks-fail") && events.contains("review-verdict"),
        "{events}"
    );
    assert!(comments.contains("***'s API"), "{comments}");
    for (what, text) in [("events", &events), ("comments", &comments), ("notes", &notes)] {
        let lower = text.to_lowercase();
        assert!(
            !lower.contains("acme corp") && !lower.contains("initech"),
            "{what} leak a name: {text}"
        );
    }
    Ok(())
}

#[test]
fn lane_mcp_servers_copy_only_named_servers_in_acp_shape() -> Result<()> {
    let dir = tmpdir("mcp")?;
    let all = json!({"mcpServers": {
        "docs": {"command": "npx", "args": ["docs"], "env": {"K": "v"}},
        "web": {"type": "http", "url": "http://x", "headers": {"H": "h"}},
        "other": {"command": "other"}}});
    std::fs::write(dir.join(".mcp.json"), all.to_string())?;
    let got = lane_mcp_servers(&dir, &["docs".into(), "web".into()])?;
    assert_eq!(
        got,
        vec![
            json!({"name": "docs", "command": "npx", "args": ["docs"], "env": [{"name": "K", "value": "v"}]}),
            json!({"type": "http", "name": "web", "url": "http://x", "headers": [{"name": "H", "value": "h"}]}),
        ]
    );
    // No names: nothing, and the file is not needed.
    assert_eq!(lane_mcp_servers(Path::new("/nonexistent"), &[])?, Vec::<Value>::new());
    // A configured name the file lacks is an error, not a silently MCP-less lane.
    let missing = lane_mcp_servers(&dir, &["nope".into()]).map_err(|e| e.to_string());
    assert!(missing.is_err_and(|e| e.contains("`nope`")));
    Ok(())
}

/// Shed is asked for exactly the lane's MCP servers, and a Claude lane is told to load no others
/// (`strictMcpConfig`), so the user's global stdio servers are never started for it.
#[test]
fn shed_runner_passes_scoped_mcp_and_strict_config() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::new(server.socket());
    let servers = vec![json!({"name": "docs", "command": "npx", "args": [], "env": []})];
    for (agent, strict) in [("claude", true), ("codex", false)] {
        runner.spawn_lane(&SpawnSpec {
            name: format!("drv-demo-1-{agent}"),
            repo: "demo".into(),
            issue: 1,
            role: "impl".into(),
            cwd: PathBuf::from("/tmp"),
            agent: agent.into(),
            model: None,
            effort: None,
            account: None,
            prompt: "go".into(),
            env: BTreeMap::from([(PRIVATE_NAMES_ENV.to_string(), "Acme".to_string())]),
            mcp_servers: servers.clone(),
        })?;
        let run = server
            .seen()
            .into_iter()
            .rev()
            .find_map(|(m, v)| (m == Method::Run).then_some(v))
            .ok_or_else(|| anyhow!("no run call"))?;
        assert_eq!(run.get("mcp_servers"), Some(&Value::Array(servers.clone())), "{run}");
        let strict_flag = run.pointer("/meta/claudeCode/options/strictMcpConfig").cloned();
        assert_eq!(strict_flag, strict.then_some(Value::Bool(true)), "{agent}: {run}");
        assert_eq!(run.pointer(&format!("/env/{PRIVATE_NAMES_ENV}")), Some(&json!("Acme")));
        assert_eq!(run.get("effort"), None, "unset effort is omitted from RunParams: {run}");
    }
    Ok(())
}

#[test]
fn effort_and_review_effort_parse_round_trip_and_forward_to_shed() -> Result<()> {
    let raw = r#"
[repo.demo]
provider = "anvil"
slug = "demo"
agent = "antigravity-acp"
model = "gemini-4-neon"
effort = "high"
review_agent = "codex"
review_model = "gpt-5.4"
review_effort = "medium"

[repo.plain]
provider = "anvil"
slug = "plain"
"#;
    let cfg: crate::config::Config = toml::from_str(raw)?;
    let demo = cfg.repo("demo")?;
    assert_eq!(demo.effort.as_deref(), Some("high"));
    assert_eq!(demo.review_effort.as_deref(), Some("medium"));
    let plain = cfg.repo("plain")?;
    assert_eq!(plain.effort, None);
    assert_eq!(plain.review_effort, None);

    let serialized = toml::to_string_pretty(&cfg)?;
    let back: crate::config::Config = toml::from_str(&serialized)?;
    assert_eq!(back.repo("demo")?.effort.as_deref(), Some("high"));
    assert_eq!(back.repo("demo")?.review_effort.as_deref(), Some("medium"));
    assert_eq!(back.repo("plain")?.effort, None);
    assert_eq!(back.repo("plain")?.review_effort, None);

    let server = Server::start()?;
    let runner = ShedRunner::new(server.socket());
    runner.spawn_lane(&SpawnSpec {
        name: "drv-demo-85-impl".into(),
        repo: "demo".into(),
        issue: 85,
        role: "impl".into(),
        cwd: PathBuf::from("/tmp"),
        agent: "antigravity".into(),
        model: Some("gemini-4-neon".into()),
        effort: Some("high".into()),
        account: Some("work".into()),
        prompt: "go".into(),
        env: BTreeMap::new(),
        mcp_servers: Vec::new(),
    })?;
    let run = server
        .seen()
        .into_iter()
        .rev()
        .find_map(|(m, v)| (m == Method::Run).then_some(v))
        .ok_or_else(|| anyhow!("no run call"))?;
    assert_eq!(run.get("acp"), Some(&json!("antigravity-acp")), "{run}");
    assert_eq!(run.get("model"), Some(&json!("gemini-4-neon")), "{run}");
    assert_eq!(run.get("effort"), Some(&json!("high")), "{run}");
    assert_eq!(run.get("account"), Some(&json!("work")), "{run}");
    Ok(())
}

fn event(kind: &Value) -> Result<shed_client::proto::Event> {
    let mut v = json!({"seq": 1, "name": "drv-demo-1-impl", "labels": {"repo": "demo"}});
    if let (Some(obj), Some(extra)) = (v.as_object_mut(), kind.as_object()) {
        obj.extend(extra.clone());
    }
    Ok(serde_json::from_value(v)?)
}

#[test]
fn kick_reason_reacts_to_turn_end_push_and_exit_only() -> Result<()> {
    let reply = json!({"event": "reply", "text": "done", "stop_reason": "end_turn"});
    assert_eq!(kick_reason(&event(&reply)?), Some("lane turn ended"));
    let mut replayed = reply;
    if let Some(o) = replayed.as_object_mut() {
        o.insert("replay".into(), json!(true));
    }
    assert_eq!(kick_reason(&event(&replayed)?), None, "replayed history never kicks");
    assert_eq!(
        kick_reason(&event(&json!({"event": "exited", "code": 0}))?),
        Some("lane exited")
    );
    let push = |status: &str, cmd: &str| {
        event(
            &json!({"event": "tool_call", "id": "c", "title": "Bash", "status": status,
            "kind": "execute", "raw_input": {"command": cmd}}),
        )
    };
    assert_eq!(
        kick_reason(&push("completed", "git push -u origin drover/issue-1")?),
        Some("lane pushed")
    );
    assert_eq!(kick_reason(&push("in_progress", "git push")?), None);
    assert_eq!(kick_reason(&push("completed", "cargo test")?), None);
    let titled = event(&json!({"event": "tool_call", "id": "c", "title": "git push origin x", "status": "completed"}))?;
    assert_eq!(kick_reason(&titled), Some("lane pushed"));
    assert_eq!(kick_reason(&event(&json!({"event": "text", "text": "hi"}))?), None);
    Ok(())
}

/// The follower sees a live lane's turn end on Shed's event stream and kicks that lane's repo.
#[test]
fn follower_kicks_the_lane_repo_on_a_shed_reply() -> Result<()> {
    let server = Server::start()?;
    let labels = BTreeMap::from([
        ("owner".to_string(), "drover".to_string()),
        ("repo".to_string(), "demo".to_string()),
    ]);
    server.with(|w| {
        w.run(RunParams {
            name: Some("drv-demo-1-impl".into()),
            labels,
            ..RunParams::default()
        })
    })?;
    let (tx, rx) = mpsc::channel::<(Option<String>, String)>();
    let stop = Arc::new(AtomicBool::new(false));
    let socket = server.socket().to_path_buf();
    let stop_f = Arc::clone(&stop);
    let follower = std::thread::spawn(move || {
        follow_lane_events(
            &socket,
            Duration::from_millis(50),
            &|| !stop_f.load(Ordering::SeqCst),
            &|repo, reason| drop(tx.send((repo.map(ToString::to_string), reason.to_string()))),
        );
    });
    // The follower subscribes on its own thread: emit until it hears one.
    let mut got = None;
    for _ in 0..100 {
        server.with(|w| {
            w.emit(
                "drv-demo-1-impl",
                EventKind::Reply {
                    text: "done".into(),
                    stop_reason: "end_turn".into(),
                },
            )
        });
        if let Ok(kick) = rx.recv_timeout(Duration::from_millis(50)) {
            got = Some(kick);
            break;
        }
    }
    stop.store(true, Ordering::SeqCst);
    drop(follower.join());
    assert_eq!(got, Some((Some("demo".to_string()), "lane turn ended".to_string())));
    Ok(())
}

#[test]
fn service_kicks_on_answered_ask_and_queued_issue() -> Result<()> {
    let (svc, host, _) = demo_service_with(
        RepoConfig::default(),
        Arc::new(super::DummyWorktree { checks_ok: true }),
    )?;
    let seen = Arc::new(Mutex::new(Vec::<(Option<String>, String)>::new()));
    let sink = Arc::clone(&seen);
    svc.set_kick_hook(Arc::new(move |repo, reason| {
        if let Ok(mut g) = sink.lock() {
            g.push((repo.map(ToString::to_string), reason.to_string()));
        }
    }));
    let issue = host.create_issue("Widget", "", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let ask = svc.create_ask("demo", Some(issue.number), "owner", "Q?", &["A".into()], "test")?;
    svc.answer_ask(&ask.id, "1", "owner")?;
    let seen = seen.lock().map_err(|_| anyhow!("poisoned"))?.clone();
    assert_eq!(
        seen,
        vec![
            (Some("demo".to_string()), "issue queued".to_string()),
            (Some("demo".to_string()), "ask answered".to_string()),
        ]
    );
    Ok(())
}

#[test]
fn extra_round_options_grant_a_round_however_worded() -> Result<()> {
    let opts = |o: &[&str]| o.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    // drover's own options, and reworded or older cards offering a round.
    assert!(is_round_grant_answer("Give one more fix round", &[]));
    assert!(is_round_grant_answer("Rebase in another fix round", &[]));
    let v1 = opts(&["Give one more fix round (round 4 of 3)", "Park"]);
    assert!(is_round_grant_answer("give one more fix round (round 4 of 3)", &v1));
    let other = opts(&["Try another fix round with a rebase", "Park issue"]);
    assert!(is_round_grant_answer("Try another fix round with a rebase", &other));
    // Free text that is not one of the ask's options never grants, even when it mentions a round.
    assert!(!is_round_grant_answer("sure, one more fix round I guess", &v1));
    assert!(!is_round_grant_answer("Park", &v1));
    assert!(!is_round_grant_answer("Retry impl lane", &opts(&["Retry impl lane"])));

    // End to end: a drive card worded differently still gets its round back.
    let store = Store::open_memory()?;
    let mut entry = sample_entry(30, IssueStage::WaitingAsk);
    entry.round = 3;
    store.queue_upsert(&entry)?;
    let ask = store.open_or_reuse_ask("demo", Some(30), "escalate", "Spent", &v1, "drover")?;
    store.answer_ask(&ask.id, "1", "owner")?;
    let after = store
        .queue_get("demo", 30)?
        .ok_or_else(|| anyhow!("queue row missing"))?;
    assert_eq!((after.stage, after.round), (IssueStage::Queued, 2));
    Ok(())
}

#[test]
fn anvil_pr_prompt_posts_to_the_prs_api_with_the_issue() {
    let cfg = RepoConfig {
        provider: ProviderKind::Anvil,
        slug: "drover".into(),
        api_url: Some("http://127.0.0.1:7781/".into()),
        ..RepoConfig::default()
    };
    let howto = anvil_pr_howto(&cfg, "drover/issue-18", "Don't break \"quotes\"", 18);
    assert!(howto.contains("anvil prs create"), "{howto}");
    assert!(!howto.contains("anvil pr create"), "{howto}");
    assert!(
        howto.contains("curl -sS -X POST http://127.0.0.1:7781/api/v1/repos/drover/prs"),
        "{howto}"
    );
    assert!(howto.contains(r#""issue":18"#), "{howto}");
    assert!(howto.contains(r#""base_branch":"staging""#), "{howto}");
    assert!(howto.contains(r#""head_branch":"drover/issue-18""#), "{howto}");
    // The title's single quote is closed and reopened, so the shell sees one `-d` argument.
    assert!(howto.contains(r#"Don'\''t break \"quotes\""#), "{howto}");
}
