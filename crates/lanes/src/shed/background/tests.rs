use super::*;
use crate::lockfile::wait_within;
use crate::shed::{is_reapable_terminal, LaneRunner, ShedRunner};
use crate::test_support::{drover_labels, logs, reply, seed_terminal, turn};
use anyhow::{anyhow, ensure, Context};
use serde_json::json;
use shed_client::fake::Server;
use shed_client::proto::EventKind;
use std::process::Stdio;

const ROOT: i32 = 100;
const ORPHAN: i32 = 700;
const WATCHER: &str = concat!(
    r#"/bin/sh -c exec 3<&0; "$@" & watcher=$!; (read -r _ <&3; kill 0) & stopper=$!; wait $watcher; "#,
    "kill $stopper sh /opt/homebrew/bin/git -c core.safecrlf=false fsmonitor--daemon run"
);
const WATCHER_GIT: &str = "/opt/homebrew/bin/git -c core.safecrlf=false fsmonitor--daemon run";
const WATCHER_NOTE: &str = r#"running: /bin/sh -c exec 3<&0; "$@" & watcher=$!; (read -r _ <&3; kil (41m)"#;
const TESTS: &str = "/bin/zsh -c source '/Users/me/snapshot.sh' && eval 'cargo nextest run'";
const TESTS_NOTE: &str = "running: /bin/zsh -c source '/Users/me/snapshot.sh' && eval 'cargo ne (3m)";
const JOB: &str = "/bin/zsh -c source '/Users/me/snapshot.sh' && eval 'cargo nextest run -p anvil-mcp'";
const BARE: &str = "cargo nextest run -p anvil-mcp";
const BARE_NOTE: &str = "running: cargo nextest run -p anvil-mcp (3m)";
const DOCS_NOTE: &str = "running: npm exec docs-mcp (3m)";

fn lane(role: &str, state: &str, ended: i64, note: &str, servers: &Value, pid: i32) -> Result<TerminalInfo> {
    Ok(serde_json::from_value(json!({
        "name": "drv-plush-50-fix",
        "id": "t1",
        "labels": {"owner": "drover", "repo": "plush", "issue": "50", "role": role},
        "cwd": "/tmp",
        "cmd": ["shed", "acp-bridge"],
        "keep": false,
        "flow": {"state": state, "since": 0, "row": ""},
        "pid": pid,
        "reported": {"state": "running", "note": note},
        "session": {"id": "s1", "turn_ended": ended, "mcp_servers": servers},
    }))?)
}

fn recent() -> i64 {
    crate::db::Store::now_ts() - 60
}

fn docs() -> Value {
    json!([{"command": "npx", "args": ["-y", "docs-mcp"]}, {"command": "drover", "args": ["mcp"]}])
}

fn table(rows: &[(i32, i32, &str)]) -> Processes {
    let agent = [
        (1, 0, "/sbin/launchd"),
        (ROOT, 1, "/opt/shed/bin/shed acp-bridge -- claude-agent-acp"),
        (101, ROOT, "/opt/agents/claude-agent-acp --effort high"),
        (102, 101, "/opt/agents/claude --output-format stream-json"),
        (900, 1, "/bin/zsh -c cargo build"),
    ];
    let rows = agent.iter().chain(rows).map(|&(pid, ppid, command)| Process {
        pid,
        ppid,
        pgid: if pid == ORPHAN { ROOT } else { pid },
        command: command.into(),
    });
    Processes(OnceCell::from(rows.collect::<Vec<_>>()))
}

#[test]
fn bug_290_build_lane_with_a_running_background_task_is_held_for_a_limited_time() -> Result<()> {
    let expired = crate::db::Store::now_ts() - LIMIT_SECS;
    let own = "running: cargo nextest run (3m)";
    for (role, note, life, ended, servers, held) in [
        ("fix", own, "running", recent(), json!([]), true),
        ("impl", own, "running", recent(), json!([]), true),
        ("fix", own, "running", recent(), docs(), true),
        ("fix", own, "running", expired, json!([]), false),
        ("fix", own, "done", recent(), json!([]), false),
        ("review", own, "running", recent(), json!([]), false),
        ("fix", DOCS_NOTE, "running", recent(), docs(), false),
    ] {
        let case = format!("{role} {note} {life} {ended} {servers}");
        let term = lane(role, life, ended, note, &servers, ROOT)?;
        let lane = ShedRunner::map_terminal_among(term, &table(&[]));
        assert_eq!((lane.is_live(), lane.background), (held, held), "{case}");
    }
    Ok(())
}

