use super::Seen;
use crate::cloud::close::Closing;
use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::model::report::DriveReport;
use crate::model::IssueStage;
use crate::shed::tests::test_spec;
use crate::shed::{LaneRunner, ShedRunner};
use crate::test_support::*;
use anyhow::{Context, Result};
use drover_store::test_support::queue_entry;
use serde_json::{json, Value};
use shed_client::fake::Server;
use shed_client::proto::{AcpSession, ErrorCode, EventKind, Logged, Method, ReadResult, Reported, RpcError};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

const LANE: &str = "drv-demo-1-impl";
const PRIVATE: &str = "Acme\nCorp password=hunter2";
const SILENT: &str = "the turn ended with no response from the agent";

fn event(event: Value) -> Result<EventKind> {
    Ok(serde_json::from_value(event)?)
}

fn tool(id: &str, status: &str, kind: Option<&str>) -> Result<EventKind> {
    event(json!({"event": "tool_call", "id": id, "title": PRIVATE, "status": status, "kind": kind}))
}

fn text() -> Result<EventKind> {
    event(json!({"event": "text", "text": PRIVATE}))
}

fn set<T, E: std::fmt::Display>(done: std::result::Result<T, E>) -> Result<()> {
    done.map(drop).map_err(|e| anyhow::anyhow!("{e}"))
}

fn says(server: &Server, state: &str, note: &str) -> Result<()> {
    let report = Reported {
        state: state.into(),
        note: Some(note.into()),
        ..Reported::default()
    };
    set(server.with(|w| w.report(LANE, report).map(drop)))
}

fn exits(server: &Server, code: i32) -> Result<()> {
    set(server.with(|w| w.exit(LANE, code).map(drop)))
}

fn look(events: Vec<EventKind>, before: impl FnOnce(&Server) -> Result<()>) -> Result<Option<Seen>> {
    let server = cloud_server("cloud")?;
    let runner = ShedRunner::beside(&server);
    runner.spawn_cloud_lane(&test_spec(LANE), "refs/remotes/origin/staging")?;
    logs(&server, events);
    before(&server)?;
    let seen = runner.cloud_seen(LANE);
    let touched = server
        .seen()
        .iter()
        .any(|(method, _)| matches!(method, Method::Kill | Method::Rm));
    assert!(!touched, "it only looks");
    seen
}

fn seen(events: Vec<EventKind>, before: impl FnOnce(&Server) -> Result<()>) -> Result<Value> {
    Ok(serde_json::to_value(look(events, before)?.context("not cut off")?)?)
}

fn has(cut: &Value, fields: &Value) {
    for (at, value) in fields.as_object().into_iter().flatten() {
        assert_eq!(cut.get(at), Some(value), "{at}: {cut}");
    }
}

#[test]
fn each_way_to_be_cut_off_leaves_its_own_reason() -> Result<()> {
    let working = || -> Result<_> { Ok(vec![turn(), tool("a", "in_progress", Some("execute"))?]) };
    let ended = |text: &str, stop: &str| vec![turn(), reply(text, stop)];
    let limit = "the agent was at its usage limit";
    let dead = "the lane's process ended with exit code 137, and the transcript does not show the end of the last turn";
    let open = "the transcript does not show that the turn ended";
    has(
        &seen(working()?, |_| Ok(()))?,
        &json!({"why": open, "exit": null, "state": "running"}),
    );
    has(
        &seen(working()?, |s| exits(s, 137))?,
        &json!({"why": dead, "exit": 137}),
    );
    has(
        &seen(vec![turn()], |s| says(s, "error", "no response"))?,
        &json!({"why": SILENT}),
    );
    let limited = seen(ended("Done.", "end_turn"), |s| at_limit(s, LANE))?;
    has(&limited, &json!({"why": limit, "reported": "rate-limited"}));
    has(
        &seen(ended(LIMIT_TEXT, "end_turn"), |_| Ok(()))?,
        &json!({"why": limit}),
    );
    let refused = seen(ended("", "auth_error"), |_| Ok(()))?;
    has(&refused, &json!({"why": "the turn stopped early: auth_error"}));
    Ok(())
}

#[test]
fn a_finished_or_lost_lane_is_not_cut_off_and_an_unreadable_one_is_an_error() -> Result<()> {
    let ended = || vec![turn(), reply("Done.", "end_turn")];
    assert_eq!(look(ended(), |_| Ok(()))?, None);
    assert_eq!(
        look(vec![turn()], |s| {
            s.with(|w| w.terminals.remove(LANE));
            Ok(())
        })?,
        None
    );
    let broken = look(vec![turn()], |s| {
        s.fail(Method::Read, RpcError::new(ErrorCode::Io, "disk"));
        Ok(())
    });
    assert!(broken.is_err());
    Ok(())
}

