use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::drive::{drive_repo_with_context, DriveReport, DriveTurn};
use crate::heavy::HeavySlots;
use crate::host::RepoHost;
use crate::liveness::LaneAccounts;
use crate::model::{HostPr, IssueStage, QueueEntry};
use crate::shed::LaneRunner;
use crate::spike::Fleet;
use crate::worktree::manager::WorktreeManager;
use anyhow::Result;
use drover_store::test_support::queue_entry;

pub fn drive_demo(
    cfg: &RepoConfig,
    store: &Store,
    host: &dyn RepoHost,
    lanes: &dyn LaneRunner,
    worktrees: &dyn WorktreeManager,
) -> Result<DriveReport> {
    crate::drive::drive_repo("demo", cfg, store, host, lanes, worktrees, "daemon")
}

/// One pass of `demo` with `turn` kept between passes. It is `None` when the drive wants another pass.
pub fn drive_turn(
    cfg: &RepoConfig,
    store: &Store,
    host: &dyn RepoHost,
    lanes: &dyn LaneRunner,
    worktrees: &dyn WorktreeManager,
    turn: &mut DriveTurn,
    slots: Option<&mut HeavySlots>,
) -> Result<Option<DriveReport>> {
    let (store, accounts, asks) = (StoreAccess::Direct(store), LaneAccounts::default(), &mut Vec::new());
    let fleet = Fleet::default();
    drive_repo_with_context(
        "demo",
        cfg,
        store,
        host,
        lanes,
        worktrees,
        "daemon",
        &[],
        None,
        accounts,
        turn,
        slots,
        &mut || None,
        asks,
        None,
        fleet,
    )
}

pub fn sample_entry(issue: u64, stage: IssueStage) -> QueueEntry {
    QueueEntry {
        title: Some(format!("Issue {issue}")),
        ..queue_entry("demo", issue, i64::try_from(issue).unwrap_or(0), stage)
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
