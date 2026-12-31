use super::{Bounds, INDEX_LOCK};
use crate::config::RepoConfig;
use crate::git::{git_until, git_with_auth};
use crate::process::Clock;
use anyhow::{ensure, Result};
use std::path::Path;
use std::time::Duration;

const PENDING_OPERATIONS: [&str; 7] = [
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-apply",
    "rebase-merge",
    "sequencer",
    "BISECT_START",
    INDEX_LOCK,
];

type Git<'a> = &'a dyn Fn(&[&str]) -> Result<String>;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Checkout {
    pub head: Option<String>,
    pub branch: Option<String>,
    pub dirty: Option<bool>,
    /// The files with uncommitted changes, as far as they are known.
    pub edited: Vec<String>,
}

impl Checkout {
    pub(super) fn read(cfg: &RepoConfig, cwd: &Path, bounds: &Bounds<'_>) -> Result<Self> {
        let clock = Clock::start(bounds.limit.unwrap_or(Duration::MAX.into()));
        let stop = bounds.stop.unwrap_or(&|| false);
        let git = |args: &[&str]| git_until(cfg, args, cwd, clock.left()?, stop);
        let (head, branch, edited) = (head(&git)?, branch(&git)?, edited(&git)?);
        Ok(Self {
            head: Some(head),
            branch: Some(branch),
            dirty: Some(!edited.is_empty() || merging(cwd, &git)?.is_some()),
            edited,
        })
    }
}

pub(crate) fn checked_out_head(cfg: &RepoConfig, cwd: &Path) -> Result<String> {
    head(&|args| git_with_auth(cfg, args, Some(cwd)))
}

pub(super) fn checked_out_branch(cfg: &RepoConfig, cwd: &Path) -> Result<String> {
    branch(&|args| git_with_auth(cfg, args, Some(cwd)))
}

pub fn merge_parent(cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
    merging(cwd, &|args| git_with_auth(cfg, args, Some(cwd)))
}

pub fn is_dirty(cfg: &RepoConfig, cwd: &Path) -> Result<bool> {
    dirty(cwd, &|args| git_with_auth(cfg, args, Some(cwd)))
}

pub fn pending_operation(cfg: &RepoConfig, cwd: &Path) -> Result<Option<&'static str>> {
    pending(cwd, &|args| git_with_auth(cfg, args, Some(cwd)))
}

pub fn edited_files(cfg: &RepoConfig, cwd: &Path) -> Result<Vec<String>> {
    edited(&|args| git_with_auth(cfg, args, Some(cwd)))
}

fn head(git: Git<'_>) -> Result<String> {
    Ok(git(&["rev-parse", "--verify", "HEAD"])?.trim().to_string())
}

fn branch(git: Git<'_>) -> Result<String> {
    Ok(git(&["branch", "--show-current"])?.trim().to_owned())
}

pub(crate) fn dirty(cwd: &Path, git: Git<'_>) -> Result<bool> {
    Ok(!edited(git)?.is_empty() || merging(cwd, git)?.is_some())
}

pub(crate) fn pending(cwd: &Path, git: Git<'_>) -> Result<Option<&'static str>> {
    let mut args = vec!["rev-parse"];
    for marker in PENDING_OPERATIONS {
        args.extend(["--git-path", marker]);
    }
    let paths = git(&args)?;
    let paths: Vec<&str> = paths.lines().collect();
    ensure!(
        paths.len() == PENDING_OPERATIONS.len(),
        "cannot resolve Git operation markers"
    );
    for (marker, path) in PENDING_OPERATIONS.into_iter().zip(paths) {
        if cwd.join(path).try_exists()? {
            return Ok(Some(marker));
        }
    }
    Ok(None)
}

fn merging(cwd: &Path, git: Git<'_>) -> Result<Option<String>> {
    let name = git(&["rev-parse", "--git-path", "MERGE_HEAD"])?;
    let path = cwd.join(name.trim_end());
    match std::fs::read_to_string(path) {
        Ok(parent) => Ok(Some(parent.trim_end().to_owned())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn edited(git: Git<'_>) -> Result<Vec<String>> {
    let lane_body = format!(":(top,exclude){}", crate::needs::LANE_BODY);
    let gate_dir = format!(":(top,exclude){}", crate::needs::GATE_DIR);
    let status = git(&[
        "status",
        "--porcelain",
        "--no-renames",
        "--untracked-files=all",
        "-z",
        "--",
        ":/",
        lane_body.as_str(),
        gate_dir.as_str(),
    ])?;
    Ok(status
        .split_terminator('\0')
        .map(|line| line.get(3..).unwrap_or(line).to_owned())
        .collect())
}
