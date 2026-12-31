use crate::config::RepoConfig;
use crate::test_support::{
    clear_marker, git, init_git_fixture, plant_marker, push_change, running_editor, PENDING_MARKERS,
};
use crate::worktree::manager::WorktreeManager;
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

#[test]
fn git_repair_recreates_a_missing_or_dangling_pointer_without_overwriting_dirty_work() -> Result<()> {
    use crate::worktree::ensure_issue_worktree;
    let (_tmp, seed, work, cfg) = init_git_fixture("repair")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base")?;
    let branch = "issue-1";
    let head = push_change(&seed, branch, &base, "a.txt", "pushed")?;
    let prepare = || ensure_issue_worktree(&work, "demo", &cfg, 1, branch);
    let wt = prepare()?.worktree;
    std::fs::write(wt.join("a.txt"), "dirty")?;
    prepare()?;
    assert_eq!(std::fs::read_to_string(wt.join("a.txt"))?, "dirty");
    git(&wt, &["add", "a.txt"])?;
    git(&wt, &["commit", "-qm", "unpublished edit"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    std::fs::write(wt.join("a.txt"), "staged only")?;
    git(&wt, &["add", "a.txt"])?;
    std::fs::write(wt.join("a.txt"), "more edits")?;
    let admin = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])?);
    std::fs::write(admin.join("locked"), "keep")?;
    std::fs::remove_file(wt.join(".git"))?;
    assert!(prepare().is_err());
    assert!(!work.join("demo/recovered-1-1").exists());
    std::fs::remove_file(admin.join("locked"))?;
    for broken in [None, Some("gitdir: ../missing\n"), Some("invalid\n")] {
        if let Some(pointer) = broken {
            std::fs::write(wt.join(".git"), pointer)?;
        }
        let paths = prepare()?;
        assert_eq!(git(&paths.worktree, &["rev-parse", "HEAD"])?, head);
        assert_eq!(git(&paths.worktree, &["status", "--porcelain"])?, "");
        assert_eq!(git(&paths.worktree, &["branch", "--show-current"])?, branch);
        assert_eq!(std::fs::read_to_string(wt.join("a.txt"))?, "pushed");
    }
    let repo = work.join("demo/repo.git");
    assert_eq!(git(&repo, &["rev-parse", "refs/drover/recovered-1-1"])?, local);
    assert_eq!(
        git(&repo, &["show", "refs/drover/recovered-1-1-index:a.txt"])?,
        "staged only"
    );
    let index = work.join("demo/recovered-1-1/index");
    let staged = std::process::Command::new("git")
        .current_dir(&repo)
        .env("GIT_INDEX_FILE", index)
        .args(["show", ":a.txt"])
        .output()?;
    assert_eq!(staged.stdout, b"staged only");
    assert_eq!(
        std::fs::read_to_string(work.join("demo/recovered-1-1/checkout/a.txt"))?,
        "more edits"
    );
    Ok(())
}

#[test]
fn git_repair_refuses_another_worktrees_index_or_an_unrelated_repo() -> Result<()> {
    use crate::worktree::ensure_issue_worktree;
    let (_tmp, seed, work, cfg) = init_git_fixture("foreign")?;
    push_change(&seed, "staging", "", "a.txt", "base")?;
    let first = ensure_issue_worktree(&work, "demo", &cfg, 1, "issue-1")?.worktree;
    let second = work.join("demo/issue-2");
    std::fs::create_dir(&second)?;
    std::fs::copy(first.join(".git"), second.join(".git"))?;
    let prepare = || ensure_issue_worktree(&work, "demo", &cfg, 2, "issue-2");
    assert!(prepare().is_err());
    assert_eq!(git(&first, &["branch", "--show-current"])?, "issue-1");
    std::fs::remove_file(second.join(".git"))?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(first.join(".git"), second.join(".git"))?;
        assert!(prepare().is_err());
        std::fs::remove_file(second.join(".git"))?;
    }
    git(&second, &["init", "-q"])?;
    assert!(prepare().is_err());
    assert!(second.join(".git").is_dir());
    assert!(!work.join("demo/recovered-2-1").exists());
    Ok(())
}

