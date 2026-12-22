//! A fix lane can exit in the middle of merging the integration branch. Reconstruct only a
//! known, interrupted Drover attempt. The ordinary fix path still owns the checkout and the round.
pub(super) mod dirty;

use super::{record_findings, LaneRunner, RepoConfig, Store, StoreAccess};
use crate::flow::FlowAction;
use crate::model::{EventRecord, HostPr, IssueStage, QueueEntry, UpdateConflict};
use crate::worktree::{broken_checkout, git_with_auth, merge_parent, pending_operation};
use anyhow::{anyhow, ensure, Result};
use std::path::Path;

/// A fix lane that exited mid-merge must be recovered before any conflict fix or escalation is
/// dispatched: otherwise dispatch refuses the unrecorded merge and the PR stays stuck.
pub(super) fn route_interrupted(
    ctx: &super::LaneCtx<'_>,
    worktrees: &dyn super::WorktreeManager,
    entry: &QueueEntry,
    pr: Option<&HostPr>,
    lane_live: bool,
    decided: FlowAction,
) -> FlowAction {
    let Some(pr) = pr.filter(|pr| {
        pr.state.eq_ignore_ascii_case("open") && !pr.draft && pr.same_repo && pr.base_branch == ctx.cfg.integration
    }) else {
        return decided;
    };
    let pending = || {
        worktrees
            .issue_worktree(ctx.repo_name, ctx.cfg, entry.issue)
            .filter(|cwd| cwd.join(".git").exists())
            .is_some_and(|cwd| merge_parent(ctx.cfg, &cwd).is_ok_and(|parent| parent.is_some()))
    };
    if matches!(decided, FlowAction::SpawnFix { .. } | FlowAction::EscalateAsk { .. })
        && entry.stage == IssueStage::Fix
        && entry.workflow.update_conflict.is_none()
        && !lane_live
        && pending()
    {
        return FlowAction::Update {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
        };
    }
    decided
}

/// Returning None means a recovery was saved. No new merge was attempted.
pub(super) fn update_or_resume(
    ctx: &super::LaneCtx<'_>,
    worktrees: &dyn super::WorktreeManager,
    entry: &QueueEntry,
    expected: &super::ExpectedPrState,
    branch: &str,
    head: &str,
    actor: &str,
) -> Result<Option<super::UpdateOutcome>> {
    // Preparation may move a clean checkout to the published head: check ownership and local work first.
    if let Some(existing) = worktrees.issue_worktree(ctx.repo_name, ctx.cfg, entry.issue) {
        dirty::settled(ctx, entry, branch, &existing, false)?;
    }
    let cwd = ctx.prepare(worktrees, entry.issue, branch, actor)?;
    if entry.stage == IssueStage::Fix && cwd.join(".git").exists() && merge_parent(ctx.cfg, &cwd)?.is_some() {
        ensure!(
            expected.matches(entry) && entry.head_sha.as_deref() == Some(head),
            "PR changed during conflict repair"
        );
        resume(ctx.store, ctx.lanes, ctx.cfg, &cwd, entry, true, actor)?;
        return Ok(None);
    }
    // An editor may have taken the checkout since routing. The update resets the branch, so recheck.
    if cwd.join(".git").exists() {
        unowned(entry, ctx.lanes, &cwd)?;
    }
    worktrees
        .update_prepared(ctx.repo_name, ctx.cfg, entry.issue, &cwd, branch, head)
        .map(Some)
}

const INSTRUCTIONS: &str = "An interrupted integration merge is still in progress (MERGE_HEAD). \
    Inspect git status and the unmerged index. Keep existing resolutions and finish this merge in place. \
    Do not abort, reset, stash, start another merge or discard edits. Stop if HEAD, the branch or the merge \
    parent no longer matches. Resolve only the conflict files, stage them explicitly, review the staged diff \
    and commit the merge before testing and pushing.";

