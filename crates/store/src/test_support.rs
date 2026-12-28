use crate::model::{IssueStage, QueueEntry, WorkflowState};
use anyhow::Result;
use std::path::{Path, PathBuf};

#[must_use]
pub fn queue_entry(repo: &str, issue: u64, position: i64, stage: IssueStage) -> QueueEntry {
    QueueEntry {
        repo: repo.into(),
        issue,
        position,
        stage,
        round: 0,
        blocked_by: vec![],
        lane: None,
        pr_number: None,
        pr_url: None,
        pr_draft: false,
        issue_url: None,
        title: None,
        head_sha: None,
        failed_heads: vec![],
        last_verdict: None,
        waiting: None,
        updated_at: 0,
        workflow: WorkflowState::default(),
        claimed_by: None,
        claimed_until: None,
        batch: None,
        checks_alone: None,
        check: None,
        bundle: None,
    }
}

pub fn test_git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("git")
        .env("GIT_CONFIG_GLOBAL", test_git_config())
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn test_git_config() -> &'static Path {
    static CFG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        let path = std::env::temp_dir().join(format!("drover-test-gitconfig-{}", std::process::id()));
        let body = concat!(
            "[core]\n\tfsync = none\n",
            "[user]\n\tuseConfigOnly = true\n",
            "[gc]\n\tauto = 0\n\tautoDetach = false\n",
            "[maintenance]\n\tauto = false\n\tautoDetach = false\n",
            "[receive]\n\tautogc = false\n",
        );
        if std::fs::write(&path, body).is_ok() {
            path
        } else {
            PathBuf::from("/dev/null")
        }
    })
    .as_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_git_config_disables_detached_maintenance_autogc_and_guessed_identity() -> Result<()> {
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", test_git_config())
            .args(["config", "--list"])
            .output()?;
        anyhow::ensure!(out.status.success(), "git config --list failed");
        let text = String::from_utf8_lossy(&out.stdout);
        for expected in [
            "core.fsync=none",
            "user.useconfigonly=true",
            "gc.auto=0",
            "maintenance.auto=false",
            "receive.autogc=false",
        ] {
            assert!(text.contains(expected), "missing {expected} in:\n{text}");
        }
        Ok(())
    }
}
