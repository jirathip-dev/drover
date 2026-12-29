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

fn work_past_staging(dir: &Path, texts: &[&str]) -> Result<String> {
    std::fs::create_dir(dir)?;
    git(dir, &["init", "-q"])?;
    git(dir, &["commit", "-q", "--allow-empty", "-m", "init"])?;
    git(dir, &["update-ref", "refs/remotes/origin/staging", "HEAD"])?;
    for text in texts {
        std::fs::write(dir.join("a"), text)?;
        git(dir, &["add", "."])?;
        git(dir, &["commit", "-qm", "work"])?;
    }
    Ok(git(dir, &["rev-parse", "HEAD"])?.trim().to_string())
}

fn refusal(
    (cwd, head): (&Path, &str),
    names: &Path,
    body: &str,
    step: fn(&Remote<'_>) -> Result<()>,
) -> Result<String> {
    let cfg = RepoConfig {
        integration: "staging".into(),
        private_names_files: vec![names.to_path_buf()],
        ..RepoConfig::default()
    };
    let remote = Remote {
        request: Request {
            repo: "demo",
            cwd,
            head,
            body,
            command: "",
        },
        runner: &Runner::default(),
        cfg: &cfg,
        worktrees: &GitWorktreeManager {
            work_dir: cwd.parent().context("no parent")?.to_path_buf(),
        },
        slot: None,
        stop: &|| false,
        clock: Clock::start(Duration::MAX),
        limit: Duration::MAX,
        note: &|_| Ok(()),
    };
    Ok(step(&remote).err().map_or_default(|e| format!("{e:#}")))
}

fn text(r: &Remote<'_>) -> Result<()> {
    r.sendable()
}

fn commits(r: &Remote<'_>) -> Result<()> {
    r.outgoing().map(drop)
}

fn write_names(file: &Path) -> Result<()> {
    std::fs::write(file, "Hooli\n")?;
    let own = std::os::unix::fs::PermissionsExt::from_mode(0o600);
    Ok(std::fs::set_permissions(file, own)?)
}

#[test]
fn nothing_is_sent_with_a_name_from_a_file_or_without_that_file() -> Result<()> {
    let dir = ScratchDir::new("remote-names-file")?;
    let (work, names) = (dir.join("work"), dir.join("names.txt"));
    let head = work_past_staging(&work, &["for Hooli\n"])?;
    let said = |body: &str, step| refusal((&work, &head), &names, body, step);
    for lost in [said("fine", text)?, said("fine", commits)?] {
        assert!(lost.contains("names.txt"), "{lost}");
    }
    write_names(&names)?;
    assert_eq!(said("fine", text)?, "");
    assert_eq!(said("for hooli", text)?, "the PR body holds a private name");
    assert!(said("fine", commits)?.contains("a commit on this PR branch holds a private name"));
    Ok(())
}

#[test]
fn a_name_inside_an_identifier_that_a_later_commit_removed_is_not_sent() -> Result<()> {
    let dir = ScratchDir::new("remote-names-identifier")?;
    let (work, names) = (dir.join("work"), dir.join("names.txt"));
    let head = work_past_staging(&work, &["struct HooliClient;\n", "struct Client;\n"])?;
    write_names(&names)?;
    let kept = refusal((&work, &head), &names, "fine", commits)?;
    assert!(
        kept.contains("the leak scan found") && kept.contains("nothing was sent"),
        "{kept}"
    );
    assert!(!kept.contains("Hooli"), "{kept}");
    git(&work, &["update-ref", "refs/remotes/origin/staging", "HEAD~"])?;
    let sent = refusal((&work, &head), &names, "fine", commits)?;
    assert_eq!(sent, "", "the name came in before this PR");
    Ok(())
}