fn original_conflict(entry: &QueueEntry, events: &[EventRecord], integration: &str) -> Result<UpdateConflict> {
    let [ended, started, conflict] = events else {
        anyhow::bail!("missing interrupted repair history");
    };
    let pr = entry.pr_number.ok_or_else(|| anyhow!("missing PR"))?;
    let branch = entry
        .workflow
        .pr_head_branch
        .as_deref()
        .ok_or_else(|| anyhow!("missing branch"))?;
    let head = entry.head_sha.as_deref().ok_or_else(|| anyhow!("missing head"))?;
    ensure!(
        ended.kind == "lane-ended"
            && ended.data.get("stage").and_then(serde_json::Value::as_str) == Some("fix")
            && started.kind == "spawn-fix"
            && started
                .data
                .get("lane")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| !name.is_empty())
            && ended.data.get("lane") == started.data.get("lane")
            && started.data.get("pr").and_then(serde_json::Value::as_u64) == Some(pr)
            && started.data.get("branch").and_then(serde_json::Value::as_str) == Some(branch)
            && started.data.get("round").and_then(serde_json::Value::as_u64) == Some(u64::from(entry.round)),
        "the most recent lane was not this PR's interrupted fix"
    );
    ensure!(
        matches!(conflict.kind.as_str(), "update-conflict" | "conflict-resumed")
            && conflict.data.get("pr").and_then(serde_json::Value::as_u64) == Some(pr)
            && conflict.data.get("head_sha").and_then(serde_json::Value::as_str) == Some(head),
        "no matching conflict for this PR head"
    );
    let files: Vec<String> = serde_json::from_value(conflict.data.get("files").cloned().unwrap_or_default())?;
    let reason = format!("merging origin/{integration} conflicts in {}", files.join(", "));
    ensure!(
        !files.is_empty() && started.data.get("reason").and_then(serde_json::Value::as_str) == Some(&reason),
        "the last fix was not for this integration conflict"
    );
    Ok(UpdateConflict {
        head: head.into(),
        files,
    })
}

/// `stages` lists where the entry may wait: a fresh recovery comes straight from a fix, while an
/// owner-granted round requeues an already verified one.
fn idle(entry: &QueueEntry, lanes: &dyn LaneRunner, cwd: &Path, stages: &[IssueStage]) -> Result<()> {
    ensure!(
        stages.contains(&entry.stage) && entry.lane.is_none() && !entry.pr_draft,
        "not an idle fix"
    );
    unowned(entry, lanes, cwd)
}

/// No live lane works on this issue or inside its checkout. An unavailable lane list fails closed.
fn unowned(entry: &QueueEntry, lanes: &dyn LaneRunner, cwd: &Path) -> Result<()> {
    for lane in lanes.list_lanes(None)? {
        let owned = lane.repo.as_deref() == Some(&entry.repo) && lane.issue == Some(entry.issue);
        let inside = !lane.cwd.is_empty() && crate::ops::path_eq_or_inside(Path::new(&lane.cwd), cwd);
        ensure!(
            !(owned || inside) || matches!(lane.state.as_str(), "done" | "exited" | "gone"),
            "checkout in use by {}",
            lane.name
        );
    }
    Ok(())
}

/// Compare both sides of the index with Git's original automatic merge, including changes
/// staged after a partial resolution. Fail closed on Git versions without `AUTO_MERGE`.
fn verify_merge(cfg: &RepoConfig, cwd: &Path, branch: &str, conflict: &UpdateConflict) -> Result<String> {
    let bare = cwd.parent().ok_or_else(|| anyhow!("missing repo"))?.join("repo.git");
    ensure!(!broken_checkout(cwd, &bare)?, "unregistered checkout");
    let git = |args: &[&str]| git_with_auth(cfg, args, Some(cwd));
    let rev = |name: &str| -> Result<String> { Ok(git(&["rev-parse", "--verify", name])?.trim().to_string()) };
    let parent = merge_parent(cfg, cwd)?.ok_or_else(|| anyhow!("no interrupted merge"))?;
    ensure!(
        parent.len() == 40 && parent.bytes().all(|c| c.is_ascii_hexdigit()),
        "expected one merge parent"
    );
    ensure!(
        git(&["symbolic-ref", "HEAD"])?.trim() == format!("refs/heads/{branch}")
            && rev("HEAD")? == conflict.head
            && rev(&format!("refs/remotes/origin/{branch}"))? == conflict.head,
        "branch or head changed during repair"
    );
    let tip = rev(&format!("refs/remotes/origin/{}", cfg.integration))?;
    git(&["merge-base", "--is-ancestor", &parent, &tip])?;
    ensure!(
        git(&["merge-base", "HEAD", &parent])?.trim() != parent,
        "already integrated merge parent"
    );
    if let Some(marker) = pending_operation(cfg, cwd)? {
        anyhow::bail!("pending Git operation ({marker}) besides the merge");
    }
    ensure!(
        git(&["ls-files", "--others", "--exclude-standard", "-z"])?.is_empty(),
        "untracked files"
    );
    let snapshot = rev("AUTO_MERGE^{tree}")?;
    for paths in [
        git(&["diff", "--name-only", "--no-renames", "-z", &snapshot, "--"])?,
        git(&["diff", "--cached", "--name-only", "--no-renames", "-z", &snapshot, "--"])?,
    ] {
        ensure!(
            paths
                .split_terminator('\0')
                .all(|path| conflict.files.iter().any(|f| f == path)),
            "checkout contains edits outside the recorded conflict"
        );
    }
    Ok(format!("{parent} {snapshot}"))
}

