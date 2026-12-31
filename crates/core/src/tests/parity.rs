use super::{acted, demo_service_with, finish, service_on};
use crate::config::{scrub_names, Config, ProviderKind, RepoConfig, PRIVATE_NAMES_ENV};
use crate::db::Store;
use crate::drive::{anvil_pr_howto, WorktreeManager};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::service::DroverService;
use crate::shed::{
    follow_lane_events, kick_reason, lane_mcp_servers, FakeLaneRunner, LaneRunner, ShedRunner, SpawnSpec,
};
use anyhow::{anyhow, Result};
use drover_lanes::test_support::{lane_spec, refused_prompt, AfterStart};
use serde_json::{json, Value};
use shed_client::fake::Server;
use shed_client::proto::{EventKind, Method, RunParams};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

struct RecordingWorktree {
    dir: crate::scratch::ScratchDir,
    check_env: Mutex<Vec<BTreeMap<String, String>>>,
}

impl WorktreeManager for RecordingWorktree {
    crate::folders!(self, _ => self.dir.to_path_buf());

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
fn private_names_env_joins_trimmed_names_and_wins_over_env() -> Result<()> {
    let mut cfg = private_repo();
    cfg.env.insert(PRIVATE_NAMES_ENV.into(), "stale".into());
    let env = cfg.lane_env()?;
    assert_eq!(
        env.get(PRIVATE_NAMES_ENV).map(String::as_str),
        Some("Acme Corp\nInitech")
    );
    assert_eq!(env.get("EXTRA").map(String::as_str), Some("1"));
    assert!(!RepoConfig::default().lane_env()?.contains_key(PRIVATE_NAMES_ENV));
    Ok(())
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
    let back: crate::config::Config = toml::from_str(&toml::to_string_pretty(&cfg)?)?;
    assert_eq!(back.repo("demo")?.private_names, repo.private_names);
    assert_eq!(back.repo("demo")?.env, repo.env);
    Ok(())
}

#[test]
fn a_repo_waits_while_its_names_file_cannot_be_used() -> Result<()> {
    let dir = crate::scratch::ScratchDir::new("private-file")?;
    let file = dir.join("names.txt");
    let worktrees = Arc::new(RecordingWorktree {
        dir,
        check_env: Mutex::default(),
    });
    let mut cfg = private_repo();
    cfg.private_names_files = vec![file.clone()];
    let (svc, host, lanes) = demo_service_with(cfg, worktrees.clone())?;
    let issue = crate::tests::queued(&svc, &host, "Widget", "body")?;
    let mode = |mode| std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(mode));
    let waits = |step: &str, wanted: &str| -> Result<()> {
        let before = svc.with_store_ro(|s| s.queue_get("demo", issue.number))??;
        svc.drive_now(Some("demo"), "test")?;
        let events = svc.recent_events(Some("demo"), 1)?;
        let told = events.first().map(|e| (e.kind.as_str(), e.data.to_string()));
        assert!(
            told.as_ref().is_some_and(|(kind, data)| *kind == "drive-error"
                && data.contains("names.txt")
                && data.contains(wanted)
                && !data.contains("Hooli")),
            "{step}: {told:?}"
        );
        let after = svc.with_store_ro(|s| s.queue_get("demo", issue.number))??;
        assert_eq!(json!(before), json!(after), "{step}: no try is used up");
        Ok(())
    };
    waits("before a lane", "No such file")?;
    assert!(lanes.with_state(|s| s.spawned.is_empty())?);

    std::fs::write(&file, "Hooli\n")?;
    mode(0o600)?;
    svc.drive_now(Some("demo"), "test")?;
    let lane = lanes.with_state(|s| s.spawned.first().cloned())?;
    let lane = lane.ok_or_else(|| anyhow!("no lane started"))?;
    let names = Some("Acme Corp\nInitech\nHooli");
    assert_eq!(lane.env.get(PRIVATE_NAMES_ENV).map(String::as_str), names);
    assert!(!lane.prompt.contains("Hooli"));

