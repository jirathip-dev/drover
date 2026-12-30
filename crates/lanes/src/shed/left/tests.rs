use super::*;
use crate::test_support::{drover_labels, flow, lane_spec, seed_terminal};
use anyhow::anyhow;
use shed_client::fake::Server;
use shed_client::proto::flow::Life;
use shed_client::proto::{Method, RpcError};
use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};

const LANE: &str = "drv-demo-7-impl";
const TREE: &str = "sh -c 'echo $$; read line' top-secret <&3 & exec 3<&-; read line";

fn command() -> Result<(Child, String)> {
    let mut root = Command::new("/bin/sh");
    root.args(["-c", &format!("exec 3<&0; {TREE}")]);
    let mut root = root.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut below = String::new();
    let said = root.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
    BufReader::new(said).read_line(&mut below)?;
    Ok((root, below.trim().to_owned()))
}

fn lane_with_a_command(server: &Server, agent: Option<&str>) -> Result<(Child, String)> {
    let (root, below) = command()?;
    seed_terminal(server, LANE, drover_labels())?;
    server
        .with(|w| {
            w.terminal(LANE).map(|t| {
                t.pid = i32::try_from(root.id()).ok();
                t.acp = agent.map(Into::into);
            })
        })
        .map_err(|e| anyhow!("{e}"))?;
    Ok((root, below))
}

#[test]
fn issue_488_a_stop_or_kill_names_what_still_runs_without_its_arguments() -> Result<()> {
    for (kill, agent) in [(true, None), (false, None), (false, Some("claude-acp"))] {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let (mut root, below) = lane_with_a_command(&server, agent)?;
        let left = if kill {
            runner.kill_lane(LANE)?.left
        } else {
            runner.stop_lane(LANE)?
        };
        drop(root.stdin.take());
        root.wait()?;
        let running = left.running.join(", ");
        assert!(running.contains(&format!("({below})")), "{running}");
        assert!(!running.contains("top-secret") && !running.contains(&root.id().to_string()));
        assert_eq!(left.folder_until, None);
    }
    Ok(())
}

#[test]
fn what_cannot_be_read_is_said_and_a_later_process_with_the_same_number_is_not_named() -> Result<()> {
    let own = i32::try_from(std::process::id())?;
    let mut me = read(&[own])?;
    assert_eq!(Below(Some(me.clone())).still_running().len(), 1);
    for process in &mut me {
        process.began = "Thu Jan 1 00:00:00 1970".into();
    }
    assert_eq!(Below(Some(me)).still_running().len(), 0);
    assert_eq!(Below(None).still_running(), [UNKNOWN]);
    Ok(())
}

#[test]
fn the_event_masks_names_and_a_lane_that_left_nothing_has_none() -> Result<()> {
    let store = std::sync::Mutex::new(crate::db::Store::open_memory()?);
    let cfg = RepoConfig {
        private_names: vec!["hooli".into()],
        ..RepoConfig::default()
    };
    let left = Left {
        folder_until: Some(7),
        running: vec!["hooli-sync (12)".into()],
    };
    for left in [&left, &Left::default()] {
        left.record(StoreAccess::Locked(&store), ("demo", Some(&cfg)), Some(7), LANE, "test");
    }
    let events = StoreAccess::Locked(&store).with(|s| s.list_events(Some("demo"), Some(7), &[], 9))?;
    let data: Vec<String> = events.iter().map(|e| format!("{} {}", e.kind, e.data)).collect();
    assert_eq!(data.len(), 1);
    assert!(data
        .iter()
        .all(|e| e.starts_with("lane-closed") && !e.contains("hooli") && e.contains("(12)")));

    let left = Left {
        running: vec!["hooli-sync (old) (12)".into(), UNKNOWN.into()],
        ..left
    };
    left.record(StoreAccess::Locked(&store), ("gone", None), None, LANE, "test");
    let events = StoreAccess::Locked(&store).with(|s| s.list_events(Some("gone"), None, &[], 9))?;
    let running: Vec<_> = events.iter().map(|e| &e.data["still_running"]).collect();
    assert_eq!(
        running,
        [&json!(["a process (12)", UNKNOWN])],
        "no settings, so no names to mask"
    );
    Ok(())
}

#[test]
fn issue_488_a_start_records_what_the_lanes_it_closed_left() -> Result<()> {
    for stale in [true, false] {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        let store = std::sync::Mutex::new(crate::db::Store::open_memory()?);
        let store = StoreAccess::Locked(&store);
        let (mut root, below) = command()?;
        let pid = i32::try_from(root.id())?;
        let spec = lane_spec(LANE, "impl", "claude");
        if stale {
            runner.spawn_lane(&spec)?;
            let sleeps = server.with(|w| {
                w.terminal(LANE)
                    .map(|t| (t.pid, t.flow) = (Some(pid), flow(Life::Asleep)))
            });
            sleeps.map_err(|e| anyhow!("{e}"))?;
        } else {
            server.handle(Method::Send, move |w, _| {
                w.terminal(LANE)?.pid = Some(pid);
                Err(RpcError::new(ErrorCode::Internal, "agent did not start"))
            });
        }
        let cfg = RepoConfig::default();
        let started = spawn_recorded(&runner, store, ("demo", Some(&cfg)), Some(7), (&spec, None), "test");
        drop(root.stdin.take());
        root.wait()?;
        assert_eq!(started.is_ok(), stale);
        let events = store.with(|s| s.list_events(Some("demo"), None, &[], 9))?;
        assert_eq!(events.len(), 1, "{events:?}");
        for event in events {
            assert_eq!((event.kind.as_str(), event.issue), ("lane-closed", Some(7)));
            assert_eq!(event.data["lane"], json!(LANE));
            assert!(event.data["temp_folder_until"].is_i64(), "{}", event.data);
            let running = event.data["still_running"].to_string();
            assert!(running.contains(&format!("({below})")) && !running.contains("top-secret"));
        }
    }
    Ok(())
}
