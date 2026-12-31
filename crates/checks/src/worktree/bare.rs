use super::ensure_lane_excludes;
use crate::config::RepoConfig;
use crate::git::{git_until, git_with_auth, is_redirect};
use crate::lockfile::wait_within;
use crate::process::{is_timeout, Clock, Stopped};
use crate::worktree::Bounds;
use anyhow::{ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const FETCH_BRANCHES: &str = "+refs/heads/*:refs/remotes/origin/*";

const CONFIRM_LIMIT: Duration = Duration::from_mins(2);
const CONFIG_WAIT: Duration = Duration::from_secs(1);

pub fn ensure_bare(work_dir: &Path, repo_name: &str, cfg: &RepoConfig) -> Result<PathBuf> {
    fetched(work_dir, repo_name, cfg).map(|(bare, _)| bare)
}

pub(super) fn fresh_bare(work_dir: &Path, repo_name: &str, cfg: &RepoConfig) -> Result<PathBuf> {
    let (bare, fetch) = fetched(work_dir, repo_name, cfg)?;
    fetch.with_context(|| format!("{} could not be brought up to date", bare.display()))?;
    Ok(bare)
}

fn fetched(work_dir: &Path, repo_name: &str, cfg: &RepoConfig) -> Result<(PathBuf, Result<String>)> {
    let bare = work_dir.join(repo_name).join("repo.git");
    let url = origin_url(cfg)?;
    if !bare.exists() {
        if let Some(parent) = bare.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bare_s = bare.to_string_lossy().into_owned();
        git_with_auth(cfg, &["clone", "--bare", &url, &bare_s], None)?;
    }
    let at = bare.display();
    let kind = in_bare(cfg, &bare, &["rev-parse", "--is-bare-repository"]);
    let kind = kind.with_context(|| format!("{at} is not a usable clone: remove it and Drover clones again"))?;
    ensure!(kind.trim() == "true", "{at} is not a bare clone");
    keep_tracking_refs(cfg, &bare).with_context(|| format!("{at} can not keep its `origin/*` refs"))?;
    keep_origin(cfg, &bare, &url)
        .with_context(|| format!("{at} can not take the configured clone address as its origin"))?;
    let fetch = in_bare(cfg, &bare, &["fetch", "--prune", "origin", FETCH_BRANCHES]);
    if let Err(err) = &fetch {
        ensure!(!is_redirect(&format!("{err:#}")), "{err:#}");
    }
    ensure_lane_excludes(&bare);
    Ok((bare, fetch))
}

pub(crate) fn origin_url(cfg: &RepoConfig) -> Result<String> {
    let url = cfg.resolved_clone_url();
    let path = Path::new(&url);
    if path.is_relative() && path.exists() {
        return Ok(std::path::absolute(path)?.to_string_lossy().into_owned());
    }
    Ok(url)
}

fn keep_origin(cfg: &RepoConfig, bare: &Path, url: &str) -> Result<()> {
    const KEY: &str = "remote.origin.url";
    let git = |args: &[&str]| in_bare(cfg, bare, &[&["config", "--local"], args].concat());
    let ready = || git(&["--get-all", KEY]).is_ok_and(|set| set.trim_end_matches('\n') == url);
    settle(&ready, &|| git(&["--replace-all", KEY, url]))
}

fn in_bare(cfg: &RepoConfig, bare: &Path, args: &[&str]) -> Result<String> {
    git_with_auth(cfg, &[&["--git-dir=."], args].concat(), Some(bare))
}

fn keep_tracking_refs(cfg: &RepoConfig, bare: &Path) -> Result<()> {
    let git = |args: &[&str]| in_bare(cfg, bare, &[&["config", "--local"], args].concat());
    let set = |key: &str| git(&["--get-all", key]).unwrap_or_default();
    for key in ["fetch.prune", "remote.origin.prune"] {
        let ready = || set(key).trim() == "false";
        settle(&ready, &|| git(&["--replace-all", key, "false"]))?;
    }
    let key = "remote.origin.fetch";
    let ready = || set(key).lines().any(|spec| spec == FETCH_BRANCHES);
    let add = ["--fixed-value", "--replace-all", key, FETCH_BRANCHES, FETCH_BRANCHES];
    settle(&ready, &|| git(&add))
}

pub(super) fn settle(ready: &dyn Fn() -> bool, write: &dyn Fn() -> Result<String>) -> Result<()> {
    let mut failed = None;
    let settled = wait_within(CONFIG_WAIT, || {
        if !ready() {
            failed = write().err();
        }
        Ok::<_, anyhow::Error>((failed.is_none() || ready()).then_some(()))
    })?;
    match (settled, failed) {
        (None, Some(err)) => Err(err),
        _ => Ok(()),
    }
}

/// `origin/<integration>` could not be confirmed: a fault of this host, not of the PR or the machine that checks it.
#[derive(Debug)]
pub struct BaseMissing(String);

impl std::fmt::Display for BaseMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BaseMissing {}

pub(super) fn confirm_base(cfg: &RepoConfig, cwd: &Path, bounds: &Bounds<'_>) -> Result<()> {
    let branch = &cfg.integration;
    let base = format!("refs/remotes/origin/{branch}");
    let commit = format!("{base}^{{commit}}");
    let refspec = format!("+refs/heads/{branch}:{base}");
    let clock = Clock::start(
        bounds
            .limit
            .map_or(CONFIRM_LIMIT.into(), |limit| limit.at_most(CONFIRM_LIMIT)),
    );
    let stop = bounds.stop.unwrap_or(&|| false);
    let git = |args: &[&str]| git_until(cfg, args, cwd, clock.left()?, stop);
    let find = || git(&["rev-parse", "--verify", "--quiet", &commit]);
    let found = find().or_else(|err| {
        if err.is::<Stopped>() || is_timeout(&err) {
            return Err(err);
        }
        git(&["fetch", "--no-prune", "origin", &refspec])?;
        find()
    });
    let at = cwd.display();
    match found {
        Ok(_) => Ok(()),
        Err(err) if err.is::<Stopped>() => Err(err.context(format!("confirming `origin/{branch}`"))),
        Err(err) if is_timeout(&err) => {
            Err(BaseMissing(format!("`origin/{branch}` was not confirmed in {at}: {err:#}")).into())
        }
        Err(err) => Err(BaseMissing(format!(
            "`origin/{branch}` is missing in {at} and one fetch did not bring it back: {err:#}"
        ))
        .into()),
    }
}
