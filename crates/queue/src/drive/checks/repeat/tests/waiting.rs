use super::{too_slow, Rig};
use crate::config::runners::RunnerName;
use crate::drive::checks::repeat::Rounds;
use crate::drive::remote::{Remote, Request};
use crate::process::Clock;
use crate::worktree::{manager::WorktreeManager, BaseMissing, Bounds};
use anyhow::{bail, ensure, Result};
use std::time::Duration;

fn both_wait(log: &[&str], run: impl Fn(&Rig, Duration) -> Result<()>) -> Result<()> {
    for secs in [2_u32, 10, 50] {
        let rig = Rig::new(&[])?;
        std::fs::write(rig.dir.join("waits"), format!("{}", f64::from(secs) * 1.1))?;
        let ended = run(&rig, Duration::from_secs(secs.into()));
        ensure!(ended.as_ref().is_err_and(too_slow), "{secs}s: {ended:?}");
        let seen = rig.log().unwrap_or_default();
        if seen == log && ended.is_err_and(|e| !e.is::<BaseMissing>()) {
            return Ok(());
        }
        ensure!(
            log.starts_with(&seen.iter().map(String::as_str).collect::<Vec<_>>()),
            "{seen:?}"
        );
    }
    bail!("the second one never started within the limit")
}

#[test]
fn gates_that_run_one_by_one_share_the_waiting_of_their_run() -> Result<()> {
    both_wait(&["here rust/test", "here swift/test"], |rig, limit| {
        let rounds = Rounds {
            cfg: &rig.cfg,
            cwd: &rig.cwd,
            command: &rig.command(),
            limit: Some(limit),
            ready: &|_| Ok(()),
            run: &|command, left| {
                let bounds = Bounds::within(left);
                (rig.trees).run_checks_limited(&rig.cwd, command, &rig.cfg.lane_env()?, None, &bounds)
            },
            note: &|_| bail!("a repeat"),
        };
        let gates = ["rust/test", "swift/test"].map(String::from);
        rounds.go(Some(&gates), Some(Clock::start(limit)), 0).map(drop)
    })
}

#[test]
fn hygiene_here_and_the_adapter_share_the_waiting_of_their_run() -> Result<()> {
    both_wait(&["here core/hygiene", "boat all"], |rig, limit| {
        let runner = rig.runner(RunnerName::Runners);
        let remote = Remote {
            request: Request {
                repo: "demo",
                cwd: &rig.cwd,
                head: &rig.head,
                body: "Fixes #1",
                command: &rig.command(),
            },
            runner: &runner,
            cfg: &rig.cfg,
            worktrees: &rig.trees,
            slot: None,
            stop: &|| false,
            clock: Clock::start(limit),
            limit,
            note: &|_| bail!("a repeat"),
        };
        remote.run().map(drop)
    })
}