    host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    mode(0o644)?;
    waits("before a check", "chmod 600")?;
    let checked = || {
        worktrees
            .check_env
            .lock()
            .map_err(|_| anyhow!("poisoned"))
            .map(|e| e.clone())
    };
    assert_eq!(checked()?, []);
    mode(0o600)?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks failed"));
    assert!(checked()?
        .iter()
        .all(|e| e.get(PRIVATE_NAMES_ENV).map(String::as_str) == names));
    assert!(!serde_json::to_string(&svc.recent_events(Some("demo"), 100)?)?.contains("Hooli"));
    Ok(())
}

fn finish_review_lane(svc: &DroverService, lanes: &FakeLaneRunner, issue: u64, out: &str) -> Result<()> {
    let mut entry = svc
        .with_store_ro(|s| s.queue_get("demo", issue))??
        .ok_or_else(|| anyhow!("queue row missing"))?;
    entry.stage = IssueStage::Review;
    entry.lane = Some("drv-demo-1-review".into());
    svc.with_store_ro(|s| s.queue_upsert(&entry))??;
    lanes.spawn_lane(&SpawnSpec {
        issue,
        ..lane_spec("drv-demo-1-review", "review", "claude")
    })?;
    finish(lanes, "drv-demo-1-review", out)
}

fn mode(file: &std::path::Path, mode: u32) -> std::io::Result<()> {
    std::fs::set_permissions(file, std::os::unix::fs::PermissionsExt::from_mode(mode))
}

type Rig = (DroverService, FakeHost, Arc<FakeLaneRunner>);

fn with_names_file(tag: &str) -> Result<(PathBuf, Rig)> {
    let dir = crate::scratch::ScratchDir::new(tag)?;
    let file = dir.join("names.txt");
    std::fs::write(&file, "Hooli\n")?;
    mode(&file, 0o600)?;
    let mut cfg = private_repo();
    cfg.private_names_files = vec![file.clone()];
    let check_env = Mutex::default();
    let rig = demo_service_with(cfg, Arc::new(RecordingWorktree { dir, check_env }))?;
    Ok((file, rig))
}

#[test]
fn a_finished_lane_waits_when_the_names_file_breaks_while_its_drive_runs() -> Result<()> {
    let (file, (svc, host, lanes)) = with_names_file("private-lane-mid-drive")?;
    let issue = crate::tests::queued(&svc, &host, "Widget", "body")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-impl", "Hooli's API is missing, so there is no PR")?;
    let entry = || {
        let entry = svc.with_store_ro(|s| s.queue_get("demo", issue.number))??;
        entry.ok_or_else(|| anyhow!("queue row missing"))
    };
    let started = entry()?;
    let broken = file.clone();
    let next = lanes.clone();
    lanes.on_next_list(move || next.on_next_list(move || Ok(mode(&broken, 0o644)?)))?;
    svc.drive_now(Some("demo"), "test")?;
    let waiting = entry()?;
    assert_eq!(
        waiting.lane.as_deref(),
        Some("drv-demo-1-impl"),
        "it is still to be read"
    );
    assert_eq!(waiting.workflow.impl_attempts, started.workflow.impl_attempts);
    let told = serde_json::to_string(&svc.recent_events(Some("demo"), 100)?)?;
    assert!(told.contains("chmod 600") && !told.contains("lane-ended"), "{told}");

    mode(&file, 0o600)?;
    svc.drive_now(Some("demo"), "test")?;
    let told = serde_json::to_string(&svc.recent_events(Some("demo"), 100)?)?;
    assert!(told.contains("lane-ended") && !told.contains("Hooli"), "{told}");
    Ok(())
}

