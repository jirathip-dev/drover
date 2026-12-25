use super::super::liveness::backdate;
use super::super::{acted, entry};
use super::{commit, git, Rig, LANE};
use crate::config::ProviderKind;
use crate::db::Store;
use crate::host::RepoHost;
use crate::model::{IssueStage, RETRY_IMPL_OPTION};
use crate::shed::cloud_close::tests::{at_limit, end_turn, said, say, Said, KEPT, LIMIT_TEXT, NOT_COPIED, UNSAVED};
use crate::shed::tests::cloud_server;
use crate::shed::{FakeLaneRunner, ShedRunner};
use anyhow::{anyhow, Context, Result};
use shed_client::fake::{Server, World};
use shed_client::proto::{ErrorCode, Method, Reported, RpcError, RunParams};
use std::path::PathBuf;
use std::sync::Arc;

struct Vm {
    rig: Rig,
    server: Server,
    said: Said,
    cwd: PathBuf,
}

impl Vm {
    fn start(tag: &str) -> Result<Self> {
        let server = cloud_server("cloud")?;
        let runner = Arc::new(ShedRunner::beside(&server));
        let fake = Arc::new(FakeLaneRunner::new());
        let rig = Rig::on(tag, ProviderKind::Anvil, true, |_| {}, fake, runner)?;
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
        end_turn(&self.server, LANE, "", "end_turn")?;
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
    Ok(())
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
        assert_eq!(vm.rig.svc.list_asks(Some("demo"), true)?.len(), 0);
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
            vm.goes_on_here()?;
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