pub(crate) fn resume(
    store: StoreAccess<'_>,
    lanes: &dyn LaneRunner,
    cfg: &RepoConfig,
    cwd: &Path,
    entry: &QueueEntry,
    apply: bool,
    actor: &str,
) -> Result<UpdateConflict> {
    ensure!(entry.workflow.update_conflict.is_none(), "a conflict is already queued");
    let events = store.with(|s| {
        ensure!(
            !s.has_open_ask(&entry.repo, entry.issue)?,
            "waiting for an owner answer"
        );
        s.conflict_attempt(entry)
    })?;
    let conflict = original_conflict(entry, &events, &cfg.integration)?;
    let branch = entry
        .workflow
        .pr_head_branch
        .as_deref()
        .ok_or_else(|| anyhow!("missing branch"))?;
    let merge = verify_merge(cfg, cwd, branch, &conflict)?;
    idle(entry, lanes, cwd, &[IssueStage::Fix])?;
    if apply {
        let mut next = entry.clone();
        next.workflow.update_conflict = Some(conflict.clone());
        next.updated_at = Store::now_ts();
        next.waiting = Some("interrupted merge ready for fix lane".into());
        let previous = entry
            .workflow
            .notes
            .get(super::LAST_FAILURE_NOTE)
            .filter(|_| !super::findings_section(entry, &conflict.head).is_empty())
            .map_or("", String::as_str);
        if !previous.starts_with(INSTRUCTIONS) {
            record_findings(
                &mut next,
                Some(&conflict.head),
                &format!("{INSTRUCTIONS}\nExpected MERGE_HEAD and AUTO_MERGE: {merge}\n{previous}"),
            );
        }
        ensure!(
            store.with(|s| s.restore_conflict(entry, &next, &merge, actor))?,
            "queue changed during inspection"
        );
    }
    Ok(conflict)
}

/// A queued recovery can wait for a slot. Recheck before dispatch, even when a marker has disappeared.
pub(super) fn verify_dispatch(
    store: StoreAccess<'_>,
    entry: &QueueEntry,
    cfg: &RepoConfig,
    lanes: &dyn LaneRunner,
    cwd: &Path,
    pr: Option<&HostPr>,
) -> Result<()> {
    let recovery = if entry.workflow.update_conflict.is_some() {
        store
            .with(|s| s.conflict_attempt(entry))?
            .into_iter()
            .next()
            .filter(|event| event.kind == "conflict-resumed")
    } else {
        None
    };
    if recovery.is_none() && (!cwd.join(".git").exists() || merge_parent(cfg, cwd)?.is_none()) {
        return Ok(());
    }
    let (Some(event), Some(conflict)) = (recovery, &entry.workflow.update_conflict) else {
        anyhow::bail!("pending merge without a verified recovery");
    };
    let pr = pr.ok_or_else(|| anyhow!("missing PR"))?;
    ensure!(
        pr.base_branch == cfg.integration && entry.workflow.pr_head_branch.as_ref() == Some(&pr.head_branch),
        "PR no longer targets {}",
        cfg.integration
    );
    let merge = verify_merge(cfg, cwd, &pr.head_branch, conflict)?;
    ensure!(
        event.data.get("merge").and_then(serde_json::Value::as_str) == Some(&merge)
            && event.data.get("pr").and_then(serde_json::Value::as_u64) == entry.pr_number
            && event.data.get("head_sha").and_then(serde_json::Value::as_str) == Some(&conflict.head),
        "queued merge changed before dispatch"
    );
    idle(entry, lanes, cwd, &[IssueStage::Fix, IssueStage::Queued])
}
