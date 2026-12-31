use super::leaves::Trees;
use super::rig::{at, Rig};
use crate::cloud::runs::NoLane;
use crate::cloud::FULL_WAIT;
use crate::drive::lookup::tests::{claim, tells};
use crate::drive::slot::Slot;
use crate::heavy::HEAVY_WAIT;
use crate::lockfile::wait_within;
use crate::model::cloud::run::{CloudEnd, Step};
use crate::model::LaneInfo;
use crate::process::Stopped;
use crate::shed::LaneRunner;
use anyhow::{Context, Result};
use drover_checks::test_support::git;
use drover_store::test_support::{owner_stops_at, stop_before};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn a_start_that_fails_before_the_prompt_costs_no_round_and_runs_here(
    case: &str,
    asked: usize,
    busy: bool,
) -> Result<()> {
    let said = "cloud VM start failed: SecretClient; vm-7 still needs deletion: timed out";
    let mut rig = Rig::new(&format!("start-{case}-{busy}"), "checks")?;
    rig.busy = busy;
    match case {
        "refused" => rig.no_lane(Some(NoLane::Refused(said.into())))?,
        "prompt" => rig.failed("checks", "SecretClient sees an error")?,
        _ => {
            rig.checkout()?;
            std::fs::remove_file(rig.wt.join(".git"))?;
        }
    }
    if busy {
        rig.tick("could not go to a cloud VM, waiting to run here")?;
        rig.drive()?;
        let (held, here) = (rig.entry()?, Some(rig.published()?));
        assert_eq!((held.round, held.waiting.as_deref()), (0, Some(HEAVY_WAIT)), "{case}");
        assert_eq!(held.workflow.fixes_here, here, "{case}");
        rig.busy = false;
    }
    rig.drive()?;
    assert_eq!(rig.ran()?.first(), Some(&false), "{case} busy={busy}");
    let here = rig.entry()?.workflow.fixes_here;
    assert_eq!((rig.asked()?, here), (asked, None), "{case}");
    let told = rig.event("cloud-fallback")?.data;
    assert!(!told.to_string().contains("SecretClient"), "{told}");
    let machine = (case == "refused").then_some("vm-7");
    assert_eq!(told["machine"].as_str(), machine, "{told}");
    let refs = ["for-each-ref", "refs/heads/drover-cloud", "refs/drover/cloud"];
    assert_eq!(git(&rig.clone, &refs)?, "", "{case}");
    if case == "refused" && !busy {
        rig.no_lane(None)?;
        rig.goes_on(true)?;
    }
    Ok(())
}

fn an_unclear_start_is_never_asked_again_and_ends(case: &str) -> Result<()> {
    let mut rig = Rig::new(&format!("unclear-{}", case.replace(' ', "-")), "checks")?;
    rig.checkout()?;
    rig.no_lane(Some(NoLane::Silent("timed out".into())))?;
    rig.tick("Shed does not say whether cloud lane")?;
    rig.no_lane(None)?;
    let run = rig.run()?;
    match case {
        "author" => drop(git(&rig.clone, &["config", "user.name", "SecretClient"])?),
        "turned off" => rig.may.fixes = false,
        "conflict" => rig.mergeable(false)?,
        "edits" => std::fs::write(rig.wt.join("file"), "half")?,
        "claimed" => claim(&rig.store)?,
        _ => {}
    }
    for _ in 0..2 {
        rig.drive()?;
        assert_eq!((rig.asked()?, rig.is_out()?, rig.ran()?), (1, true, vec![]), "{case}");
        assert_eq!(rig.clouds()?, (0, 0));
    }
    assert!(rig.store.may_leave_queue("demo", 1).is_err() && run.folder.exists());
    assert_eq!(rig.run()?.ask, run.ask, "a restart does not move the deadline");
    rig.time_is_over()?;
    rig.vms.with_state(|s| s.runs.fail_look = true)?;
    rig.drive()?;
    assert!(rig.is_out()?, "{case}: only an answer ends it");
    rig.vms.with_state(|s| s.runs.fail_look = false)?;
    rig.drive()?;
    assert_eq!((rig.asked()?, rig.is_out()?), (1, false), "{case}");
    assert!(!run.folder.exists(), "{case}");
    let told = rig.event("cloud-fallback")?.data["reason"].to_string();
    assert!(told.contains("nothing told in time"), "{told}");
    if matches!(case, "claimed" | "edits") {
        assert_eq!((rig.ran()?, rig.entry()?.round), (vec![], 0), "{case}");
        let edits = std::fs::read_to_string(rig.wt.join("file"))?;
        assert_eq!(edits, if case == "edits" { "half" } else { "ours" });
    } else if case != "conflict" {
        assert_eq!((rig.ran()?, rig.entry()?.round), (vec![false], 1), "{case}");
    }
    Ok(())
}

