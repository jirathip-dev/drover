use super::manager::GitWorktreeManager;
use crate::config::RepoConfig;
use crate::git::git_with_auth;
use crate::process::running::settle_checkout;
use crate::worktree::{
    broken_checkout, checked_out_head, ensure_bare, merge_into_head, remote_head, run_check_command_code, Bounds,
};
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DIR: &str = "batch";
const PREMERGE_DIR: &str = "premerge";

/// How one check command ended. `code` is `None` when a signal killed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    pub code: Option<i32>,
    pub tail: String,
}

/// Builds, checks and pushes the combined tree of a batch in a scratch worktree.
pub trait BatchTree {
    fn base(&self, repo: &str, cfg: &RepoConfig) -> Result<String>;
    fn checkout(&self, repo: &str, cfg: &RepoConfig, commit: &str) -> Result<PathBuf>;
    fn premerge_checkout(&self, repo: &str, cfg: &RepoConfig, commit: &str) -> Result<PathBuf>;
    fn switch(&self, cfg: &RepoConfig, cwd: &Path, commit: &str) -> Result<()>;
    fn merge(&self, cfg: &RepoConfig, cwd: &Path, head: &str, message: &str) -> Result<Option<String>>;
    fn check(
        &self,
        cwd: &Path,
        cmd: &str,
        env: &BTreeMap<String, String>,
        lease: Option<&std::fs::File>,
        bounds: &Bounds<'_>,
    ) -> Result<CheckRun>;
    fn push(&self, repo: &str, cfg: &RepoConfig, commit: &str, branch: &str) -> Result<()>;
    fn landed(&self, repo: &str, cfg: &RepoConfig, base: &str, commit: &str) -> Result<bool>;
}

fn reset(cfg: &RepoConfig, wt: &Path, commit: &str) -> Result<()> {
    git_with_auth(cfg, &["reset", "--hard", "--quiet"], Some(wt))?;
    git_with_auth(cfg, &["clean", "-ffdq"], Some(wt))?;
    git_with_auth(cfg, &["checkout", "--quiet", "--detach", commit], Some(wt))?;
    Ok(())
}

fn scratch(work_dir: &Path, repo: &str, cfg: &RepoConfig, dir: &str, commit: &str) -> Result<PathBuf> {
    let bare = ensure_bare(work_dir, repo, cfg)?;
    let wt = work_dir.join(repo).join(dir);
    let broken = broken_checkout(&wt, &bare)?;
    if !broken && wt.try_exists()? && reset(cfg, &wt, commit).is_ok() {
        return Ok(wt);
    }
    if wt.try_exists()? {
        std::fs::remove_dir_all(&wt)?;
    }
    git_with_auth(cfg, &["worktree", "prune"], Some(&bare))?;
    let path = wt.to_string_lossy().into_owned();
    git_with_auth(
        cfg,
        &["worktree", "add", "--quiet", "--detach", &path, commit],
        Some(&bare),
    )?;
    Ok(wt)
}

impl BatchTree for GitWorktreeManager {
    fn base(&self, repo: &str, cfg: &RepoConfig) -> Result<String> {
        let sha = remote_head(&self.work_dir, repo, cfg, &cfg.integration)?
            .ok_or_else(|| anyhow!("`{}` is missing on the host", cfg.integration))?;
        let bare = self.work_dir.join(repo).join("repo.git");
        git_with_auth(cfg, &["cat-file", "-e", &format!("{sha}^{{commit}}")], Some(&bare))?;
        Ok(sha)
    }

    fn checkout(&self, repo: &str, cfg: &RepoConfig, commit: &str) -> Result<PathBuf> {
        scratch(&self.work_dir, repo, cfg, DIR, commit)
    }

    fn premerge_checkout(&self, repo: &str, cfg: &RepoConfig, commit: &str) -> Result<PathBuf> {
        settle_checkout(&self.work_dir.join(repo).join(PREMERGE_DIR))?;
        scratch(&self.work_dir, repo, cfg, PREMERGE_DIR, commit)
    }

    fn switch(&self, cfg: &RepoConfig, cwd: &Path, commit: &str) -> Result<()> {
        reset(cfg, cwd, commit)
    }

    fn merge(&self, cfg: &RepoConfig, cwd: &Path, head: &str, message: &str) -> Result<Option<String>> {
        let before = checked_out_head(cfg, cwd)?;
        let conflicts = merge_into_head(cfg, cwd, &["--no-ff", "-m", message, head])?;
        let after = checked_out_head(cfg, cwd)?;
        Ok((conflicts.is_empty() && after != before).then_some(after))
    }

    fn check(
        &self,
        cwd: &Path,
        cmd: &str,
        env: &BTreeMap<String, String>,
        lease: Option<&std::fs::File>,
        bounds: &Bounds<'_>,
    ) -> Result<CheckRun> {
        run_check_command_code(cwd, cmd, env, lease, bounds).map(|(code, tail)| CheckRun { code, tail })
    }

    fn push(&self, repo: &str, cfg: &RepoConfig, commit: &str, branch: &str) -> Result<()> {
        match remote_head(&self.work_dir, repo, cfg, branch)? {
            Some(sha) if sha == commit => return Ok(()),
            Some(sha) => anyhow::bail!("`{branch}` is already at {sha}"),
            None => {}
        }
        let bare = self.work_dir.join(repo).join("repo.git");
        git_with_auth(
            cfg,
            &["push", "origin", &format!("{commit}:refs/heads/{branch}")],
            Some(&bare),
        )?;
        Ok(())
    }

    fn landed(&self, repo: &str, cfg: &RepoConfig, base: &str, commit: &str) -> Result<bool> {
        let tip = self.base(repo, cfg)?;
        let mirror = self.work_dir.join(repo).join("repo.git");
        let tree_of = |sha: &str| git_with_auth(cfg, &["rev-parse", &format!("{sha}^{{tree}}")], Some(&mirror));
        let want = tree_of(commit)?;
        let since = git_with_auth(
            cfg,
            &["rev-list", "--first-parent", &format!("{base}..{tip}")],
            Some(&mirror),
        )?;
        for sha in since.lines() {
            if tree_of(sha)? == want {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
