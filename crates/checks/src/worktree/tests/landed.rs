use crate::config::RepoConfig;
use crate::test_support::{git, init_git_fixture, push_change, sha};
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use crate::worktree::NothingLeft;
use anyhow::{Context, Result};

#[test]
fn bug_361_only_work_that_staging_has_leaves_nothing_and_its_commit_is_named() -> Result<()> {
    let (tmp, seed, work_dir, cfg) = init_git_fixture("nothing-left")?;
    let wm = GitWorktreeManager { work_dir };
    let left = |head: &str| wm.nothing_left("demo", &cfg, head);
    let base = push_change(&seed, "staging", "", "list.txt", "one\n2\n3\n4\n5\n6\n7\nten\n")?;
    let head = push_change(&seed, "pr", &base, "list.txt", "ONE\n2\n3\n4\n5\n6\n7\nten\n")?;
    assert_eq!(left(&head)?, None);
    let unchanged = NothingLeft {
        base: base.clone(),
        landing: None,
    };
    assert_eq!(left(&base)?, Some(unchanged));
    assert!(left(&sha('f')).is_err() && left("--help").is_err());

    push_change(&seed, "staging", &base, "list.txt", "one\n2\n3\n4\n5\n6\n7\nTEN\n")?;
    assert_eq!(left(&head)?, None);
    let landing = push_change(&seed, "staging", "", "list.txt", "ONE\n2\n3\n4\n5\n6\n7\nTEN\n")?;
    push_change(&seed, "staging", "", "list.txt", "ONE\n2\n3\n4\n5\n6\n7\nTEN\nmore\n")?;
    let found = left(&head)?.and_then(|l| l.landing);
    let found = found.map(|l| (l.sha, l.title));
    assert_eq!(found, Some((landing, "staging: list.txt".into())));

    push_change(&seed, "staging", "", "list.txt", "one\n2\n3\n4\n5\n6\n7\nTEN\nmore\n")?;
    assert_eq!(left(&head)?, None);
    let gone = RepoConfig {
        integration: "gone".into(),
        ..cfg.clone()
    };
    assert!(wm.nothing_left("demo", &gone, &head).is_err());
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn bug_361_a_landing_known_only_from_before_a_failed_fetch_is_not_trusted() -> Result<()> {
    let (tmp, seed, work_dir, cfg) = init_git_fixture("nothing-left-unread")?;
    let wm = GitWorktreeManager { work_dir };
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let head = push_change(&seed, "pr", &base, "a.txt", "work\n")?;
    push_change(&seed, "staging", &base, "a.txt", "work\n")?;
    assert!(wm.nothing_left("demo", &cfg, &head)?.is_some());
    push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let (origin, away) = (tmp.join("origin.git"), tmp.join("away.git"));
    std::fs::rename(&origin, &away)?;
    let unread = wm.nothing_left("demo", &cfg, &head).err().map(|e| format!("{e:#}"));
    assert!(unread.is_some_and(|e| e.contains("could not be brought up to date")));
    std::fs::rename(&away, &origin)?;
    assert_eq!(wm.nothing_left("demo", &cfg, &head)?, None);
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn bug_361_an_updated_pr_says_when_staging_no_longer_has_all_of_its_work() -> Result<()> {
    let (_tmp, seed, work_dir, cfg) = init_git_fixture("kept")?;
    let wm = GitWorktreeManager { work_dir };
    let base = push_change(&seed, "staging", "", "list.txt", "1\n2\n3\n4\n5\n")?;
    push_change(&seed, "pr", &base, "list.txt", "1\ntwo\n3\n4\n5\nmine\n")?;
    let asked = push_change(&seed, "staging", &base, "list.txt", "1\ntwo\n3\n4\n5\nmine\n")?;
    git(&seed, &["checkout", "-q", "pr"])?;
    git(&seed, &["merge", "-q", "--no-edit", "staging"])?;
    git(&seed, &["push", "-q", "origin", "pr"])?;
    let head = git(&seed, &["rev-parse", "HEAD"])?;
    for (file, text, whole) in [
        ("other.txt", "other\n", Some(true)),
        ("list.txt", "1\n2\n3\n4\n5\n", Some(false)),
    ] {
        let now = push_change(&seed, "staging", &asked, file, text)?;
        let left = wm.nothing_left("demo", &cfg, &head)?.context(file)?;
        assert_eq!((left.base, left.landing.map(|l| l.whole)), (now, whole), "{file}");
    }
    Ok(())
}