fn a_lane_that_came_up_without_an_answer_is_removed_and_its_folder_stays_while_copies_may_come(
    pending: bool,
    removed: bool,
) -> Result<()> {
    let rig = Rig::new(&format!("late-{pending}-{removed}"), "checks")?;
    rig.vms
        .with_state(|s| (s.runs.lost_answer, s.runs.fail_remove) = (true, !removed))?;
    rig.shed_says(CloudEnd {
        gone: !pending,
        ..CloudEnd::default()
    })?;
    rig.drive()?;
    let folder = rig.sent()?.cwd;
    if !removed {
        let why = rig.entry()?.waiting.context("no reason")?;
        assert!(why.contains("has not removed cloud lane"), "{why}");
        rig.vms.with_state(|s| s.lanes.clear())?;
    }
    rig.drive()?;
    assert_eq!((rig.is_out()?, rig.ran()?), (false, vec![false]));
    assert_eq!(folder.exists(), pending);
    let kept = rig.store.events_of_kinds("demo", &["cloud-fix-kept"])?;
    let up = rig.store.events_of_kinds("demo", &["cloud-machine-up"])?;
    assert_eq!((kept.len(), up.len()), (usize::from(pending), usize::from(pending)));
    assert_eq!(rig.clouds()?, (0, 0));
    Ok(())
}

#[test]
fn a_lane_that_comes_up_after_drover_gave_up_its_start_is_closed_and_told_once() -> Result<()> {
    let rig = Rig::new("very-late", "checks")?;
    rig.no_lane(Some(NoLane::Silent("timed out".into())))?;
    rig.tick("Shed does not say whether cloud lane")?;
    rig.time_is_over()?;
    rig.tick("spawned fix round 1 (checks failed)")?;
    let shown = rig.vms.spawn_lane(&rig.sent()?)?;
    let (late, cloud) = (shown.name.clone(), true);
    rig.vms
        .with_state(|s| s.lanes.insert(late.clone(), LaneInfo { cloud, ..shown }))?;
    rig.tick("which came up after Drover gave up its start")?;
    rig.drive()?;
    assert_eq!((rig.clouds()?, rig.ran()?), ((0, 0), vec![false]));
    assert_eq!(rig.event("cloud-late-closed")?.data["lane"].as_str(), Some(&*late));
    Ok(())
}

#[test]
fn a_start_that_the_owner_stops_while_shed_makes_the_machine_gets_no_prompt() -> Result<()> {
    let rig = Rig::new("stopped-start", "checks")?;
    rig.vms
        .with_state(|s| s.runs.stopped_in = Some(rig.tmp.join("drover.db")))?;
    rig.drive()?;
    assert_eq!((rig.clouds()?, rig.ran()?), ((0, 0), vec![]));
    assert_eq!((rig.is_out()?, rig.entry()?.round), (false, 0));
    rig.drive()?;
    assert_eq!((rig.is_out()?, rig.asked()?), (false, 1));
    Ok(())
}

#[test]
fn a_stop_that_is_saved_with_the_request_keeps_shed_from_being_asked() -> Result<()> {
    let rig = Rig::new("stopped-request", "checks")?;
    owner_stops_at(&rig.store, Some(&at(Step::Asked)))?;
    rig.tick("spawned fix round 1 (checks failed)")?;
    assert_eq!((rig.asked()?, rig.ran()?, rig.is_out()?), (0, vec![false], false));
    let told = rig.event("cloud-fallback")?.data["reason"].to_string();
    assert!(told.contains("the owner stopped it"), "{told}");
    Ok(())
}

