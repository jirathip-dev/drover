use super::{note, take};
use crate::config::runners::RunnerName;
use crate::config::Config;
use crate::db::{Store, StoreAccess};
use crate::drive::base_tests::check;
use crate::drive::batch::rounds::tests::batch;
use crate::drive::batch::Verdict;
use crate::drive::checks::repeat::tests::Rig;
use crate::drive::checks::{Check, Held, Ran, Watch};
use crate::drive::fix_check::{handoff, steps_there};
use crate::heavy::commands::{Permit, Turns, TURN_WAIT};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::lockfile::wait_within;
use crate::model::{Failed, IssueStage};
use crate::needs;
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, sample_entry};
use crate::waiting::{explain_here, RepoFacts};
use crate::worktree::manager::WorktreeManager;
use anyhow::{anyhow, Context, Result};
use drover_checks::test_support::git;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const LONG: Duration = Duration::from_secs(60);

fn shared(rig: &mut Rig) -> Result<Turns> {
    let path = rig.cwd.with_file_name("drover.toml");
    let state = rig.cwd.with_file_name("state.db");
    let text = format!(
        "state_db = \"{}\"\n[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n",
        state.display()
    );
    std::fs::write(&path, text)?;
    let turns = Config::load(&path)?.repo("demo")?.rounds.turns.clone();
    rig.cfg.rounds.turns.clone_from(&turns);
    turns.context("no turns")
}

fn lane(turns: &Turns, issue: u64) -> Result<Option<Permit>> {
    turns.wait("fix", Some(issue), Duration::ZERO, &|| Ok(()))
}

fn run(rig: &Rig, check: &Check, wait: Duration, stop: &dyn Fn() -> bool) -> Result<Ran> {
    let watch = Watch {
        slot: None,
        stop,
        outdated: None,
    };
    let store = StoreAccess::Direct(&rig.store);
    check.run(&rig.cfg, store, &rig.trees, "test", wait, &watch)
}

fn seen(what: impl Fn() -> bool) -> Result<()> {
    let look = || Ok::<_, anyhow::Error>(what().then_some(()));
    wait_within(LONG, look)?.context("it never happened")
}

#[test]
fn issue_527_two_fix_lanes_after_two_failed_rounds_do_not_run_the_full_check_at_once() -> Result<()> {
    let mut rig = Rig::new(&[])?;
    let turns = shared(&mut rig)?;
    rig.cfg.check_cmd = Some(needs::gatekeeper_check_cmd());
    for light in [true, false] {
        rig.cfg.rounds.light_fix_checks = light;
        let mut held = Vec::new();
        for issue in [1, 2] {
            let mut entry = sample_entry(issue, IssueStage::Fix);
            for _ in 0..2 {
                entry.workflow.start_fix_round();
                entry
                    .workflow
                    .record_failed_check(7, 1, &Failed::from(vec!["rust/test".into()]));
            }
            let said = handoff(&rig.cfg, &entry, 7, "drover/issue-1", &rig.cwd);
            let full = format!(
                "$(git rev-parse HEAD) {} {} --base",
                turns.lane_prefix("fix", issue),
                needs::gatekeeper_check_cmd()
            );
            assert!(said.contains(&full), "missing {full} in {said}");
            let whole = format!("{} --base", needs::gatekeeper_check_cmd());
            assert_eq!(said.matches(&whole).count(), 1, "a full check without a turn: {said}");
            let there = steps_there(&rig.cfg, &entry, 7, &rig.cwd);
            assert!(there.contains(&whole) && !there.contains("full-check"), "{there}");
            held.push(lane(&turns, issue)?);
        }
        assert_eq!(held.iter().flatten().count(), 1, "one full check at a time");
    }
    Ok(())
}

