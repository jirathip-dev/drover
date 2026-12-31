use crate::test_support::{git, init_git_fixture, push_change};
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use anyhow::Result;

const OLD: &str = "drover/issue-9";
const FRESH: &str = "drover/issue-9-fresh-2";

#[test]
fn bug_361_a_checkout_moves_to_a_new_branch_only_when_no_work_is_lost() -> Result<()> {
    let (tmp, seed, work_dir, cfg) = init_git_fixture("fresh-branch")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let head = push_change(&seed, OLD, &base, "b.txt", "one\n")?;
    let wm = GitWorktreeManager { work_dir };
    let wt = wm.prepare("demo", &cfg, 9, OLD)?;
    let at = |branch: &str| -> Result<(String, String)> {
        wm.prepare("demo", &cfg, 9, branch)?;
        Ok((
            git(&wt, &["branch", "--show-current"])?,
            git(&wt, &["rev-parse", "HEAD"])?,
        ))
    };
    let commit = |name: &str| -> Result<String> {
        std::fs::write(wt.join(name), "local\n")?;
        git(&wt, &["add", name])?;
        git(&wt, &["commit", "-q", "-m", name])?;
        git(&wt, &["rev-parse", "HEAD"])
    };

    std::fs::write(wt.join("b.txt"), "edited\n")?;
    assert_eq!(at(FRESH)?, (OLD.into(), head.clone()));
    assert_eq!(std::fs::read_to_string(wt.join("b.txt"))?, "edited\n");
    git(&wt, &["checkout", "-q", "--", "b.txt"])?;

    let unpublished = commit("c.txt")?;
    assert_eq!(at(FRESH)?, (FRESH.into(), base.clone()));
    assert_eq!(git(&wt, &["rev-parse", OLD])?, unpublished);

    let started = commit("d.txt")?;
    assert_eq!(at(FRESH)?, (FRESH.into(), started.clone()));
    git(&wt, &["checkout", "-q", "--detach", &head])?;
    assert_eq!(at(FRESH)?, (String::new(), head.clone()));
    assert_eq!(git(&wt, &["rev-parse", FRESH])?, started);

    let loose = commit("e.txt")?;
    assert_eq!(at("drover/issue-9-fresh-3")?, (String::new(), loose));
    git(&wt, &["checkout", "-q", "--detach", &head])?;
    assert_eq!(at("drover/issue-9-fresh-3")?, ("drover/issue-9-fresh-3".into(), base));
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}
