use super::super::liveness::backdate;
use super::super::{acted, entry};
use super::{commit, git, Rig, LANE};
use crate::config::{ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::RepoHost;
use crate::model::{IssueStage, RETRY_IMPL_OPTION};
use crate::shed::{FakeLaneRunner, ShedRunner};
use anyhow::{anyhow, Context, Result};
use drover_lanes::test_support::{
    at_limit, cloud_server, end_turn, said, say, Said, KEPT, LIMIT_TEXT, NOT_COPIED, UNSAVED,
};
use shed_client::fake::{Server, World};
use shed_client::proto::{ErrorCode, Method, Reported, RpcError, RunParams};
use std::path::PathBuf;
use std::sync::Arc;

mod no_pr;

struct Vm {
    rig: Rig,
    server: Server,
    said: Said,
    cwd: PathBuf,
}

impl Vm {
    fn start(tag: &str) -> Result<Self> {
        Self::start_with(tag, |_| {})
    }

    fn start_with(tag: &str, change: impl Fn(&mut RepoConfig)) -> Result<Self> {
        let server = cloud_server("cloud")?;
        let runner = Arc::new(ShedRunner::beside(&server));
        let fake = Arc::new(FakeLaneRunner::new());
        let rig = Rig::on(tag, ProviderKind::Anvil, true, change, fake, runner)?;
        rig.queue("AC: notes")?;
        rig.tick()?;
        let cwd = server.with(|w| w.terminal(LANE).map(|t| t.cwd.clone()));
        let cwd = cwd.map_err(|e| anyhow!("{e}"))?;
        let said = said(&server);
        Ok(Self { rig, server, said, cwd })
    }

    fn world<T, E: std::fmt::Display>(&self, f: impl FnOnce(&mut World) -> std::result::Result<T, E>) -> Result<T> {
        self.server.with(f).map_err(|e| anyhow!("{e}"))
    }

    fn turn_ends(&self) -> Result<()> {
        self.turn_stops("end_turn")
    }

    fn turn_stops(&self, stop: &str) -> Result<()> {
        end_turn(&self.server, LANE, "", stop)?;
        let state = "done".to_string();
        let done = Reported {
            state,
            ..Reported::default()
        };
        self.world(|w| {
            w.write(LANE, "DROVER PR BODY START\nFixes #1 text\nDROVER PR BODY END\n");
            w.report(LANE, done).map(drop)
        })
    }

    fn answers(&self, note: &str) -> Result<()> {
        say(&self.said, note, u64::try_from(Store::now_ts())?);
        Ok(())
    }

    fn has_lane(&self) -> bool {
        self.server.with(|w| w.terminals.contains_key(LANE))
    }

    fn prs(&self) -> Result<Vec<String>> {
        let prs = self.rig.host.list_open_prs()?;
        Ok(prs.into_iter().map(|p| p.body).collect())
    }

    fn pushed(&self) -> bool {
        git(
            &self.rig.tmp.join("origin.git"),
            &["rev-parse", "--verify", "drover/issue-1"],
        )
        .is_ok()
    }

    fn runs(&self) -> Result<Vec<RunParams>> {
        let seen = self.server.seen().into_iter().filter(|(m, _)| *m == Method::Run);
        seen.map(|(_, params)| Ok(serde_json::from_value(params)?)).collect()
    }

    fn prompted(&self) -> Result<String> {
        let sent = self.server.seen().into_iter().rfind(|(m, _)| *m == Method::Send);
        Ok(sent.context("nothing sent")?.1.to_string())
    }

    fn seen_once(&self, why: &str) -> Result<()> {
        let seen = self.rig.events("cloud-lane-seen")?;
        let whys: Vec<_> = seen
            .iter()
            .map(|e| e.data.get("why").and_then(|w| w.as_str()))
            .collect();
        assert_eq!(whys, [Some(why)]);
        Ok(())
    }

    fn goes_on_here(&self) -> Result<String> {
        let runs = self.runs()?;
        let clouds: Vec<bool> = runs.iter().map(|r| r.cloud.is_some()).collect();
        assert_eq!(clouds, [true, false], "the next lane runs here");
        assert!(self.prs()?.is_empty() && !self.pushed());
        self.prompted()
    }
}

#[test]
fn a_pr_waits_until_shed_copied_all_commits_back() -> Result<()> {
    for synced in [true, false] {
        let vm = Vm::start(&format!("copy-{synced}"))?;
        if synced {
            commit(&vm.cwd, "first\n")?;
        }
        vm.turn_ends()?;
        vm.answers(NOT_COPIED)?;
        for _ in 0..2 {
            let held = vm.rig.tick()?;
            assert!(acted(&held, "could not be closed yet"), "{held:?}");
            assert!(vm.has_lane() && vm.prs()?.is_empty() && !vm.pushed());
            backdate(&vm.rig.svc, 5000)?;
        }
        let now = entry(&vm.rig.svc, 1)?;
        assert_eq!((now.lane.as_deref(), now.stage), (Some(LANE), IssueStage::Impl));
        assert_eq!(now.workflow.impl_attempts, 0);
        assert_eq!(vm.rig.events("cloud-unclosed")?.len(), 1, "told once");
        assert_eq!(vm.rig.events("lane-stalled")?.len(), 0);

        commit(&vm.cwd, "second\n")?;
        vm.answers("end_turn")?;
        vm.rig.tick()?;
        assert!(!vm.has_lane());
        assert_eq!(vm.prs()?, ["Fixes #1 text"]);
        let head = git(&vm.cwd, &["rev-parse", "HEAD"])?;
        assert_eq!(
            git(&vm.rig.tmp.join("origin.git"), &["rev-parse", "drover/issue-1"])?,
            head
        );
        assert_eq!(entry(&vm.rig.svc, 1)?.workflow.cloud_unclosed, None);
    }
    Ok(())
}

#[test]
fn commits_shed_could_not_put_on_the_branch_go_to_the_owner_not_into_a_pr() -> Result<()> {
    let vm = Vm::start("kept")?;
    commit(&vm.cwd, "first\n")?;
    vm.turn_ends()?;
    vm.answers(KEPT)?;
    assert!(acted(&vm.rig.tick()?, "left commits behind"));
    assert!(!vm.has_lane() && vm.prs()?.is_empty() && !vm.pushed());
    let asks = vm.rig.svc.list_asks(Some("demo"), true)?;
    let question = &asks.first().context("no ask")?.question;
    assert!(question.contains("refs/shed-cloud/abc"), "{question}");
    vm.rig.tick()?;
    assert_eq!(vm.runs()?.len(), 1, "nothing starts before the owner answered");

    vm.rig.answer(RETRY_IMPL_OPTION)?;
    vm.rig.tick()?;
    assert!(vm.goes_on_here()?.contains("refs/shed-cloud/abc"));
    Ok(())
}

#[test]
fn uncommitted_work_lost_with_the_vm_is_reported_and_the_pr_opens() -> Result<()> {
    let vm = Vm::start("unsaved")?;
    commit(&vm.cwd, "text\n")?;
    vm.turn_ends()?;
    vm.answers(UNSAVED)?;
    assert!(acted(&vm.rig.tick()?, "had uncommitted changes"));
    assert_eq!(vm.prs()?.len(), 1);
    Ok(())
}

#[test]
fn a_stalled_lane_that_closes_late_opens_no_pr_from_unfinished_work() -> Result<()> {
    let vm = Vm::start("stalled")?;
    commit(&vm.cwd, "half\n")?;
    vm.rig.tick()?;
    backdate(&vm.rig.svc, 1300)?;
    assert!(acted(&vm.rig.tick()?, "nudged"));
    backdate(&vm.rig.svc, 1300)?;
    vm.answers(NOT_COPIED)?;
    for _ in 0..2 {
        assert!(acted(&vm.rig.tick()?, "could not be closed yet"));
    }
    vm.answers("end_turn")?;
    assert!(acted(&vm.rig.tick()?, "was stopped before its work was done"));
    vm.goes_on_here()?;
    Ok(())
}

#[test]
fn a_stalled_lane_that_left_commits_goes_to_the_owner() -> Result<()> {
    let vm = Vm::start("stalled-kept")?;
    vm.rig.tick()?;
    backdate(&vm.rig.svc, 1300)?;
    vm.rig.tick()?;
    backdate(&vm.rig.svc, 1300)?;
    vm.answers(KEPT)?;
    let done = vm.rig.tick()?;
    assert!(acted(&done, "left commits behind") && !acted(&done, "closed for respawn"));
    assert_eq!(vm.rig.svc.list_asks(Some("demo"), true)?.len(), 1);
    assert_eq!(vm.runs()?.len(), 1);
    Ok(())
}

#[test]
fn an_unclosed_lane_that_vanished_from_shed_goes_to_the_owner() -> Result<()> {
    let vm = Vm::start("vanished")?;
    commit(&vm.cwd, "first\n")?;
    vm.turn_ends()?;
    vm.answers(NOT_COPIED)?;
    vm.rig.tick()?;
    vm.server.with(|w| w.terminals.remove(LANE));
    assert!(acted(&vm.rig.tick()?, "left commits behind"));
    assert!(vm.prs()?.is_empty() && !vm.pushed());
    assert_eq!(vm.rig.svc.list_asks(Some("demo"), true)?.len(), 1);
    assert_eq!(vm.rig.events("cloud-lane-seen")?.len(), 0, "its turn had ended");
    Ok(())
}

#[test]
fn a_limited_lane_that_vanished_after_a_failed_close_keeps_its_reason() -> Result<()> {
    let vm = Vm::start("limit-vanished")?;
    vm.turn_ends()?;
    at_limit(&vm.server, LANE)?;
    vm.world(|w| w.exit(LANE, 143).map(drop))?;
    vm.answers(NOT_COPIED)?;
    assert!(acted(&vm.rig.tick()?, "could not be closed yet"));
    vm.server.with(|w| w.terminals.remove(LANE));
    assert!(acted(&vm.rig.tick()?, "left commits behind"));
    vm.seen_once("the agent was at its usage limit")
}

#[test]
fn a_lane_that_vanished_before_drover_closed_it_goes_to_the_owner() -> Result<()> {
    for listed in [false, true] {
        let vm = Vm::start(&format!("gone-{listed}"))?;
        commit(&vm.cwd, "half\n")?;
        if listed {
            vm.turn_ends()?;
            let lost = RpcError::new(ErrorCode::NoSuchTerminal, LANE);
            vm.server.fail(Method::Kill, lost);
        } else {
            vm.server.with(|w| w.terminals.remove(LANE));
        }
        assert!(acted(&vm.rig.tick()?, "left commits behind"), "listed: {listed}");
        assert!(vm.prs()?.is_empty() && !vm.pushed(), "listed: {listed}");
        let asks = vm.rig.svc.list_asks(Some("demo"), true)?;
        let question = &asks.first().context("no ask")?.question;
        assert!(question.contains("the lane is gone from Shed"), "{question}");
        vm.server.with(|w| w.terminals.remove(LANE));
        vm.rig.answer(RETRY_IMPL_OPTION)?;
        vm.rig.tick()?;
        assert!(vm.goes_on_here()?.contains("gone from Shed"));
    }
    Ok(())
}

#[test]
fn a_lane_cut_off_in_the_middle_of_a_turn_opens_no_pr_and_goes_on_here() -> Result<()> {
    for note in [UNSAVED, "acp: agent ended"] {
        let vm = Vm::start(&format!("cut-{}", note.len()))?;
        commit(&vm.cwd, "half\n")?;
        vm.world(|w| w.exit(LANE, 143).map(drop))?;
        vm.answers(note)?;
        let done = vm.rig.tick()?;
        assert!(acted(&done, "was stopped before its work was done"), "{note}: {done:?}");
        assert_eq!(acted(&done, "had uncommitted changes"), note == UNSAVED);
        vm.goes_on_here()?;
        vm.seen_once(
            "the lane's process ended with exit code 143, and the transcript does not show the end of the last turn",
        )?;
        assert_eq!(vm.rig.svc.list_asks(Some("demo"), true)?.len(), 0);
    }
    Ok(())
}

#[test]
fn a_cut_off_lane_that_can_not_be_closed_at_once_leaves_one_event() -> Result<()> {
    let ended =
        "the lane's process ended with exit code 143, and the transcript does not show the end of the last turn";
    for (deaf, why) in [(false, ended), (true, "Drover could not look at it")] {
        let vm = Vm::start(&format!("cut-late-{deaf}"))?;
        vm.world(|w| w.exit(LANE, 143).map(drop))?;
        vm.answers(NOT_COPIED)?;
        if deaf {
            vm.server.fail(Method::Get, RpcError::new(ErrorCode::Io, "disk"));
        }
        for _ in 0..2 {
            assert!(acted(&vm.rig.tick()?, "could not be closed yet"));
            vm.seen_once(why)?;
        }
        vm.answers(UNSAVED)?;
        assert!(acted(&vm.rig.tick()?, "was stopped before its work was done"));
        vm.seen_once(why)?;
    }
    Ok(())
}

#[test]
fn a_turn_that_failed_opens_no_pr_and_goes_on_here() -> Result<()> {
    let failed = [
        ("half", "rate_limited"),
        ("half", "auth_error"),
        (LIMIT_TEXT, "end_turn"),
    ];
    for (at, (text, stop)) in failed.into_iter().enumerate() {
        for exited in [false, true] {
            let vm = Vm::start(&format!("failed-{at}-{exited}"))?;
            commit(&vm.cwd, "half\n")?;
            end_turn(&vm.server, LANE, text, stop)?;
            let state = "error".to_string();
            let error = Reported {
                state,
                ..Reported::default()
            };
            vm.world(|w| w.report(LANE, error).map(drop))?;
            if exited {
                vm.world(|w| w.exit(LANE, 143).map(drop))?;
            }
            vm.answers(UNSAVED)?;
            let done = vm.rig.tick()?;
            assert!(acted(&done, "was stopped before its work was done"), "{stop}: {done:?}");
            assert!(vm.goes_on_here()?.contains(text));
        }
    }
    Ok(())
}

#[test]
fn a_limited_lane_that_ended_opens_no_pr_even_if_it_closes_late() -> Result<()> {
    for late in [false, true] {
        let vm = Vm::start(&format!("limited-{late}"))?;
        commit(&vm.cwd, "half\n")?;
        end_turn(&vm.server, LANE, "", "end_turn")?;
        at_limit(&vm.server, LANE)?;
        vm.world(|w| w.exit(LANE, 143).map(drop))?;
        if late {
            vm.answers(NOT_COPIED)?;
            assert!(acted(&vm.rig.tick()?, "could not be closed yet"));
        }
        vm.answers(UNSAVED)?;
        let done = vm.rig.tick()?;
        assert!(acted(&done, "was stopped before its work was done"), "{late}: {done:?}");
        vm.goes_on_here()?;
        vm.seen_once("the agent was at its usage limit")?;
    }
    Ok(())
}

#[test]
fn a_lane_whose_kill_failed_opens_no_pr_when_a_drive_closes_it() -> Result<()> {
    for (ended, later) in [(false, UNSAVED), (true, UNSAVED), (true, "end_turn")] {
        let vm = Vm::start(&format!("kill-drive-{ended}-{}", later.len()))?;
        commit(&vm.cwd, "half\n")?;
        if ended {
            vm.turn_ends()?;
        }
        vm.answers(NOT_COPIED)?;
        assert!(vm.rig.svc.kill_lane(LANE, "owner").is_err());
        assert!(vm.rig.svc.kill_lane(LANE, "owner").is_err());
        let kept = entry(&vm.rig.svc, 1)?.workflow.cloud_unclosed.context("not saved")?;
        assert!(kept.stopped && kept.note.contains("stays up until its TTL"), "{kept:?}");
        assert_eq!(vm.rig.events("cloud-unclosed")?.len(), 1, "told once");
        vm.answers(later)?;
        assert!(acted(&vm.rig.tick()?, "was stopped before its work was done"));
        vm.rig.tick()?;
        vm.goes_on_here()?;
    }
    Ok(())
}

#[test]
fn a_paused_repo_keeps_an_unclosed_lane_and_its_drive_goes_on() -> Result<()> {
    let vm = Vm::start("paused")?;
    commit(&vm.cwd, "first\n")?;
    vm.turn_ends()?;
    vm.answers(NOT_COPIED)?;
    vm.rig.svc.set_repo_paused("demo", true, "test")?;
    vm.rig.tick()?;
    assert_eq!(vm.rig.events("cloud-unclosed")?.len(), 1);
    assert_eq!(vm.rig.events("paused-harvest-failed")?.len(), 0);
    assert!(vm.has_lane() && !vm.pushed());
    vm.answers(KEPT)?;
    vm.rig.tick()?;
    assert!(!vm.has_lane() && !vm.pushed());
    assert_eq!(vm.rig.svc.list_asks(Some("demo"), true)?.len(), 1);
    Ok(())
}

#[test]
fn a_killed_lane_hands_what_it_left_to_the_next_one() -> Result<()> {
    let vm = Vm::start("killed")?;
    commit(&vm.cwd, "first\n")?;
    vm.answers(NOT_COPIED)?;
    assert!(vm.rig.svc.kill_lane(LANE, "owner").is_err());
    assert_eq!(entry(&vm.rig.svc, 1)?.lane.as_deref(), Some(LANE));
    vm.answers(KEPT)?;
    vm.rig.svc.kill_lane(LANE, "owner")?;
    let killed = vm.rig.events("lane-killed")?;
    let left = killed
        .first()
        .and_then(|e| e.data.get("left_behind"))
        .map(ToString::to_string);
    assert!(left.context("no note")?.contains("refs/shed-cloud/abc"));
    vm.rig.tick()?;
    assert!(vm.goes_on_here()?.contains("refs/shed-cloud/abc"));
    Ok(())
}

#[test]
fn a_stopped_lane_is_closed_before_the_next_one_uses_its_worktree() -> Result<()> {
    let vm = Vm::start("stopped")?;
    vm.rig.svc.stop_lane(LANE, "owner")?;
    vm.turn_ends()?;
    vm.rig.svc.queue_set_parked("demo", 1, false, "owner")?;
    vm.answers(NOT_COPIED)?;
    for _ in 0..2 {
        assert!(acted(&vm.rig.tick()?, "could not be closed yet"));
        assert_eq!(vm.runs()?.len(), 1);
    }
    vm.answers("end_turn")?;
    vm.rig.tick()?;
    vm.goes_on_here()?;
    Ok(())
}

fn stopped(tag: &str) -> Result<Vm> {
    let vm = Vm::start(tag)?;
    vm.rig.svc.stop_lane(LANE, "owner")?;
    vm.turn_stops("cancelled")?;
    assert_eq!(entry(&vm.rig.svc, 1)?.lane, None);
    Ok(vm)
}

const CANCELLED: &str = "the turn stopped early: cancelled";

#[test]
fn a_paused_repo_keeps_what_it_saw_of_a_stopped_lane_once_however_often_it_tries() -> Result<()> {
    for (tag, tries, queued) in [("once", 0, true), ("retried", 3, true), ("left-queue", 3, false)] {
        let vm = stopped(&format!("paused-stop-{tag}"))?;
        if !queued {
            assert!(vm.rig.svc.queue_remove("demo", 1, "owner")?);
        }
        vm.answers(if tries > 0 { NOT_COPIED } else { UNSAVED })?;
        vm.rig.svc.set_repo_paused("demo", true, "test")?;
        for _ in 0..tries {
            vm.rig.tick()?;
            assert!(vm.has_lane());
            vm.seen_once(CANCELLED)?;
            assert_eq!(vm.rig.events("cloud-unclosed")?.len(), 1);
        }
        vm.answers(UNSAVED)?;
        vm.rig.tick()?;
        vm.rig.tick()?;
        assert!(!vm.has_lane());
        vm.seen_once(CANCELLED)?;
        assert_eq!(vm.rig.events("lane-ended")?.len(), 1);
        assert_eq!(vm.rig.events("drive-error")?.len(), 0);
        let stages: Vec<_> = vm
            .rig
            .events("cloud-lane-seen")?
            .into_iter()
            .map(|e| e.data.get("stage").cloned())
            .collect();
        assert_eq!(stages, [Some(serde_json::json!(queued.then_some("parked")))]);
        if queued {
            assert_eq!(entry(&vm.rig.svc, 1)?.workflow.cloud_unclosed, None);
        }
    }
    Ok(())
}

#[test]
fn what_drover_saw_is_kept_when_the_failed_close_can_not_be_saved() -> Result<()> {
    for paused in [false, true] {
        let vm = if paused {
            stopped("paused-unsaved")?
        } else {
            let vm = Vm::start("unsaved-close")?;
            vm.turn_stops("cancelled")?;
            vm
        };
        vm.answers(NOT_COPIED)?;
        vm.rig.svc.with_store(|s| s.refuse_events("cloud-unclosed"))?;
        drop(vm.rig.svc.set_repo_paused("demo", paused, "test"));
        drop(vm.rig.tick());
        assert!(vm.has_lane() && vm.rig.events("cloud-unclosed")?.is_empty());
        let seen = vm.rig.events("cloud-lane-seen")?;
        let first = seen.first().context("the reason is lost")?;
        assert_eq!(first.data.get("why"), Some(&serde_json::json!(CANCELLED)), "{paused}");
    }
    Ok(())
}

#[test]
fn no_word_of_shed_is_kept_for_a_lane_that_only_a_paused_repo_knows() -> Result<()> {
    let vm = stopped("paused-words")?;
    assert!(vm.rig.svc.queue_remove("demo", 1, "owner")?);
    vm.answers(&format!("{NOT_COPIED} password=hunter2"))?;
    vm.rig.svc.set_repo_paused("demo", true, "test")?;
    let report = vm.rig.tick()?;
    let kept = format!("{report:?}{:?}", vm.rig.events("cloud-unclosed")?);
    assert!(kept.contains("Shed did not confirm its end"), "{kept}");
    assert!(!kept.contains("hunter2") && !kept.contains("network"), "{kept}");
    Ok(())
}

#[test]
fn a_lane_that_a_paused_repo_could_not_close_is_not_looked_at_again_after_the_pause() -> Result<()> {
    let vm = stopped("paused-resumed")?;
    vm.answers(NOT_COPIED)?;
    vm.rig.svc.set_repo_paused("demo", true, "test")?;
    for role in ["fix", "review", "review-2", "verify"] {
        let labels = [("owner", "drover"), ("repo", "demo"), ("issue", "1"), ("role", role)];
        let name = format!("drv-demo-1-{role}");
        let here = RunParams {
            name: Some(name.clone()),
            labels: labels.map(|(k, v)| (k.to_string(), v.to_string())).into(),
            ..RunParams::default()
        };
        vm.world(|w| w.run(here).and_then(|_| w.exit(&name, 0).map(drop)))?;
    }
    vm.rig.tick()?;
    assert_eq!(vm.rig.events("lane-ended")?.len(), 4, "only the lanes on this host");
    assert!(entry(&vm.rig.svc, 1)?.workflow.cloud_unclosed.is_some());
    vm.rig.svc.set_repo_paused("demo", false, "test")?;
    vm.rig.svc.queue_set_parked("demo", 1, false, "owner")?;
    assert!(acted(&vm.rig.tick()?, "could not be closed yet"));
    vm.answers(UNSAVED)?;
    vm.rig.tick()?;
    vm.goes_on_here()?;
    vm.seen_once(CANCELLED)?;
    assert_eq!(vm.rig.events("cloud-unclosed")?.len(), 1);
    Ok(())
}
