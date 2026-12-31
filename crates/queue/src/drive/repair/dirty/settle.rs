use super::{
    absent, ask, edits_on_head, left_by_lane, leftovers, needs_checkout, same_pr, AFTER_ANSWER, AFTER_SETTLING,
};
use crate::drive::repair::{idle, unowned};
use crate::drive::LaneCtx;
use crate::flow::{fix_or_escalate, FlowAction, IssueFacts};
use crate::model::rounds::SETTLE;
use crate::model::{name_files, HostPr, IssueStage, QueueEntry};
use crate::worktree::manager::{Deferred, RepoWide};
use crate::worktree::{broken_checkout, edited_files, is_dirty};
use anyhow::{anyhow, ensure, Result};
use std::path::Path;

pub(super) fn verify_checked(ctx: &LaneCtx<'_>, entry: &QueueEntry, pr: &HostPr, cwd: &Path) -> Result<()> {
    same_pr(ctx, entry, pr)?;
    idle(entry, ctx.lanes, cwd, &[IssueStage::Checking, IssueStage::Queued])?;
    let asked = ctx.store.with(|s| s.has_open_ask(&entry.repo, entry.issue))?;
    ensure!(!asked, "owner answer pending");
    edits_on_head(ctx, pr, cwd)
}

pub(super) fn gave_up(ctx: &LaneCtx<'_>, entry: &QueueEntry) -> Result<Option<&'static str>> {
    let attempt = ctx.store.with(|s| s.conflict_attempt(entry))?;
    let stopped = attempt.events.first().is_some_and(|end| {
        let why = end.data.get("reason");
        why.is_some_and(|why| !why.is_null())
    });
    let since = left_by_lane(&attempt).filter(|since| *since == AFTER_SETTLING && !stopped);
    let (retried, answered) = ctx.store.with(|s| {
        let retried = s.merge_retry_answered(&entry.repo, entry.issue)?;
        Ok((retried, s.answered_after_lanes(&entry.repo, entry.issue)?))
    })?;
    Ok(since
        .filter(|_| retried || !answered)
        .map(|since| if retried { AFTER_ANSWER } else { since }))
}

fn left_by_check(ctx: &LaneCtx<'_>, entry: &QueueEntry, cwd: &Path) -> Result<bool> {
    let checked = match entry.stage {
        IssueStage::Checking => true,
        IssueStage::Queued => ctx.store.with(|s| s.checked_after_lanes(&entry.repo, entry.issue))?,
        _ => false,
    };
    if !checked || absent(cwd) {
        return Ok(false);
    }
    let repo = cwd.with_file_name("repo.git");
    let known = broken_checkout(cwd, &repo).is_ok_and(|broken| !broken);
    Ok(known && is_dirty(ctx.cfg, cwd).unwrap_or(false))
}

pub(super) fn route(
    ctx: &LaneCtx<'_>,
    facts: &IssueFacts,
    pr: &HostPr,
    cwd: &Path,
    action: &FlowAction,
) -> Result<Option<FlowAction>> {
    if matches!(action, FlowAction::Merge { .. }) || !left_by_check(ctx, &facts.entry, cwd)? {
        return Ok(None);
    }
    match unowned(&facts.entry, ctx.lanes, cwd) {
        Ok(()) => settle(ctx, facts, pr, cwd, action).map(Some),
        Err(_) if needs_checkout(action) => Ok(None),
        Err(err) if err.is::<Deferred>() => Err(anyhow!("{err}")),
        Err(err) => Err(err),
    }
}

fn settle(ctx: &LaneCtx<'_>, facts: &IssueFacts, pr: &HostPr, cwd: &Path, action: &FlowAction) -> Result<FlowAction> {
    let entry = &facts.entry;
    if let Err(err) = verify_checked(ctx, entry, pr, cwd) {
        if err.is::<RepoWide>() {
            return Err(err);
        }
        let since = "is blocked by edits that were in the checkout after its check";
        return Ok(ask(entry, pr, cwd, since, &format!("{err:#}."), &leftovers(ctx, cwd)));
    }
    let files = name_files(&edited_files(ctx.cfg, cwd)?);
    let then = match action {
        FlowAction::SpawnFix { reason, .. } => format!("Then do what this round is for: {reason}."),
        FlowAction::Update { .. } => format!("Then integrate origin/{} safely.", ctx.cfg.integration),
        _ => "Then find out whether the check writes them, and make sure that the next one leaves the checkout clean."
            .into(),
    };
    let reason = format!(
        "{SETTLE} Not committed: {files}. The check may have written them, such as a new failing case that a property \
         test saves. Inspect git status and the diffs. Commit each edit that belongs to this PR, saved failing cases \
         included. Remove an edit only if a check wrote it and it does not belong. Never reset, stash or discard other \
         work. If an edit is unclear, leave it and name the file in your final message: Drover asks the owner about it. \
         {then}"
    );
    Ok(match action {
        FlowAction::SpawnFix {
            pr_number,
            head_sha,
            next_round,
            ..
        } => FlowAction::SpawnFix {
            pr_number: *pr_number,
            head_sha: head_sha.clone(),
            next_round: *next_round,
            reason,
        },
        _ => fix_or_escalate(facts, pr, reason, "has uncommitted edits after its check"),
    })
}
