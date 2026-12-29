use super::evict::{Candidate, Eviction, Trash, Verdict};
use super::usage::has_recent_mtime;
use super::{elsewhere, real_dir, Inventory, Live};
use crate::config::Config;
use crate::db::StoreAccess;
use crate::process::path_eq_or_inside;
use crate::worktree::hold::{is_live_cwd, prune_git_worktrees, worktree_gitdir, worktree_hold};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const ACTIVE_GRACE_SECS: u64 = 3600;

/// Check one candidate again, right before it goes, and move it into `trash` when nothing uses it.
pub fn evict<L: Into<Live>>(
    cfg: &Config,
    store: StoreAccess<'_>,
    lanes: impl FnOnce() -> Option<L>,
    candidate: &Candidate,
    trash: &mut Trash,
) -> Result<Verdict> {
    let Candidate { base, path, kind } = candidate;
    let unknown = || Ok(Verdict::held("not a checkout Drover manages"));
    let Some(root) = base.parent() else { return unknown() };
    let Some(repo) = root.file_name().and_then(|n| n.to_str()) else {
        return unknown();
    };
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return unknown();
    };
    if cfg.work_dir.join(repo) != root || !real_dir(root) || !real_dir(path) {
        return unknown();
    }
    let Some(paths) = lanes() else {
        return Ok(Verdict::held("live lanes or checks could not be listed"));
    };
    let inventory = Inventory::load(cfg, store, paths)?;
    if *kind == Eviction::Elsewhere {
        let unfit = elsewhere::unfit(candidate, &inventory);
        return Ok(unfit.unwrap_or_else(|| elsewhere::discard(candidate, trash)));
    }
    if inventory.in_use(path, name) {
        return Ok(Verdict::InUse);
    }
    let hold = match kind {
        Eviction::Har(n) => {
            let owner = format!("issue-{n}");
            let wt = root.join(&owner);
            if wt.try_exists()? || inventory.in_use(&wt, &owner) {
                return Ok(Verdict::InUse);
            }
            None
        }
        Eviction::Subagent => {
            if claude_worktree_is_live(root, base, path, &inventory.protected, SystemTime::now()) {
                return Ok(Verdict::InUse);
            }
            worktree_hold(path, None)
        }
        Eviction::Orphan(n) if inventory.active.contains(&(repo.to_string(), *n)) => return Ok(Verdict::InUse),
        Eviction::Budget | Eviction::Job | Eviction::Orphan(_) => inventory.hold(base, path),
        Eviction::Merged(_) => inventory.merged_hold(base, path),
        Eviction::Output(_) => inventory.output_hold(base, path),
        Eviction::Elsewhere => return unknown(),
    };
    let merged = inventory.is_merged(path);
    let hold = hold.or_else(|| merged.then(|| super::merged::busy(path))?.map(Into::into));
    Ok(hold.map_or_else(|| candidate.discard_owned(merged, trash), Verdict::Held))
}

/// Remove a finished checkout and its captures while holding its Cargo locks. The error says why it was kept.
pub fn remove_checkout(base: &Path, wt: &Path, merged: bool) -> Result<(), &'static str> {
    if let Some(why) = merged.then(|| super::merged::busy(wt)).flatten() {
        return Err(why);
    }
    let _locks = super::evict::claim(wt, merged)?;
    if base.exists() {
        crate::git::ok(base, &["worktree", "remove", "--force", &wt.to_string_lossy()]);
    }
    if wt.exists() {
        drop(std::fs::remove_dir_all(wt));
    }
    if let Some(har) = super::evict::har_sibling(wt) {
        drop(std::fs::remove_dir_all(har));
    }
    prune_git_worktrees(base);
    if wt.exists() {
        return Err("the folder is still there");
    }
    Ok(())
}

pub fn claude_worktree_is_live(
    repo_path: &Path,
    base_clone: &Path,
    wt_path: &Path,
    live_cwds: &[PathBuf],
    now: SystemTime,
) -> bool {
    if is_live_cwd(live_cwds, wt_path) {
        return true;
    }
    let claude_root = base_clone.join(".claude").join("worktrees");
    let repo_has_live_parent = live_cwds
        .iter()
        .any(|cwd| path_eq_or_inside(cwd, repo_path) && !path_eq_or_inside(cwd, &claude_root));
    if !repo_has_live_parent {
        return false;
    }
    if has_recent_mtime(wt_path, now, ACTIVE_GRACE_SECS) != Some(false) {
        return true;
    }
    if let Some(gitdir) = worktree_gitdir(wt_path) {
        if gitdir.is_dir() && has_recent_mtime(&gitdir, now, ACTIVE_GRACE_SECS) != Some(false) {
            return true;
        }
    }
    false
}