#[test]
fn bug_328_only_real_work_beside_the_file_watcher_holds_a_finished_lane() -> Result<()> {
    let watcher = [(200, 102, WATCHER), (201, 200, WATCHER_GIT), (202, 200, WATCHER)];
    let tests = [(300, 102, TESTS), (301, 300, "cargo nextest run")];
    let server = [(400, 102, "npm exec docs-mcp"), (401, 400, "node docs-mcp")];
    let job = [(300, 102, JOB), (301, 300, BARE)];
    let bare = [(300, 102, BARE)];
    let nested = [(300, 102, TESTS), (301, 300, WATCHER)];
    let own = [(500, 102, "/opt/agents/claude --helper")];
    let own_job = [(500, 102, "/opt/agents/claude --helper"), (501, 500, TESTS)];
    let orphan = [(ORPHAN, 1, "cargo nextest run")];
    let same_start = [(600, 102, &WATCHER[..90])];
    let none = [].as_slice();
    for (case, note, rows, held) in [
        ("only the watcher", WATCHER_NOTE, [&watcher[..], none], false),
        ("watcher named, tests run", WATCHER_NOTE, [&watcher, &tests], true),
        ("tests listed first", WATCHER_NOTE, [&tests, &watcher], true),
        ("tests named, watcher runs", TESTS_NOTE, [&watcher, &tests], true),
        ("only tests", TESTS_NOTE, [&tests, none], true),
        ("watcher and MCP server", WATCHER_NOTE, [&watcher, &server], false),
        ("MCP server named, watcher runs", DOCS_NOTE, [&watcher, &server], false),
        ("MCP server named, tests run", DOCS_NOTE, [&server, &tests], true),
        ("tests that start a watcher", WATCHER_NOTE, [&watcher, &nested], true),
        ("the agent's own process", WATCHER_NOTE, [&watcher, &own], false),
        ("work under that process", WATCHER_NOTE, [&watcher, &own_job], true),
        ("work without its parent", WATCHER_NOTE, [&watcher, &orphan], true),
        ("a command that starts alike", WATCHER_NOTE, [&same_start, none], true),
        ("unreadable process list", WATCHER_NOTE, [none, none], true),
        ("a job that mentions mcp", TESTS_NOTE, [&job, none], true),
        ("that job, watcher runs", TESTS_NOTE, [&watcher, &job], true),
        ("watcher named, that job runs", WATCHER_NOTE, [&watcher, &job], true),
        ("MCP server named, that job runs", DOCS_NOTE, [&server, &job], true),
        ("that job without a shell", BARE_NOTE, [&bare, none], true),
        ("that job, unreadable list", BARE_NOTE, [none, none], true),
    ] {
        let term = lane("fix", "running", recent(), note, &docs(), ROOT)?;
        let lane = ShedRunner::map_terminal_among(term, &table(&rows.concat()));
        assert_eq!((lane.is_live(), lane.background), (held, held), "{case}");
        assert_eq!(lane.state, if held { "running" } else { "done" }, "{case}");
    }
    Ok(())
}

fn listed(server: &Server, term: &TerminalInfo, events: Vec<EventKind>) -> Result<(String, bool)> {
    server.with(|w| {
        let seen = w.terminal("drv-plush-50-fix").map_err(|e| anyhow!("{e}"))?;
        (seen.flow, seen.labels) = (term.flow.clone(), term.labels.clone());
        (seen.reported, seen.session) = (term.reported.clone(), term.session.clone());
        anyhow::Ok(())
    })?;
    logs(server, events);
    let lanes = ShedRunner::beside(server).list_lanes(None)?;
    let lane = lanes.first().context("a lane")?;
    Ok((lane.state.clone(), lane.background))
}