#[test]
fn git_repair_requires_a_lane_check_even_for_direct_manager_calls() -> Result<()> {
    use crate::worktree::manager::GitWorktreeManager;
    let (_tmp, seed, work, cfg) = init_git_fixture("repair-manager")?;
    let head = push_change(&seed, "staging", "", "a.txt", "base")?;
    let manager = GitWorktreeManager { work_dir: work };
    let wt = manager.prepare("demo", &cfg, 1, "issue-1")?;
    std::fs::remove_file(wt.join(".git"))?;
    std::fs::write(wt.join("a.txt"), "still in use")?;
    assert!(manager.prepare("demo", &cfg, 1, "issue-1").is_err());
    assert!(manager.update("demo", &cfg, 1, "issue-1", &head).is_err());
    assert!(!wt.join(".git").exists());
    assert_eq!(std::fs::read_to_string(wt.join("a.txt"))?, "still in use");
    Ok(())
}

#[test]
fn bug_154_damaged_worktree_recovery_requires_idleness_and_preserves_work() -> Result<()> {
    use crate::model::LaneInfo;
    use crate::shed::FakeLaneRunner;
    use crate::worktree::manager::GitWorktreeManager;

    let (_tmp, seed, work, cfg) = init_git_fixture("bug-154")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let head = push_change(&seed, "drover/issue-154", &base, "a.txt", "pushed\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    let wt = wm.prepare("demo", &cfg, 154, "drover/issue-154")?;

    std::fs::write(wt.join("a.txt"), "unsaved-local")?;
    std::fs::remove_file(wt.join(".git"))?;
    assert!(wm.prepare("demo", &cfg, 154, "drover/issue-154").is_err());

    let lanes = FakeLaneRunner::new();
    lanes.with_state(|s| {
        s.lanes.insert(
            "drv-demo-154-impl".into(),
            LaneInfo {
                name: "drv-demo-154-impl".into(),
                repo: Some("demo".into()),
                issue: Some(154),
                cwd: wt.display().to_string(),
                state: "working".into(),
                ..LaneInfo::default()
            },
        );
    })?;
    assert!(wm
        .prepare_for_lane("demo", &cfg, 154, "drover/issue-154", &lanes)
        .is_err());

    lanes.with_state(|s| {
        if let Some(l) = s.lanes.get_mut("drv-demo-154-impl") {
            l.state = "done".into();
        }
    })?;
    for broken in [None, Some("gitdir: ../missing\n"), Some("not-a-gitdir\n")] {
        if let Some(content) = broken {
            std::fs::write(wt.join(".git"), content)?;
        }
        let (repaired, saved) = wm.prepare_for_lane("demo", &cfg, 154, "drover/issue-154", &lanes)?;
        assert_eq!(repaired, wt);
        assert!(saved.is_some(), "expected saved recovery dir for {broken:?}");
        assert_eq!(git(&repaired, &["rev-parse", "HEAD"])?, head);
    }
    assert_eq!(
        std::fs::read_to_string(work.join("demo/recovered-154-1/checkout/a.txt"))?,
        "unsaved-local"
    );

    Ok(())
}

#[test]
fn checkout_preparation_fast_forwards_an_ancestor_tip_but_keeps_unpushed_commits() -> Result<()> {
    use crate::worktree::manager::GitWorktreeManager;
    use crate::worktree::unpushed_commits;
    let (_tmp, seed, work, cfg) = init_git_fixture("unpushed-tip")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let first = push_change(&seed, "drover/issue-9", &base, "b.txt", "one\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    assert!(!unpushed_commits(&cfg, &wt, "drover/issue-9")?);
    assert!(!unpushed_commits(&cfg, &wt, "drover/missing")?);
    let second = push_change(&seed, "drover/issue-9", "", "b.txt", "two\n")?;
    assert_ne!(first, second);
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, second);
    std::fs::write(wt.join("c.txt"), "local\n")?;
    git(&wt, &["add", "c.txt"])?;
    git(&wt, &["commit", "-q", "-m", "local work"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    push_change(&seed, "drover/issue-9", "", "b.txt", "three\n")?;
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    assert!(unpushed_commits(&cfg, &wt, "drover/issue-9")?);
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, local);
    Ok(())
}

#[test]
fn pending_operation_reports_each_marker_in_a_linked_worktree() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("update-op-markers")?;
    let (main, wt) = (tmp.join("main"), tmp.join("wt"));
    std::fs::create_dir_all(&main)?;
    git(&main, &["init", "-q", "-b", "staging"])?;
    git(&main, &["commit", "-q", "--allow-empty", "-m", "base"])?;
    git(
        &main,
        &["worktree", "add", "-q", "-b", "issue-1", &wt.to_string_lossy()],
    )?;
    let head = git(&wt, &["rev-parse", "HEAD"])?;
    let admin = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])?);
    let cfg = RepoConfig::default();
    assert_eq!(crate::worktree::pending_operation(&cfg, &wt)?, None);
    for marker in PENDING_MARKERS {
        let (token, directory) = plant_marker(&admin, marker, &head)?;
        assert_eq!(crate::worktree::pending_operation(&cfg, &wt)?, Some(marker), "{marker}");
        clear_marker(&token, directory, &head)?;
        assert_eq!(crate::worktree::pending_operation(&cfg, &wt)?, None, "{marker}");
    }
    Ok(())
}

