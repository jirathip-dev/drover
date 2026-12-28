use super::{Remote, Request};
use crate::check_runner::Runner;
use crate::config::RepoConfig;
use crate::process::{is_timeout, Clock, Stopped};
use crate::scratch::ScratchDir;
use crate::worktree::manager::GitWorktreeManager;
use anyhow::{Context, Result};
use std::path::Path;
use std::time::Duration;

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    drover_base::git::out(dir, &[who.as_slice(), args].concat())
}

fn checkout_with_a_blocking_filter(dir: &Path) -> Result<String> {
    git(dir, &["init", "-q"])?;
    std::fs::write(dir.join(".gitattributes"), "a filter=slow\n")?;
    std::fs::write(dir.join("a"), "one\n")?;
    git(dir, &["add", "."])?;
    git(dir, &["commit", "-qm", "init"])?;
    let clean = "echo >.git/filtering; sleep 15; echo >.git/filtered; cat";
    git(dir, &["config", "filter.slow.clean", clean])?;
    std::fs::write(dir.join("a"), "two\n")?;
    git(dir, &["rev-parse", "HEAD"])
}

fn refused(limit: Duration, stop_in_filter: bool) -> Result<anyhow::Error> {
    let dir = ScratchDir::new("remote-blocking-filter")?;
    let head = checkout_with_a_blocking_filter(&dir)?;
    let filtering = dir.join(".git/filtering");
    let stop = || stop_in_filter && filtering.exists();
    let remote = Remote {
        request: Request {
            repo: "demo",
            cwd: &dir,
            head: &head,
            body: "",
            command: "",
        },
        runner: &Runner::default(),
        cfg: &RepoConfig::default(),
        worktrees: &GitWorktreeManager {
            work_dir: dir.to_path_buf(),
        },
        slot: None,
        stop: &stop,
        clock: Clock::start(limit),
        limit,
        note: &|_| Ok(()),
    };
    let err = remote.run().err().context("nothing ended the preparation")?;
    anyhow::ensure!(filtering.exists(), "the filter never ran: {err:#}");
    anyhow::ensure!(
        !dir.join(".git/filtered").exists(),
        "the filter held the worker: {err:#}"
    );
    Ok(err)
}

#[test]
fn a_stop_ends_a_git_filter_that_blocks_the_look_at_the_checkout() -> Result<()> {
    let err = refused(Duration::MAX, true)?;
    assert!(err.is::<Stopped>(), "{err:#}");
    Ok(())
}

#[test]
fn the_time_limit_ends_a_git_filter_that_blocks_the_look_at_the_checkout() -> Result<()> {
    let err = refused(Duration::from_secs(2), false)?;
    assert!(is_timeout(&err), "{err:#}");
    Ok(())
}