#[test]
fn a_silent_agent_leaves_when_its_transcript_grew_and_that_no_call_was_open() -> Result<()> {
    let file = std::env::temp_dir().join(format!("drover-cut-{}.jsonl", std::process::id()));
    let grew = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    std::fs::File::create(&file)?.set_modified(grew)?;
    let events = vec![turn(), tool("a", "completed", Some("execute"))?, text()?];
    let found = seen(events, |server| {
        let kept = |id: &str, file: &Path| json!({"id": id, "agent": "x", "cwd": "/", "title": PRIVATE, "updated": 1, "turns": 1, "transcript": file});
        let sessions = json!([kept("other", Path::new("/")), kept("one", &file)]);
        server.answer(Method::SessionsLs, sessions);
        let session = AcpSession {
            id: "one".into(),
            ..AcpSession::default()
        };
        set(server.with(|w| w.terminal(LANE).map(|t| t.session = Some(session))))?;
        says(
            server,
            "error",
            "no response; cloud: vm had uncommitted changes, which are lost",
        )
    })?;
    std::fs::remove_file(&file)?;
    let untold = "not told by Shed";
    has(
        &found,
        &json!({
            "why": SILENT, "no_response": true, "open_calls": [], "transcript_grew": 1_700_000_000,
            "last_heard": untold, "commands": untold, "note": ["had uncommitted changes", "no response"],
        }),
    );
    Ok(())
}

#[test]
fn only_the_note_of_an_error_counts_and_only_as_known_phrases() -> Result<()> {
    let title = "Investigate no response from server";
    for (state, note, kept) in [
        ("running", title, json!([])),
        ("error", title, json!(["no response"])),
        (
            "error",
            "acp: write: Broken pipe; the VM Timed Out",
            json!(["broken pipe", "timed out"]),
        ),
        ("error", PRIVATE, json!(["unknown"])),
        ("error", " ", json!([])),
    ] {
        let found = seen(vec![turn()], |s| says(s, state, note))?;
        has(
            &found,
            &json!({"note": kept, "no_response": false, "transcript_grew": null}),
        );
    }
    Ok(())
}

#[test]
fn open_calls_are_those_of_the_last_turn_that_never_ended() -> Result<()> {
    let events = vec![
        turn(),
        tool("old", "pending", Some("fetch"))?,
        turn(),
        tool("a", "pending", Some("execute"))?,
        tool("b", "pending", Some("read"))?,
        tool("b", "completed", None)?,
        tool("b", "pending", None)?,
        tool("a", "in_progress", None)?,
    ];
    let found = seen(events, |_| Ok(()))?;
    has(
        &found,
        &json!({"open_calls": ["execute"], "last": ["fetch pending", "read completed", "execute in_progress"]}),
    );
    Ok(())
}

#[test]
fn calls_without_an_id_are_not_taken_for_one_call() -> Result<()> {
    let events = vec![
        turn(),
        tool("", "pending", Some("execute"))?,
        tool("", "completed", Some("read"))?,
    ];
    has(&seen(events, |_| Ok(()))?, &json!({"open_calls": ["execute"]}));
    Ok(())
}

#[test]
fn the_last_steps_show_where_each_call_ended() -> Result<()> {
    let mut events = vec![turn(), tool("slow", "pending", Some("execute"))?];
    for at in 0..20 {
        events.push(tool(&at.to_string(), "completed", Some("read"))?);
    }
    events.extend([
        tool("slow", "failed", None)?,
        text()?,
        text()?,
        tool("new", "pending", Some("edit"))?,
    ]);
    let mut shown = vec!["read completed"; 9];
    shown.extend(["execute failed", "said", "edit pending"]);
    has(&seen(events, |_| Ok(()))?, &json!({"last": shown}));

    let twice = vec![
        turn(),
        tool("1", "pending", Some("search"))?,
        tool("1", "completed", None)?,
        reply("", "cancelled"),
        turn(),
        tool("1", "pending", Some("fetch"))?,
        tool("", "pending", Some("think"))?,
        tool("", "failed", Some("think"))?,
    ];
    let shown = [
        "search completed",
        "turn ended cancelled",
        "fetch pending",
        "think pending",
        "think failed",
    ];
    has(&seen(twice, |_| Ok(()))?, &json!({"last": shown}));
    Ok(())
}