#[test]
fn a_prompt_that_failed_may_have_arrived_so_the_result_is_unknown() -> Result<()> {
    let rig = Rig::new("prompt", "checks")?;
    rig.vms.with_state(|s| s.runs.fail_prompt = true)?;
    tells(&rig.drive()?, &["sending the prompt failed", "spawned fix round 1"]);
    assert!(rig.is_out()? && rig.ran()? == [true]);
    rig.tick("spawned fix round 1 (checks failed)")?;
    assert_eq!(rig.ran()?, [true, false]);
    let why = rig.event("cloud-fix-ended")?.data["reason"].to_string();
    assert!(why.contains("sending the prompt failed"), "{why}");
    rig.goes_on(false)
}

#[test]
fn a_wait_for_a_machine_and_its_record_are_saved_as_one_and_a_small_fix_may_pass_it() -> Result<()> {
    let mut rig = Rig::new("two-wait", "checks")?;
    let mut next = rig.second_pr()?;
    rig.busy = true;
    rig.vms.with_state(|s| s.cloud_max = Some(0))?;

    stop_before(&rig.store, Some(("events", "NEW.kind = 'cloud-full'")))?;
    assert!(rig.drive().is_err());
    assert_ne!(rig.entry()?.waiting.as_deref(), Some(FULL_WAIT));
    stop_before(&rig.store, None)?;
    for _ in 0..2 {
        rig.drive()?;
        assert_eq!(rig.store.events_of_kinds("demo", &["cloud-full"])?.len(), 2);
        next = rig.store.queue_get("demo", next.issue)?.context("no entry")?;
        let why = Some(FULL_WAIT.to_string());
        assert_eq!([rig.entry()?.waiting, next.waiting.clone()], [why.clone(), why]);
    }

    rig.busy = false;
    rig.change(|e| e.round = 5)?;
    next.workflow.fixes_here.clone_from(&next.head_sha);
    rig.store.queue_upsert(&next)?;
    rig.drive()?;
    let (passed, why) = (rig.entry()?, Some(FULL_WAIT.to_string()));
    assert_eq!((passed.workflow.heavy_bypasses, passed.waiting), (1, why));
    Ok(())
}

fn a_shed_that_starts_no_machine_is_asked_once_in_a_drive_whatever_waits(case: &str) -> Result<()> {
    let mut rig = Rig::new(&format!("outage-{case}"), "checks")?;
    let next = rig.second_pr()?.issue;
    rig.busy = case.ends_with("busy");
    let why = "cloud VM start failed: no answer".to_string();
    match case {
        "silent-busy" => rig.no_lane(Some(NoLane::Silent(why)))?,
        "private" => rig.failed("checks", "SecretClient sees an error")?,
        _ => rig.no_lane(Some(NoLane::Refused(why)))?,
    }
    rig.drive()?;
    let second = rig.store.queue_get("demo", next)?.context("no entry")?;
    assert_eq!((rig.asked()?, second.workflow.fixes_here), (1, None), "{case}");
    if case != "private" {
        assert_eq!(second.waiting.as_deref(), Some(HEAVY_WAIT), "{case}");
        rig.no_lane(None)?;
        rig.drive()?;
        assert_eq!(rig.asked()?, 2, "{case}: the next drive");
    }
    assert_eq!(rig.ran()?.last(), Some(&true), "{case}");
    Ok(())
}