#[test]
fn issue_506_what_a_finished_turn_left_counts_the_same_under_the_title_of_an_open_call() -> Result<()> {
    let server = Server::start()?;
    seed_terminal(&server, "drv-plush-50-fix", drover_labels())?;
    let expired = crate::db::Store::now_ts() - LIMIT_SECS;
    let child =
        |pid: i32, ppid: i32, command: &str| json!({"pid": pid, "ppid": ppid, "elapsed_s": 180, "command": command});
    let docs_mcp = json!([child(401, 400, "node docs-mcp"), child(400, 102, "npm exec docs-mcp")]);
    let tests = json!([child(301, 300, "cargo nextest run"), child(300, 102, TESTS)]);
    let none = json!([]);
    for (role, ended, children, state) in [
        ("review", recent(), &tests, "done"),
        ("review", recent(), &none, "done"),
        ("fix", recent(), &tests, "running"),
        ("fix", recent(), &none, "running"),
        ("fix", expired, &tests, "done"),
        ("fix", expired, &none, "done"),
        ("fix", recent(), &docs_mcp, "done"),
    ] {
        let mut term = lane(role, "running", ended, "Run the tests", &docs(), ROOT)?;
        let reported = term.reported.as_mut().context("a report")?;
        reported.children = serde_json::from_value(children.clone())?;
        let seen = listed(&server, &term, vec![turn(), reply("VERDICT: PASS", "end_turn")])?;
        assert_eq!(seen, (state.into(), state == "running"), "{role} {ended} {children}");
    }
    Ok(())
}

#[test]
fn issue_506_a_lane_that_went_on_after_its_turn_still_works() -> Result<()> {
    let server = Server::start()?;
    seed_terminal(&server, "drv-plush-50-fix", drover_labels())?;
    let call = |id: &str, status: &str| -> Result<EventKind> {
        let call = json!({"event": "tool_call", "id": id, "title": "Run", "status": status});
        Ok(serde_json::from_value(call)?)
    };
    let text: EventKind = serde_json::from_value(json!({"event": "text", "text": "more"}))?;
    let (one, two, end) = (
        call("c1", "pending")?,
        call("c2", "pending")?,
        reply("VERDICT: PASS", "end_turn"),
    );
    let term = lane("review", "running", recent(), "Run the tests", &json!([]), ROOT)?;
    for (events, state) in [
        (vec![turn(), one.clone(), end.clone()], "done"),
        (vec![turn(), one.clone(), end.clone(), one.clone()], "done"),
        (
            vec![end.clone(), call("from before these events", "completed")?],
            "done",
        ),
        (vec![end.clone(), call("from before these events", "failed")?], "done"),
        (vec![turn(), one.clone(), end.clone(), two], "running"),
        (vec![turn(), one.clone(), end.clone(), text], "running"),
        (vec![turn(), one, end.clone(), turn()], "running"),
        (Vec::new(), "running"),
    ] {
        let case = format!("{events:?}");
        assert_eq!(listed(&server, &term, events)?, (state.into(), false), "{case}");
    }
    let mut first = term.clone();
    first.session = None;
    assert_eq!(
        listed(&server, &first, vec![turn(), end])?.0,
        "running",
        "the first turn"
    );
    Ok(())
}

#[test]
fn issue_506_a_long_transcript_and_a_second_prompt_are_read_to_their_start() -> Result<()> {
    let server = Server::start()?;
    seed_terminal(&server, "drv-plush-50-fix", drover_labels())?;
    let term = lane("review", "running", recent(), "Run the tests", &json!([]), ROOT)?;
    let call = |status: &str| -> Result<EventKind> {
        let call = json!({"event": "tool_call", "id": "hangs", "title": "Run", "status": status});
        Ok(serde_json::from_value(call)?)
    };
    let text: EventKind = serde_json::from_value(json!({"event": "text", "text": "more"}))?;
    let (hangs, verdict, end) = (call("pending")?, vec![text; 60], reply("VERDICT: PASS", "end_turn"));
    let first = [vec![turn(), hangs.clone()], verdict.clone()].concat();
    let nudged = [first.clone(), vec![turn(), end.clone()]].concat();
    for (case, start, late, state) in [
        ("a late update", &first, vec![end.clone(), call("in_progress")?], "done"),
        (
            "many late updates",
            &first,
            [vec![end.clone()], vec![call("in_progress")?; 60]].concat(),
            "done",
        ),
        (
            "a call that is nowhere",
            &verdict,
            vec![end.clone(), hangs.clone()],
            "running",
        ),
        (
            "two prompts, one reply",
            &vec![turn(), turn(), hangs.clone()],
            vec![end.clone()],
            "running",
        ),
        (
            "two prompts, two replies",
            &vec![turn(), turn(), hangs],
            vec![end.clone(); 2],
            "done",
        ),
        ("a nudge after a long turn", &nudged, Vec::new(), "running"),
        ("both replies after a nudge", &nudged, vec![end], "done"),
    ] {
        let events = [start.clone(), late].concat();
        assert_eq!(listed(&server, &term, events)?.0, state, "{case}");
    }
    Ok(())
}

