use crate::model::{IssueStage, QueueEntry, WorkflowState};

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
        bundle: None,
    }
}
