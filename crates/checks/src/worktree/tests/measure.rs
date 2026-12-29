use crate::config::RepoConfig;
use crate::git;
use crate::ratchet::recipe::Resolved;
use crate::scratch::ScratchDir;
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use anyhow::{bail, Context, Result};

const RECIPE: &str = "[[metric]]\nname = \"n\"\nunit = \"n\"\nbetter = \"lower\"\nmeasure = \"echo $LANE_SIZE\"\nruns = 1\nnoise_pct = 0\n";

#[test]
fn bug_150_the_measures_of_a_pr_check_get_the_environment_of_the_repo() -> Result<()> {
    let dir = ScratchDir::new("lab-env")?;
    let head = dir.join("issue-5");
    let recipes = head.join(crate::needs::path(crate::needs::Need::RatchetDir));
    std::fs::create_dir_all(&recipes)?;
    std::fs::write(recipes.join("shrink.toml"), RECIPE)?;
    let user = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    git::out(&head, &["init", "-q"])?;
    git::out(&head, &["add", "."])?;
    git::out(&head, &[&user[..], &["commit", "-qm", "init"]].concat())?;
    git::out(&head, &["update-ref", "refs/remotes/origin/staging", "HEAD"])?;

    let cfg = RepoConfig {
        integration: "staging".into(),
        env: [("LANE_SIZE".into(), "42".into())].into(),
        ..RepoConfig::default()
    };
    let manager = GitWorktreeManager {
        work_dir: dir.to_path_buf(),
    };
    let mut lab = manager.ratchet_lab(&cfg, &head, [].into()).context("no lab")?;
    let Resolved::Recipe { metrics, .. } = lab.resolve("shrink")? else {
        bail!("no recipe");
    };
    let metric = metrics.first().context("no metric")?;
    assert_eq!(lab.ab(metric)?, (vec![42.0], vec![42.0]));
    Ok(())
}
