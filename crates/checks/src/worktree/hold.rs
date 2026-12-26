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

pub fn is_live_cwd(live_cwds: &[PathBuf], wt: &Path) -> bool {
    live_cwds.iter().any(|cwd| path_eq_or_inside(cwd, wt))
}

pub fn prune_git_worktrees(base_clone: &Path) {
    if base_clone.exists() {
        crate::git::ok(base_clone, &["worktree", "prune"]);
    }
}

pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    crate::git::raw(dir, args).ok()
}

pub fn worktree_hold(wt: &Path, merged_head: Option<&str>) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use super::worktree_hold;
    use anyhow::Result;
    use drover_store::test_support::test_git as git;

    #[test]
    fn worktree_hold_fails_closed_when_unpushed_work_cant_be_checked() -> Result<()> {
        let root = std::env::temp_dir().join(format!("drv-clean-hold-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let wt = root.join("wt");
        std::fs::create_dir_all(&wt)?;
        git(&wt, &["init", "-b", "main"])?;
        git(&wt, &["commit", "--allow-empty", "-m", "local only"])?;
        let hold = worktree_hold(&wt, None);
        assert!(
            hold.as_deref().is_some_and(|w| w.contains("could not check")),
            "no origin remote: {hold:?}"
        );

        let unborn = root.join("unborn");
        std::fs::create_dir_all(&unborn)?;
        git(&unborn, &["init", "-b", "main"])?;
        git(
            &unborn,
            &["remote", "add", "origin", &root.join("nowhere").to_string_lossy()],
        )?;
        let hold = worktree_hold(&unborn, None);
        assert!(
            hold.as_deref().is_some_and(|w| w.contains("could not check")),
            "unreadable HEAD: {hold:?}"
        );
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn worktree_hold_releases_a_squash_merged_head_once_its_branch_is_pruned() -> Result<()> {
        let root = std::env::temp_dir().join(format!("drv-clean-squash-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let origin = root.join("origin.git");
        let wt = root.join("wt");
        std::fs::create_dir_all(&origin)?;
        std::fs::create_dir_all(&wt)?;
        git(&origin, &["init", "--bare", "-b", "staging"])?;
        git(&wt, &["init", "-b", "staging"])?;
        git(&wt, &["remote", "add", "origin", &origin.to_string_lossy()])?;
        git(&wt, &["commit", "--allow-empty", "-m", "base"])?;
        git(&wt, &["push", "origin", "staging"])?;
        git(&wt, &["commit", "--allow-empty", "-m", "the fix"])?;
        let head = git(&wt, &["rev-parse", "HEAD"])?.trim().to_string();

        let hold = worktree_hold(&wt, None);
        assert!(
            hold.as_deref().is_some_and(|w| w.contains("1 commit(s) not on origin")),
            "{hold:?}"
        );
        assert_eq!(worktree_hold(&wt, Some(&head)), None, "the merged head is on the host");
        assert!(
            worktree_hold(&wt, Some("0123abc")).is_some(),
            "another head is still held"
        );
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn worktree_hold_keeps_edits_hidden_by_index_flags() -> Result<()> {
        let root = std::env::temp_dir().join(format!("drv-clean-hidden-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let origin = root.join("origin.git");
        let wt = root.join("wt");
        std::fs::create_dir_all(&origin)?;
        std::fs::create_dir_all(&wt)?;
        git(&origin, &["init", "--bare", "-b", "staging"])?;
        git(&wt, &["init", "-b", "staging"])?;
        git(&wt, &["remote", "add", "origin", &origin.to_string_lossy()])?;
        std::fs::write(wt.join("a.txt"), "base\n")?;
        std::fs::write(wt.join("b.txt"), "base\n")?;
        git(&wt, &["add", "."])?;
        git(&wt, &["commit", "-m", "base"])?;
        git(&wt, &["push", "origin", "staging"])?;
        assert_eq!(worktree_hold(&wt, None), None, "clean and pushed");

        for (flag, file) in [("--assume-unchanged", "a.txt"), ("--skip-worktree", "b.txt")] {
            git(&wt, &["update-index", flag, file])?;
            std::fs::write(wt.join(file), "local edit\n")?;
            let status = git(&wt, &["status", "--porcelain"])?;
            assert!(status.trim().is_empty(), "git status hides the {flag} edit: {status:?}");
            let hold = worktree_hold(&wt, None);
            assert!(
                hold.as_deref()
                    .is_some_and(|w| w.contains("assume-unchanged or skip-worktree")),
                "{flag}: {hold:?}"
            );
            git(&wt, &["update-index", &flag.replacen("--", "--no-", 1), file])?;
            git(&wt, &["checkout", "--", file])?;
            assert_eq!(worktree_hold(&wt, None), None, "{flag} cleared");
        }
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