#[test]
fn issue_527_an_official_check_waits_for_the_full_check_of_a_lane() -> Result<()> {
    let mut rig = Rig::new(&[])?;
    let turns = shared(&mut rig)?;
    let check = check(&rig, RunnerName::Local)?;
    let held = lane(&turns, 2)?.context("no turn for the lane")?;
    let log = rig.cwd.with_file_name("log");
    let ran = std::thread::scope(|scope| {
        let ends = scope.spawn(|| -> Result<bool> {
            let waited = seen(|| turns.holds_up(1).is_some());
            let started = log.exists();
            drop(held);
            waited.map(|()| started)
        });
        let ran = run(&rig, &check, LONG, &|| false);
        let started = ends.join().map_err(|_| anyhow!("the lane panicked"))??;
        assert!(!started, "both ran at once");
        ran
    })?;
    assert!(matches!(ran, Ran::Done(_)));
    assert_eq!(rig.log()?, ["here all"]);
    assert!(lane(&turns, 2)?.is_some(), "the check gave its turn back");
    Ok(())
}

#[test]
fn issue_527_a_lane_waits_for_a_running_official_check() -> Result<()> {
    let mut rig = Rig::new(&[])?;
    let turns = shared(&mut rig)?;
    let mut check = check(&rig, RunnerName::Local)?;
    let [ready, go] = ["ready", "go"].map(|name| rig.cwd.with_file_name(name));
    git(&rig.cwd, &["config", "alias.fifo", "!mkfifo"])?;
    git(&rig.cwd, &["fifo", &go.display().to_string()])?;
    check.command = format!("echo >'{}'; read -r _ <'{}'", ready.display(), go.display());
    std::thread::scope(|scope| {
        let looks = scope.spawn(|| -> Result<bool> {
            seen(|| ready.exists())?;
            let free = lane(&turns, 2).map(|turn| turn.is_some());
            std::fs::write(&go, "\n")?;
            free
        });
        let ran = run(&rig, &check, LONG, &|| false)?;
        assert!(matches!(ran, Ran::Done(_)));
        let free = looks.join().map_err(|_| anyhow!("the lane panicked"))??;
        assert!(!free, "both ran at once");
        Ok(())
    })
}

#[test]
fn issue_527_the_process_group_that_waiting_names_ends_the_official_check_and_not_drover() -> Result<()> {
    let mut rig = Rig::new(&[])?;
    let turns = shared(&mut rig)?;
    rig.cfg.ci_flaky_retries = 0;
    let mut check = check(&rig, RunnerName::Local)?;
    let ready = rig.cwd.with_file_name("ready");
    check.command = format!("echo >'{}'; while :; do sleep 0.1; done", ready.display());
    std::thread::scope(|scope| {
        let ends = scope.spawn(|| -> Result<()> {
            seen(|| ready.exists())?;
            let told = std::cell::RefCell::new(None);
            let look = || {
                told.replace(turns.holds_up(2));
                Ok(())
            };
            drop(turns.wait("check", Some(2), Duration::ZERO, &look)?);
            let told = told.take().context("nothing waits")?;
            let group = told.split_once("(check of demo#1, process group ");
            let group = group.and_then(|(_, group)| group.strip_suffix(')'));
            let group = group.with_context(|| told.clone())?;
            let ended = std::process::Command::new("kill")
                .args(["-TERM", "--", &format!("-{group}")])
                .status()?;
            anyhow::ensure!(ended.success(), "kill -TERM -- -{group}");
            Ok(())
        });
        let ran = run(&rig, &check, LONG, &|| false)?;
        ends.join().map_err(|_| anyhow!("the look panicked"))??;
        let Ran::Done(result) = ran else {
            anyhow::bail!("the check has no result");
        };
        assert!(!result.ok, "a check that was ended passed");
        assert!(lane(&turns, 2)?.is_some(), "the check gave its turn back");
        Ok(())
    })
}

