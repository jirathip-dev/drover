use super::Rig;
use crate::check_runner::Runner;
use crate::config::runners::{RunnerConfig, RunnerName};
use crate::config::RepoConfig;
use crate::drive::remote::{Remote, Request};
use crate::drive::slot::Slot;
use crate::heavy::HeavySlots;
use crate::lockfile::{self, wait_within};
use crate::model::CheckState;
use crate::process::Clock;
use crate::worktree::manager::GitWorktreeManager;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

const DOOMED: &str = "DROVER_TEST_DOOMED_PLAN";
const NAME: &str =
    "drive::checks::repeat::tests::planning::a_restart_ends_the_plan_a_killed_drover_was_reading_for_a_remote_check";
const BLOCKED: &str = "exec 2>/dev/null; trap 'touch \"$ctl/cleaned\"; exit 143' TERM; touch \"$ctl/planning\"; i=0; \
                       while [ -d \"$ctl\" ] && [ $i -lt 600 ]; do i=$((i+1)); sleep 0.1; done";

fn plan_until_killed(doomed: &str) -> Result<()> {
    let (dir, head): (PathBuf, String) = serde_json::from_str(doomed)?;
    let slot = lockfile::acquire(&dir.join("slot"), lockfile::Mode::Exclusive)?;
    let limit = Duration::from_secs(60);
    let remote = Remote {
        request: Request {
            repo: "demo",
            cwd: &dir.join("wt"),
            head: &head,
            body: "Fixes #1",
            command: "",
        },
        runner: &Runner {
            name: RunnerName::Runners,
            settings: RunnerConfig::default(),
        },
        cfg: &RepoConfig::default(),
        worktrees: &GitWorktreeManager { work_dir: dir.clone() },
        slot: Some(slot.file()),
        stop: &|| false,
        clock: Clock::start(limit),
        limit,
        note: &|_| bail!("a repeat"),
    };
    remote.run().map(drop)
}

#[test]
fn a_restart_ends_the_plan_a_killed_drover_was_reading_for_a_remote_check() -> Result<()> {
    if let Ok(doomed) = std::env::var(DOOMED) {
        return plan_until_killed(&doomed);
    }
    let rig = Rig::new(&[])?;
    rig.break_the_plan(BLOCKED)?;
    let work = rig.dir.join("work");
    let checkouts = work.join("demo/repo.git/worktrees");
    std::fs::create_dir_all(&checkouts)?;
    std::os::unix::fs::symlink(rig.cwd.join(".git"), checkouts.join("wt"))?;
    let mut drover = Command::new(std::env::current_exe()?)
        .args(["--exact", NAME])
        .env(DOOMED, serde_json::to_string(&(&*rig.dir, &rig.head))?)
        .stdout(Stdio::null())
        .spawn()?;
    let planning = rig.dir.join("planning");
    let seen = wait_within(Duration::from_secs(20), || {
        planning.try_exists().map(|there| there.then_some(()))
    });
    drover.kill()?;
    drover.wait()?;
    seen?.context("no plan was read")?;
    let slot = rig.dir.join("slot");
    assert!(
        lockfile::try_acquire(&slot)?.is_none(),
        "the plan that is left holds the slot"
    );

    Slot::new(None).accounted(&mut HeavySlots::default(), Some(&work))?;
    assert!(rig.dir.join("cleaned").exists(), "the plan still runs");
    assert!(lockfile::try_acquire(&slot)?.is_some());
    std::fs::remove_file(rig.dir.join("broken"))?;
    assert_eq!(rig.check(RunnerName::Runners, rig.command())?, CheckState::Pass);
    Ok(())
}