#[test]
fn issue_589_a_new_file_in_a_new_folder_is_named_whatever_git_status_is_set_to_show() -> Result<()> {
    use crate::worktree::{edited_files, is_dirty, manager::GitWorktreeManager, Bounds};
    let tmp = crate::scratch::ScratchDir::new("untracked")?;
    git(&tmp, &["init", "-q", "-b", "staging"])?;
    git(&tmp, &["commit", "-q", "--allow-empty", "-m", "base"])?;
    std::fs::create_dir(tmp.join("proptest-regressions"))?;
    std::fs::write(tmp.join("proptest-regressions/laws.txt"), "case")?;
    let cfg = RepoConfig::default();
    let trees = GitWorktreeManager {
        work_dir: tmp.to_path_buf(),
    };
    for shown in [None, Some("no"), Some("normal")] {
        if let Some(shown) = shown {
            git(&tmp, &["config", "status.showUntrackedFiles", shown])?;
        }
        let bounds = Bounds {
            limit: None,
            stop: None,
            hold: None,
            keep: None,
        };
        let seen = trees.checkout_within(&cfg, &tmp, &bounds)?;
        assert_eq!(seen.edited, ["proptest-regressions/laws.txt"], "{shown:?}");
        assert_eq!(seen.dirty, Some(true), "{shown:?}");
        assert_eq!(edited_files(&cfg, &tmp)?, seen.edited, "{shown:?}");
        assert!(is_dirty(&cfg, &tmp)?, "{shown:?}");
    }
    Ok(())
}

#[test]
fn preparation_never_moves_a_clean_checkout_under_a_live_editor() -> Result<()> {
    use crate::shed::FakeLaneRunner;
    use crate::worktree::manager::GitWorktreeManager;
    let (_tmp, seed, work, cfg) = init_git_fixture("move-editor")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let first = push_change(&seed, "drover/issue-9", &base, "b.txt", "one\n")?;
    let wm = GitWorktreeManager { work_dir: work };
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    let second = push_change(&seed, "drover/issue-9", "", "b.txt", "two\n")?;
    let lanes = FakeLaneRunner::new();
    running_editor(&lanes, &wt)?;
    let err = wm
        .prepare_for_lane("demo", &cfg, 9, "drover/issue-9", &lanes)
        .err()
        .ok_or_else(|| anyhow!("moved a checkout under a live editor"))?;
    assert!(err.to_string().contains("move deferred while editor"), "{err}");
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, first);
    lanes.with_state(|s| s.lanes.remove("editor"))?;
    let (wt, _) = wm.prepare_for_lane("demo", &cfg, 9, "drover/issue-9", &lanes)?;
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, second);
    Ok(())
}