#[test]
fn an_mcp_server_is_matched_by_its_program_and_all_its_arguments() {
    for (program, args, command, matched) in [
        ("drover", "mcp", "/opt/bin/drover mcp", true),
        ("drover", "mcp", "node /opt/bin/drover mcp", true),
        ("/a b/drover", "mcp", "/a b/drover mcp", true),
        ("drover", "mcp", "cargo mcp", false),
        ("drover", "mcp", "cargo run -p drover mcp", false),
        ("drover", "mcp", "tail /opt/bin/drover mcp", false),
        ("drover", "mcp", "drover mcp --config x", false),
        ("drover", "mcp", "drover anvil-mcp", false),
        ("drover", "mcp", "/bin/sh -c /opt/bin/drover mcp", false),
        ("zsh", "", "/bin/zsh -c cargo build", false),
        ("docs-mcp", "", "/opt/bin/docs-mcp", true),
        ("", "mcp", " mcp", false),
        ("python3", "s.py", "/opt/MacOS/Python s.py", true),
        ("npx", "-y docs-mcp -p 3", "npm exec docs-mcp -p 3", true),
        ("npx", "-y docs-mcp", "node /opt/bin/npx -y docs-mcp", true),
        ("npx", "-y docs-mcp", "npm exec docs-mcp-build", false),
        ("npx", "-y", "npm exec ", false),
        ("uvx", "docs-mcp", "/opt/bin/uv tool uvx docs-mcp", true),
        ("uvx", "docs-mcp", "sh -c uv tool uvx docs-mcp", false),
    ] {
        let args: Vec<&str> = args.split_whitespace().collect();
        let server = json!({"command": program, "args": args});
        assert_eq!(starts_server(&server, command), matched, "{server}: {command}");
    }
}

#[test]
fn process_lines_keep_the_whole_command_and_skip_zombies() {
    let line = format!("  200   102   200 Ss   {WATCHER}");
    let parsed = Process::parse(&line).map(|p| (p.pid, p.ppid, p.pgid, p.command));
    assert_eq!(parsed, Some((200, 102, 200, WATCHER.to_string())));
    assert!(Process::parse("  201   102   200 Z+   (git)").is_none());
    assert!(Process::parse("garbage").is_none());
}

#[test]
fn bug_328_the_live_process_tree_tells_the_watcher_from_a_running_command() -> Result<()> {
    let watcher = r#"sh -c "cat; :" sh fsmonitor--daemon run"#;
    for (script, started, held) in [
        (format!("{watcher}; :"), &["cat"][..], false),
        (format!("sleep 60 & {watcher}; kill $!"), &["cat", "sleep 60"], true),
    ] {
        let mut shell = Command::new("sh");
        let mut root = shell.args(["-c", &script]).stdin(Stdio::piped()).spawn()?;
        let pid = i32::try_from(root.id())?;
        let ready = wait_within(Duration::from_secs(10), || {
            let table = Processes::default();
            let tree = table.tree(pid);
            let ready = started.iter().all(|command| tree.iter().any(|p| p.command == *command));
            anyhow::Ok(ready.then_some(table))
        });
        let term = lane("fix", "running", recent(), "running: sh -c cat; (1m)", &json!([]), pid)?;
        let seen =
            ready.map(|table| table.map(|table| ShedRunner::map_terminal_among(term.clone(), &table).background));
        let reaped = is_reapable_terminal(term);
        drop(root.stdin.take());
        root.wait()?;
        ensure!(seen? == Some(held), "{script}");
        assert_eq!(reaped, !held, "{script}");
    }
    Ok(())
}