#[test]
fn issue_527_a_check_that_may_not_wait_says_why_and_a_stop_ends_its_wait() -> Result<()> {
    let mut rig = Rig::new(&[])?;
    let turns = shared(&mut rig)?;
    let held = lane(&turns, 2)?.context("no turn for the lane")?;
    let check = check(&rig, RunnerName::Local)?;
    let Ran::NoCapacity(why) = run(&rig, &check, Duration::ZERO, &|| false)? else {
        anyhow::bail!("the check ran beside the lane");
    };
    assert_eq!(check.capacity_wait(why), TURN_WAIT);
    let stopped = run(&rig, &check, LONG, &|| true)?;
    assert!(matches!(stopped, Ran::Held(Held::Stopped)));
    assert!(rig.log().is_err(), "a gate ran");

    let store = StoreAccess::Direct(&rig.store);
    let pair = batch(&rig);
    let run_batch = |stop: bool, wait| pair.run(&rig.cfg, store, &rig.trees, "test", wait, &|| stop);
    assert!(run_batch(false, Duration::ZERO)?.is_none() && run_batch(true, LONG)?.is_none());
    assert!(rig.log().is_err(), "a gate of the batch ran");
    drop(held);
    assert!(matches!(run_batch(false, Duration::ZERO)?, Some(Verdict::Green(_))));
    Ok(())
}

#[test]
fn issue_527_a_check_on_another_machine_needs_no_turn_here() -> Result<()> {
    let mut rig = Rig::new(&[])?;
    let turns = shared(&mut rig)?;
    let _held = lane(&turns, 2)?.context("no turn for the lane")?;
    let ran = run(&rig, &check(&rig, RunnerName::Runners)?, Duration::ZERO, &|| false)?;
    assert!(!matches!(ran, Ran::NoCapacity(_)));
    assert!(rig.log()?.contains(&"boat all".to_string()));
    Ok(())
}

#[test]
fn issue_527_waiting_names_the_lane_whose_full_check_holds_a_check_up() -> Result<()> {
    let mut rig = Rig::new(&[])?;
    let turns = shared(&mut rig)?;
    let entry = check(&rig, RunnerName::Local)?.entry;
    let _held = lane(&turns, 2)?.context("no turn for the lane")?;
    let why = || explain_here(&entry, &RepoFacts::default(), &rig.cfg).map(|row| row.why);
    assert_eq!(why().as_deref(), Some("checks running"));
    let told = std::cell::RefCell::new(None);
    let look = || {
        told.replace(why());
        Ok(())
    };
    assert!(take(&rig.cfg, 1, Duration::ZERO, &look)?.is_none());
    let told = told.take().context("no row")?;
    assert!(
        told.starts_with(TURN_WAIT) && told.contains("fix lane of demo#2"),
        "{told}"
    );
    Ok(())
}

struct Tree(PathBuf);

impl WorktreeManager for Tree {
    drover_checks::folders!(self, _ => self.0.clone());
    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        anyhow::bail!("no check")
    }
}

#[test]
fn issue_527_an_impl_lane_is_told_to_run_the_full_check_in_its_turn() -> Result<()> {
    let mut rig = Rig::new(&[])?;
    let turns = shared(&mut rig)?;
    let (host, lanes, store) = (FakeHost::new(), FakeLaneRunner::new(), Store::open_memory()?);
    let issue = host.create_issue("Widget", "body", &[])?.number;
    store.queue_upsert(&sample_entry(issue, IssueStage::Queued))?;
    let trees = Tree(rig.cwd.clone());
    drive_demo(&rig.cfg, &store, &host, &lanes, &trees)?;
    let prompt = lanes.with_state(|s| s.spawned.last().map(|l| l.prompt.clone()))?;
    let prompt = prompt.context("no impl lane")?;
    assert!(prompt.contains(&turns.lane_prefix("impl", issue)), "{prompt}");
    rig.cfg.rounds.turns = None;
    assert_eq!(note(&rig.cfg, "impl", issue), "");
    Ok(())
}