#[test]
fn a_call_that_ended_before_the_last_steps_is_not_shown_as_pending() -> Result<()> {
    let ends_late = |others: usize| -> Result<Value> {
        let mut events = vec![
            turn(),
            tool("late", "pending", Some("fetch"))?,
            turn(),
            tool("late", "in_progress", Some("execute"))?,
            tool("late", "completed", None)?,
        ];
        for at in 0..others {
            events.push(tool(&at.to_string(), "completed", Some("read"))?);
        }
        events.push(tool("late", "pending", None)?);
        seen(events, |_| Ok(()))
    };
    for others in [10, 11, 12, 30] {
        let mut shown = vec!["read completed"; others.min(11)];
        shown.push("execute completed");
        if others == 10 {
            shown.insert(0, "fetch pending");
        }
        has(&ends_late(others)?, &json!({"open_calls": [], "last": shown}));
    }

    let mut other_turn = vec![turn(), tool("same", "completed", Some("edit"))?, turn()];
    for at in 0..11 {
        other_turn.push(tool(&at.to_string(), "completed", Some("read"))?);
    }
    other_turn.push(tool("same", "pending", Some("execute"))?);
    let mut shown = vec!["read completed"; 11];
    shown.push("execute pending");
    has(
        &seen(other_turn, |_| Ok(()))?,
        &json!({"open_calls": ["execute"], "last": shown}),
    );
    Ok(())
}

#[test]
fn no_text_of_the_agent_or_of_shed_is_kept() -> Result<()> {
    let events = vec![
        turn(),
        text()?,
        tool(PRIVATE, PRIVATE, Some(PRIVATE))?,
        tool("open", "in_progress", Some(PRIVATE))?,
        reply(PRIVATE, PRIVATE),
    ];
    let found = seen(events, |s| says(s, PRIVATE, PRIVATE))?;
    let all = found.to_string().to_lowercase();
    for hidden in ["acme", "corp", "password", "hunter2"] {
        assert!(!all.contains(hidden), "{hidden}: {all}");
    }
    let last = ["said", "unknown unknown", "unknown in_progress", "turn ended unknown"];
    has(
        &found,
        &json!({"why": "the turn stopped early: unknown", "reported": "unknown", "open_calls": ["unknown"], "last": last}),
    );
    Ok(())
}

struct Close {
    lane_gone: bool,
    said: String,
    seen: Vec<Value>,
}

fn close(
    events: Vec<EventKind>,
    paused: bool,
    store: &Mutex<Store>,
    before: impl FnOnce(&Server) -> Result<()>,
) -> Result<Close> {
    let server = cloud_server("cloud")?;
    let runner = ShedRunner::beside(&server);
    runner.spawn_cloud_lane(&test_spec(LANE), "refs/remotes/origin/staging")?;
    logs(&server, events);
    close_listed(&server, &runner, paused, store, before)
}

fn close_listed(
    server: &Server,
    runner: &ShedRunner,
    paused: bool,
    store: &Mutex<Store>,
    before: impl FnOnce(&Server) -> Result<()>,
) -> Result<Close> {
    let lane = runner.list_lanes(None)?.pop().context("no lane")?;
    before(server)?;
    let cfg = RepoConfig {
        paused,
        ..RepoConfig::default()
    };
    let closing = Closing {
        repo_name: "plush",
        cfg: &cfg,
        store: StoreAccess::Locked(store),
        lanes: runner,
        actor: "test",
    };
    let mut entry = queue_entry("plush", 50, 1, IssueStage::Impl);
    let mut report = DriveReport::default();
    closing.close(&mut entry, &lane, true, &mut report)?;
    let store = store.lock().unwrap_or_else(PoisonError::into_inner);
    let kept = store.list_events(None, None, &["cloud-lane-seen".into()], 9)?;
    Ok(Close {
        lane_gone: server.with(|w| !w.terminals.contains_key(LANE)),
        said: report.actions.join("\n"),
        seen: kept.into_iter().map(|event| event.data).collect(),
    })
}

fn deaf(server: &Server) {
    server.fail(Method::Get, RpcError::new(ErrorCode::Io, "disk"));
}

#[test]
fn an_event_that_can_not_be_saved_does_not_hold_up_closing() -> Result<()> {
    let store = Mutex::new(Store::open_memory()?);
    let broken = std::thread::scope(|threads| {
        let holds = threads.spawn(|| {
            let _held = store.lock();
            panic!("every write fails from now on");
        });
        holds.join().is_err()
    });
    let closed = close(vec![turn()], false, &store, |s| exits(s, 137))?;
    assert!(broken && closed.lane_gone && closed.seen.is_empty());
    let told = "the end of the last turn (the event was not saved)";
    assert!(closed.said.contains(told), "{}", closed.said);
    Ok(())
}

