use crate::cloud::runs::{CloudRuns, LastTurn, NoLane};
use crate::db::{Store, StoreAccess};
use crate::model::cloud::run::{Outcome, Step};
use crate::shed::tests::test_spec;
use crate::shed::{has_paused_work, LaneRunner, ShedRunner, VM_LIMIT};
use crate::test_support::*;
use anyhow::{anyhow, Context, Result};
use drover_store::test_support::lend;
use serde_json::{json, Value};
use shed_client::fake::Server;
use shed_client::proto::{ErrorCode, EventKind, Method, RpcError};

const LANE: &str = "drv-plush-50-fix-0123456789abcdef";
const ID: &str = "0123456789abcdef";
const SENT: &str = "refs/drover/cloud/0123456789abcdef/upstream";

fn started() -> Result<(Server, ShedRunner)> {
    let server = cloud_server("cloud")?;
    let runner = ShedRunner::beside(&server);
    start(&runner).map_err(|why| anyhow!("{why:?}"))?;
    Ok((server, runner))
}

fn start(runner: &ShedRunner) -> Result<(), NoLane> {
    CloudRuns::start(runner, &test_spec(LANE), SENT).map(drop)
}

fn calls(server: &Server, method: Method) -> Vec<Value> {
    let seen = server.seen().into_iter();
    seen.filter(|(m, _)| *m == method).map(|(_, params)| params).collect()
}

#[test]
fn a_paused_repo_has_work_while_a_cloud_fix_is_open() -> Result<()> {
    let store = Store::open_memory()?;
    let mut run = lend(&store, "demo", 1)?;
    let work = |store: &Store, repo: &str| has_paused_work(StoreAccess::Direct(store), &[], repo);
    assert!(work(&store, "demo") && !work(&store, "other"));
    (run.step, run.outcome) = (Step::Decided, Some(Outcome::Published));
    store.end_cloud_run(&run, &[], "t")?;
    assert!(!work(&store, "demo"));
    Ok(())
}

#[test]
fn a_start_names_its_run_and_never_prompts() -> Result<()> {
    let (server, runner) = started()?;
    let asked = calls(&server, Method::Run);
    let run = asked.first().context("not asked")?;
    assert_eq!((&run["id"], &run["cloud"]["upstream"]), (&json!(ID), &json!(SENT)));
    assert_eq!(run["cloud"]["fallback_local"], json!(false));
    assert!(!run["replace"].as_bool().unwrap_or_default());
    assert_eq!(run["env"], json!({"DROVER_MANAGED_LANE": LANE}));
    assert_eq!(runner.list_lanes(None)?.len(), 1);
    assert_eq!(calls(&server, Method::Send).len(), 0);
    Ok(())
}

#[test]
fn a_start_without_a_lane_says_whether_there_may_be_one() -> Result<()> {
    let full = format!("cloud VM start failed: 3{VM_LIMIT}3");
    let still_up = "run x still has a cloud VM; try again once it is deleted";
    for (code, error, want) in [
        (ErrorCode::Internal, &*full, "Full"),
        (ErrorCode::NoAccount, "no such account", "Refused"),
        (ErrorCode::InvalidParams, "no such folder", "Refused"),
        (ErrorCode::Internal, "cloud VM start failed: it said no", "Refused"),
        (ErrorCode::Internal, still_up, "Silent"),
        (ErrorCode::Internal, "saving the lane", "Silent"),
        (ErrorCode::Io, "disk", "Silent"),
    ] {
        let server = cloud_server("cloud")?;
        server.fail(Method::Run, RpcError::new(code, error));
        let why = start(&ShedRunner::beside(&server)).err().context("started")?;
        assert!(format!("{why:?}").starts_with(want), "{error}: {why:?}");
    }
    let server = cloud_server("cloud")?;
    server.hang_up(Method::Run);
    assert!(matches!(start(&ShedRunner::beside(&server)), Err(NoLane::Silent(_))));

    let here = cloud_server("host")?;
    let runner = ShedRunner::beside(&here);
    assert!(matches!(start(&runner), Err(NoLane::Refused(_))));
    assert_eq!(runner.list_lanes(None)?.len(), 0, "a lane on this host does not stay");
    Ok(())
}