#[test]
fn rebuilding_a_removed_checkout_refuses_an_unpublished_branch_tip_but_repairs_keep_a_backup() -> Result<()> {
    use crate::shed::FakeLaneRunner;
    use crate::worktree::manager::GitWorktreeManager;
    let (_tmp, seed, work, cfg) = init_git_fixture("removed-tip")?;
    let start = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    push_change(&seed, "drover/issue-9", &start, "b.txt", "one\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    let bare = work.join("demo/repo.git");
    let lanes = FakeLaneRunner::new();
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    std::fs::write(wt.join("c.txt"), "local\n")?;
    git(&wt, &["add", "c.txt"])?;
    git(&wt, &["commit", "-q", "-m", "local work"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    let tip = || git(&bare, &["rev-parse", "refs/heads/drover/issue-9"]);
    std::fs::write(wt.join(".git"), "gitdir: ../missing\n")?;
    let (wt, saved) = wm.prepare_for_lane("demo", &cfg, 9, "drover/issue-9", &lanes)?;
    assert!(saved.is_some());
    assert_eq!(git(&bare, &["rev-parse", "refs/drover/recovered-9-1"])?, local);
    git(&wt, &["reset", "-q", "--hard", &local])?;
    git(&bare, &["worktree", "remove", "--force", &wt.display().to_string()])?;
    let err = wm
        .prepare_for_lane("demo", &cfg, 9, "drover/issue-9", &lanes)
        .err()
        .ok_or_else(|| anyhow!("rebuilt over an unpublished branch tip"))?;
    assert!(err.to_string().contains("commits no remote has"), "{err}");
    assert_eq!(tip()?, local);
    assert!(!wt.exists());
    Ok(())
}

#[test]
fn work_arriving_during_the_lane_lookup_is_rechecked_before_any_checkout_moves() -> Result<()> {
    use crate::worktree::{prepare_issue, Change};
    let branch = "drover/issue-9";
    let (_tmp, seed, work, cfg) = init_git_fixture("lookup-race")?;
    let start = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let first = push_change(&seed, branch, &start, "b.txt", "one\n")?;
    let bare = work.join("demo/repo.git");
    let prepare = |hook: &dyn Fn(&Path, Change) -> Result<()>| {
        prepare_issue(&work, "demo", &cfg, 9, branch, |wt, change| hook(wt, change))
            .map(|(p, saved)| (p.worktree, saved))
    };
    let (wt, _) = prepare(&|_, _| Ok(()))?;
    std::fs::write(wt.join("c.txt"), "local\n")?;
    git(&wt, &["add", "c.txt"])?;
    git(&wt, &["commit", "-q", "-m", "local work"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    git(&wt, &["reset", "-q", "--hard", &first])?;
    push_change(&seed, branch, "", "b.txt", "two\n")?;
    let (wt, _) = prepare(&|wt, change| {
        if change == Change::Move {
            std::fs::write(wt.join("d.txt"), "editor\n")?;
            git(wt, &["add", "d.txt"])?;
            git(wt, &["commit", "-q", "-m", "editor work"])?;
        }
        Ok(())
    })?;
    assert_eq!(git(&wt, &["log", "-1", "--format=%s"])?, "editor work");
    git(&wt, &["reset", "-q", "--hard", &first])?;
    let marker = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])?).join("CHERRY_PICK_HEAD");
    let (wt, _) = prepare(&|_, change| {
        if change == Change::Move {
            std::fs::write(&marker, format!("{local}\n"))?;
        }
        Ok(())
    })?;
    assert!(marker.exists());
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, first);
    std::fs::remove_file(&marker)?;
    let set_tip = |_: &Path, change: Change| -> Result<()> {
        if change == Change::Create {
            git(&bare, &["update-ref", &format!("refs/heads/{branch}"), &local])?;
        }
        Ok(())
    };
    std::fs::write(wt.join(".git"), "gitdir: ../missing\n")?;
    let err = prepare(&set_tip)
        .err()
        .ok_or_else(|| anyhow!("repair reset an unsaved tip"))?;
    assert!(err.to_string().contains("commits no remote has"), "{err}");
    assert_eq!(git(&bare, &["rev-parse", &format!("refs/heads/{branch}")])?, local);
    git(&bare, &["update-ref", &format!("refs/heads/{branch}"), &first])?;
    let err = prepare(&set_tip)
        .err()
        .ok_or_else(|| anyhow!("rebuild reset an unpublished tip"))?;
    assert!(err.to_string().contains("commits no remote has"), "{err}");
    assert_eq!(git(&bare, &["rev-parse", &format!("refs/heads/{branch}")])?, local);
    assert!(!wt.exists());
    Ok(())
}