#[test]
fn a_review_waits_when_the_names_file_breaks_while_its_drive_runs() -> Result<()> {
    let (file, (svc, host, lanes)) = with_names_file("private-mid-drive")?;
    let issue = crate::tests::queued(&svc, &host, "Widget", "body")?;
    let pr = host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
    finish_review_lane(&svc, &lanes, issue.number, "Hooli's API is wrong here.\nVERDICT: FAIL")?;
    let entry = svc.with_store_ro(|s| s.queue_get("demo", issue.number))??;
    let mut entry = entry.ok_or_else(|| anyhow!("queue row missing"))?;
    (entry.pr_number, entry.head_sha) = (Some(pr.number), Some(pr.head_sha));
    svc.with_store_ro(|s| s.queue_upsert(&entry))??;
    let broken = file.clone();
    lanes.on_next_list(move || Ok(mode(&broken, 0o644)?))?;
    svc.drive_now(Some("demo"), "test")?;
    let told = serde_json::to_string(&svc.recent_events(Some("demo"), 100)?)?;
    assert!(told.contains("chmod 600") && !told.contains("review-verdict"), "{told}");
    assert!(!told.contains("Hooli"), "{told}");
    let entry = svc.with_store_ro(|s| s.queue_get("demo", issue.number))??;
    let entry = entry.ok_or_else(|| anyhow!("queue row missing"))?;
    assert_eq!(
        entry.lane.as_deref(),
        Some("drv-demo-1-review"),
        "its verdict is still to be read"
    );

    mode(&file, 0o600)?;
    svc.drive_now(Some("demo"), "test")?;
    let told = serde_json::to_string(&svc.recent_events(Some("demo"), 100)?)?;
    let comments = serde_json::to_string(&host.with_state(|s| s.comments.clone())?)?;
    assert!(
        told.contains("review-verdict") && comments.contains("***'s API"),
        "{told}{comments}"
    );
    Ok(())
}

#[test]
fn drive_injects_private_names_and_scrubs_stored_logs() -> Result<()> {
    let dir = crate::scratch::ScratchDir::new("private")?;
    let worktrees = Arc::new(RecordingWorktree {
        dir,
        check_env: Mutex::new(Vec::new()),
    });
    let (svc, host, lanes) = demo_service_with(private_repo(), worktrees.clone())?;
    let issue = crate::tests::queued(&svc, &host, "Widget", "body")?;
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
fn issue_148_a_failed_start_and_its_failed_cleanup_are_stored_without_private_names() -> Result<()> {
    let dir = crate::scratch::ScratchDir::new("unclosed")?;
    let check_env = Mutex::default();
    let host = FakeHost::new();
    host.create_issue("Widget", "body", &[])?;
    let mut cfg = Config::default();
    cfg.repo.insert("demo".into(), private_repo());
    let refused = &|| refused_prompt("no agent for Initech", "Acme Corp is busy");
    let lanes = Arc::new(AfterStart::new(FakeLaneRunner::new(), refused));
    let worktrees = Arc::new(RecordingWorktree { dir, check_env });
    let svc = service_on(cfg, Store::open_memory()?, lanes, worktrees, &host);
    svc.queue_add("demo", 1, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let events = svc.recent_events(Some("demo"), 100)?;
    for (kind, told) in [("lane-unclosed", "*** is busy"), ("drive-error", "no agent for ***")] {
        let stored = events.iter().find(|e| e.kind == kind);
        let stored = stored.map_or_else(String::new, |e| e.data.to_string());
        let clean = !stored.contains("Acme") && !stored.contains("Initech");
        assert!(clean && stored.contains(told), "{kind}: {stored}");
    }
    Ok(())
}

#[test]
fn lane_mcp_servers_copy_only_named_servers_in_acp_shape() -> Result<()> {
    let dir = crate::scratch::ScratchDir::new("mcp")?;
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
    assert_eq!(lane_mcp_servers(Path::new("/nonexistent"), &[])?, Vec::<Value>::new());
    let missing = lane_mcp_servers(&dir, &["nope".into()]).map_err(|e| e.to_string());
    assert!(missing.is_err_and(|e| e.contains("`nope`")));
    Ok(())
}

#[test]
fn shed_runner_passes_scoped_mcp_and_strict_config() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let servers = vec![json!({"name": "docs", "command": "npx", "args": [], "env": []})];
    for (agent, strict) in [("claude", true), ("codex", false)] {
        runner.spawn_lane(&SpawnSpec {
            env: BTreeMap::from([(PRIVATE_NAMES_ENV.to_string(), "Acme".to_string())]),
            mcp_servers: servers.clone(),
            ..lane_spec(&format!("drv-demo-1-{agent}"), "impl", agent)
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
    let runner = ShedRunner::beside(&server);
    runner.spawn_lane(&SpawnSpec {
        issue: 85,
        model: Some("gemini-4-neon".into()),
        effort: Some("high".into()),
        account: Some("work".into()),
        ..lane_spec("drv-demo-85-impl", "impl", "antigravity")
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
    let issue = crate::tests::queued(&svc, &host, "Widget", "")?;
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
    assert!(howto.contains(r#"Don'\''t break \"quotes\""#), "{howto}");
}