#[test]
fn a_lane_with_the_name_of_a_run_but_another_id_is_never_touched() -> Result<()> {
    let (server, runner) = started()?;
    let set = server.with(|w| w.terminal(LANE).map(|t| t.id = "someone-else".into()));
    set.map_err(|err| anyhow!("{err}"))?;
    assert!(matches!(start(&runner), Err(NoLane::Refused(_))));
    assert_eq!((runner.look(LANE)?, runner.stop(LANE)?), (None, None));
    assert_eq!(runner.last_turn(LANE)?, None);
    runner.remove(LANE)?;
    assert!(runner.prompt(LANE, "go").is_err());
    assert!(runner.send_lane(LANE, &crate::cloud::tests::cleared("go")).is_err());
    assert!(runner.close_lane(LANE).is_err() && runner.kill_lane(LANE).is_err());
    assert!(LaneRunner::stop_lane(&runner, LANE).is_err());
    for method in [Method::Send, Method::Kill, Method::Rm] {
        assert_eq!(calls(&server, method).len(), 0, "{method:?}");
    }
    let kept = server.with(|w| w.terminal(LANE).map(|t| t.live()));
    assert!(kept.is_ok_and(|live| live));
    Ok(())
}

#[test]
fn a_stop_keeps_the_lane_until_it_is_removed() -> Result<()> {
    let (server, runner) = started()?;
    runner.prompt(LANE, "go")?;
    let live = runner.look(LANE)?.context("gone")?;
    assert!(live.lane.is_live() && live.machine == "vm-1", "{live:?}");
    let ended = runner.stop(LANE)?.context("gone")?;
    assert!(!ended.lane.is_live(), "{ended:?}");
    let removed = calls(&server, Method::Rm).len();
    assert_eq!((removed, runner.list_lanes(None)?.len()), (0, 1));
    let last = runner.remove(LANE)?.context("gone")?;
    assert_eq!((last.machine.as_str(), runner.remove(LANE)?), ("vm-1", None));
    assert_eq!((runner.look(LANE)?, runner.stop(LANE)?), (None, None));
    server.fail(Method::Get, RpcError::new(ErrorCode::Io, "disk"));
    let silent = runner.look(LANE).is_err() && runner.stop(LANE).is_err();
    assert!(silent, "silence is not gone");
    Ok(())
}

#[test]
fn the_report_of_a_stop_says_how_the_machine_ended() -> Result<()> {
    let (server, runner) = started()?;
    let head = "a".repeat(40);
    let ended = json!({"machine": "vm-9", "deleted": true, "commit": head, "branch": "at", "unsaved_lost": false});
    server.handle(Method::Kill, move |world, _| {
        let mut term = json!(world.terminal(LANE)?);
        if let Some(cloud) = term.get_mut("cloud").and_then(Value::as_object_mut) {
            cloud.insert("ended".into(), ended.clone());
        }
        Ok(term)
    });
    let seen = runner.stop(LANE)?.context("gone")?;
    let end = seen.end.context("no end")?;
    let known = (end.head, end.landed, end.gone, &*seen.machine);
    assert_eq!(known, (Some("a".repeat(40)), true, true, "vm-9"));
    Ok(())
}

fn say(text: &str) -> Result<EventKind> {
    Ok(serde_json::from_value(json!({"event": "text", "text": text}))?)
}

fn call(id: &str) -> Result<EventKind> {
    let call = json!({"event": "tool_call", "id": id, "title": "run", "status": "completed"});
    Ok(serde_json::from_value(call)?)
}

#[test]
fn only_the_final_message_of_the_last_turn_counts() -> Result<()> {
    let ended = |text: &str| reply(text, "end_turn");
    let half = reply("half", "cancelled");
    let draft = say("draft")?;
    let parts = vec![
        draft.clone(),
        call("a")?,
        say("the ")?,
        say("end")?,
        ended("draftthe end"),
    ];
    let between = vec![call("a")?, say("the end")?, call("a")?, ended("the end")];
    for (events, finished, text) in [
        (vec![ended("first"), turn(), ended("last")], true, "last"),
        (vec![ended("first"), turn()], false, ""),
        (vec![ended("first"), turn(), half], false, "half"),
        (vec![ended(LIMIT_TEXT)], false, LIMIT_TEXT),
        (vec![draft, call("a")?, ended("draft")], true, ""),
        (parts, true, "the end"),
        (between, true, "the end"),
        (vec![call("a")?, ended("the end")], true, "the end"),
    ] {
        let (server, runner) = started()?;
        logs(&server, [vec![turn()], events.clone()].concat());
        let text = text.into();
        assert_eq!(runner.last_turn(LANE)?, Some(LastTurn { finished, text }), "{events:?}");
    }
    let (server, runner) = started()?;
    logs(&server, Vec::new());
    assert_eq!(runner.last_turn(LANE)?, Some(LastTurn::default()));
    server.fail(Method::Read, RpcError::new(ErrorCode::Io, "disk"));
    assert!(runner.last_turn(LANE).is_err());
    Ok(())
}