#[test]
fn a_look_that_failed_leaves_an_event_that_says_no_more_than_that() -> Result<()> {
    let ended = || vec![turn(), reply("Done.", "end_turn")];
    for (events, note) in [
        (vec![turn()], None),
        (ended(), None),
        (ended(), Some(NOT_COPIED)),
        (ended(), Some(KEPT)),
    ] {
        let store = Mutex::new(Store::open_memory()?);
        let closed = close(events, false, &store, |server| {
            if let Some(note) = note {
                say(&said(server), note, u64::try_from(Store::now_ts())?);
            }
            deaf(server);
            Ok(())
        })?;
        assert_eq!(closed.seen.len(), 1, "{note:?}: {}", closed.said);
        let why = "Drover could not look at it";
        has(
            closed.seen.first().context("no event")?,
            &json!({"why": why, "seen": null}),
        );
    }
    Ok(())
}

#[test]
fn a_lane_of_a_paused_repo_that_works_again_leaves_no_event() -> Result<()> {
    let store = Mutex::new(Store::open_memory()?);
    let kept = close(vec![turn()], true, &store, |_| Ok(()))?;
    assert!(!kept.lane_gone && kept.seen.is_empty(), "{}", kept.said);
    Ok(())
}

#[test]
fn a_lane_on_this_host_leaves_no_event() -> Result<()> {
    let store = Mutex::new(Store::open_memory()?);
    let server = cloud_server("cloud")?;
    let runner = ShedRunner::beside(&server);
    runner.spawn_lane(&test_spec(LANE))?;
    logs(&server, vec![turn()]);
    let kept = close_listed(&server, &runner, false, &store, |s| exits(s, 137))?;
    assert!(kept.lane_gone && kept.seen.is_empty(), "{}", kept.said);
    Ok(())
}

fn grows(server: &Server, first: usize) {
    let shown = AtomicUsize::new(first);
    server.handle(Method::Read, move |_, _| {
        let shown = shown.fetch_add(1, Ordering::Relaxed);
        let logged = [turn(), reply("Done.", "end_turn"), turn()]
            .into_iter()
            .zip(1..)
            .take(shown);
        Ok(json!(ReadResult {
            events: logged.map(|(kind, seq)| Logged { seq, kind }).collect(),
            ..ReadResult::default()
        }))
    });
}

#[test]
fn the_event_holds_what_drover_saw_whatever_the_lane_does_next() -> Result<()> {
    let open = "the transcript does not show that the turn ended";
    let store = Mutex::new(Store::open_memory()?);
    let finishes = close(Vec::new(), false, &store, |s| {
        grows(s, 1);
        Ok(())
    })?;
    assert!(finishes.lane_gone && finishes.seen.len() == 1, "{}", finishes.said);
    has(finishes.seen.first().context("no event")?, &json!({"why": open}));

    let store = Mutex::new(Store::open_memory()?);
    let starts_again = close(Vec::new(), false, &store, |s| {
        grows(s, 2);
        Ok(())
    })?;
    assert!(
        starts_again.lane_gone && starts_again.seen.is_empty(),
        "its turn had ended: {}",
        starts_again.said
    );

    let store = Mutex::new(Store::open_memory()?);
    let vanishes = close(vec![turn()], false, &store, |s| {
        s.fail(Method::Kill, RpcError::new(ErrorCode::NoSuchTerminal, LANE));
        exits(s, 137)
    })?;
    assert_eq!(vanishes.seen.len(), 1, "{}", vanishes.said);
    let exit = vanishes.seen.first().and_then(|event| event.pointer("/seen/exit"));
    assert_eq!(exit, Some(&json!(137)));
    Ok(())
}

#[test]
fn a_shed_that_does_not_answer_the_look_is_not_waited_for() -> Result<()> {
    let server = cloud_server("cloud")?;
    let runner = ShedRunner::beside(&server);
    runner.spawn_cloud_lane(&test_spec(LANE), "refs/remotes/origin/staging")?;
    server.hold(Method::SessionsLs, None);
    logs(&server, vec![turn()]);
    let session = AcpSession {
        id: "one".into(),
        ..AcpSession::default()
    };
    set(server.with(|w| w.terminal(LANE).map(|t| t.session = Some(session))))?;
    let looked = super::look(runner.client(), LANE, Duration::from_millis(200));
    server.release(Method::SessionsLs, None);
    assert!(looked.is_err_and(|err| err.to_string().contains("in time")));
    Ok(())
}
