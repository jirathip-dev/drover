use crate::config::RepoConfig;
use crate::db::Store;
use crate::host::RepoHost;
use crate::model::{HostPr, IssueStage, QueueEntry, WorkflowState};
use crate::shed::LaneRunner;
use crate::worktree::manager::WorktreeManager;
use anyhow::Result;

pub fn drive_demo(
    cfg: &RepoConfig,
    store: &Store,
    host: &dyn RepoHost,
    lanes: &dyn LaneRunner,
    worktrees: &dyn WorktreeManager,
) -> Result<crate::drive::DriveReport> {
    crate::drive::drive_repo("demo", cfg, store, host, lanes, worktrees, "daemon")
}

pub fn sample_entry(issue: u64, stage: IssueStage) -> QueueEntry {
    QueueEntry {
        repo: "demo".into(),
        issue,
        position: i64::try_from(issue).unwrap_or(0),
        stage,
        round: 0,
        blocked_by: vec![],
        lane: None,
        pr_number: None,
        pr_url: None,
        pr_draft: false,
        issue_url: None,
        title: Some(format!("Issue {issue}")),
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

pub fn green_pr(sha: &str) -> HostPr {
    HostPr {
        number: 70,
        issue: Some(7),
        title: "Fix #7".into(),
        body: String::new(),
        state: "open".into(),
        head_branch: "drover/issue-7".into(),
        head_sha: sha.into(),
        base_branch: "staging".into(),
        same_repo: true,
        mergeable: true,
        draft: false,
        author: None,
        url: "https://example/70".into(),
        ..HostPr::default()
    }
}
