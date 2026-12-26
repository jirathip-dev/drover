use crate::process::path_eq_or_inside;
use std::path::{Path, PathBuf};

pub(crate) fn worktree_gitdir(wt_path: &Path) -> Option<PathBuf> {
    let dot_git = wt_path.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if !meta.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    let p = PathBuf::from(target);
    Some(if p.is_absolute() { p } else { wt_path.join(p) })
}

pub(crate) fn is_live_cwd(live_cwds: &[PathBuf], wt: &Path) -> bool {
    live_cwds.iter().any(|cwd| path_eq_or_inside(cwd, wt))
}

pub(crate) fn prune_git_worktrees(base_clone: &Path) {
    if base_clone.exists() {
        crate::git::ok(base_clone, &["worktree", "prune"]);
    }
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> Option<String> {
    crate::git::raw(dir, args).ok()
}

pub(crate) fn worktree_hold(wt: &Path, merged_head: Option<&str>) -> Option<String> {
    let Some(status) = git(
        wt,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    ) else {
        return Some("not a readable git worktree".into());
    };
    if !status.trim().is_empty() {
        return Some("uncommitted changes".into());
    }
    let Some(tagged) = git(wt, &["--no-optional-locks", "ls-files", "-v", "-z"]) else {
        return Some("unreadable index, so could not check hidden edits".into());
    };
    if tagged
        .split('\0')
        .filter_map(|entry| entry.chars().next())
        .any(|tag| tag == 'S' || tag.is_ascii_lowercase())
    {
        return Some("tracked files marked assume-unchanged or skip-worktree may hide uncommitted edits".into());
    }
    if git(wt, &["remote", "get-url", "origin"]).is_none() {
        return Some("no `origin` remote, so could not check unpushed commits".into());
    }
    let Some(unpushed) = git(wt, &["rev-list", "--count", "HEAD", "--not", "--remotes=origin"])
        .and_then(|n| n.trim().parse::<u64>().ok())
    else {
        return Some("unreadable history, so could not check unpushed commits".into());
    };
    if unpushed == 0 {
        return None;
    }
    let head = git(wt, &["rev-parse", "HEAD"]).map(|h| h.trim().to_string());
    if merged_head.is_some_and(|m| !m.is_empty() && head.as_deref() == Some(m)) {
        return None;
    }
    Some(format!("{unpushed} commit(s) not on origin"))
}