fn a_drover_that_shuts_down_asks_for_no_machine_and_keeps_nothing_reserved(reserved: bool) -> Result<()> {
    let mut rig = Rig::new(&format!("shutdown-{reserved}"), "checks")?;
    let slot = Arc::new(Slot::new(None));
    rig.slots = Some(Arc::clone(&slot));
    rig.checkout_runs("touch ../made; until [ -e ../go ]; do sleep 0.01; done; cat")?;
    let before = rig.entry()?;
    let [made, go] = ["made", "go"].map(|name| rig.clone.with_file_name(name));
    let (stop, asked) = (
        || slot.shutting_down.store(true, Ordering::Release),
        AtomicUsize::new(0),
    );
    let trees = Trees {
        git: &rig.trees,
        cleared: AtomicUsize::new(0),
        on_root: &|| {
            if asked.fetch_add(1, Ordering::Relaxed) == 2 && !reserved {
                stop();
            }
        },
    };
    stop_before(&rig.store, Some(("cloud_runs", if reserved { "0" } else { "1" })))?;
    let stopped = std::thread::scope(|threads| {
        if reserved {
            threads.spawn(|| {
                let waited = wait_within(Duration::from_secs(20), || made.try_exists().map(|is| is.then_some(())));
                stop();
                std::fs::write(&go, "").and(waited)
            });
        }
        rig.drive_in(&trees)
    });
    std::fs::write(&go, "")?;
    stop_before(&rig.store, None)?;
    assert!(stopped.is_err_and(|err| err.is::<Stopped>()) && made.exists() == reserved);
    let now = rig.entry()?;
    assert_eq!((now.stage, now.round, now.waiting), (before.stage, 0, before.waiting));
    let refs = ["for-each-ref", "refs/heads/drover-cloud", "refs/drover/cloud"];
    assert_eq!((rig.asked()?, rig.is_out()?, &*git(&rig.clone, &refs)?), (0, false, ""));
    rig.slots = None;
    rig.tick("spawned fix round 1")?;
    assert_eq!(rig.ran()?, [true], "the next Drover");
    Ok(())
}

fn a_pinned_account_at_its_limit_is_changed_or_waited_for_before_the_machine_starts(
    pinned: bool,
    bob: &str,
) -> Result<()> {
    let mut rig = Rig::new(&format!("account-{pinned}-{bob}"), "checks")?;
    let bob_is = |rig: &Rig, state: &str| {
        let listed = json!([{"name": "alice", "state": "at_limit"}, {"name": "bob", "state": state}]);
        let listed = serde_json::from_value(listed)?;
        rig.vms.with_state(|s| s.accounts.insert("claude".into(), listed))
    };
    bob_is(&rig, bob)?;
    if pinned {
        rig.pin_account();
    }
    if pinned && bob == "at_limit" {
        rig.drive()?;
        let held = rig.entry()?;
        assert!(held.waiting.is_some_and(|why| why.starts_with("no account has room")));
        assert_eq!((rig.asked()?, held.round, held.workflow.fixes_here), (0, 0, None));
        rig.is_quiet()?;
        bob_is(&rig, "signed_in")?;
    }
    rig.tick("spawned fix round 1")?;
    assert_eq!(
        (rig.ran()?, rig.sent()?.account),
        (vec![true], pinned.then(|| "bob".into()))
    );
    Ok(())
}

drover_checks::cases! {
    a_start_that_fails_before_the_prompt_costs_no_round_and_runs_here {
        refused: "refused", 1, false; refused_busy: "refused", 1, true; prompt: "prompt", 0, false;
        prompt_busy: "prompt", 0, true; broken: "broken", 0, false; broken_busy: "broken", 0, true;
    }
    an_unclear_start_is_never_asked_again_and_ends {
        none: "none"; author: "author"; turned_off: "turned off"; conflict: "conflict"; edits: "edits";
        claimed: "claimed";
    }
    a_lane_that_came_up_without_an_answer_is_removed_and_its_folder_stays_while_copies_may_come {
        still_copies: true, true; over: false, true; not_removed: false, false;
    }
    a_shed_that_starts_no_machine_is_asked_once_in_a_drive_whatever_waits {
        silent_busy: "silent-busy"; refused: "refused"; refused_busy: "refused-busy"; private: "private";
    }
    a_drover_that_shuts_down_asks_for_no_machine_and_keeps_nothing_reserved {
        early: false; reserved: true;
    }
    a_pinned_account_at_its_limit_is_changed_or_waited_for_before_the_machine_starts {
        changed: true, "signed_in"; waited_for: true, "at_limit"; not_pinned: false, "at_limit";
    }
}
