//! A published fix may have local edits but no merge in progress. Only a registered, ended
//! attempt at this exact head can return to a fix lane. Never edit the checkout here.
use super::{idle, unowned, FlowAction, HostPr, IssueStage, Path, QueueEntry};
use crate::db::ExpectedPrState;
use crate::drive::{prepare_verified_checkout, CheckoutSpec, DriveReport, LaneCtx, Store, WorktreeManager};
use crate::flow::{fix_or_escalate, IssueFacts};
use crate::worktree::{
    broken_checkout, git_with_auth, is_dirty, merge_parent, pending_operation, shared_changed_files,
    unpublished_branch, unpushed_commits,
};
use anyhow::{anyhow, ensure, Result};
use std::path::PathBuf;

pub(in crate::drive) const WAIT: &str = "update blocked by local edits";
pub(in crate::drive) const RECOVER: &str = "Resume the interrupted fix in place.";

fn history(ctx: &LaneCtx<'_>, entry: &QueueEntry, pr: &HostPr) -> Result<()> {
    let events = ctx.store.with(|s| {
        ensure!(!s.has_open_ask(&entry.repo, entry.issue)?, "owner answer pending");
        s.conflict_attempt(entry)
    })?;
    let [end, start, ..] = events.as_slice() else {
        anyhow::bail!("missing fix history")
    };
    let round = start.data.get("round").and_then(serde_json::Value::as_u64);
    let registered = start.data.get("lane").and_then(serde_json::Value::as_str);
    ensure!(
        end.kind == "lane-ended"
            && start.kind == "spawn-fix"
            && end.data.get("stage").and_then(serde_json::Value::as_str) == Some("fix")
            && registered.is_some_and(|name| !name.is_empty())
            && end.data.get("lane") == start.data.get("lane")
            && start.data.get("pr").and_then(serde_json::Value::as_u64) == Some(pr.number)
            && start.data.get("branch").and_then(serde_json::Value::as_str) == Some(&pr.head_branch)
            && (round == Some(u64::from(entry.round))
                || (entry.stage == IssueStage::Queued && round == Some(u64::from(entry.round) + 1))),
        "no matching ended fix for this PR and round"
    );
    // Older spawn events have no head. Only accept those when the queue still records this
    // head as failed and the last findings or the original conflict identify the same head.
    let recorded = start.data.get("head_sha").and_then(serde_json::Value::as_str);
    let prior = entry.workflow.notes.get(crate::drive::LAST_FAILURE_HEAD_NOTE);
    let conflict = events
        .get(2)
        .filter(|e| matches!(e.kind.as_str(), "update-conflict" | "conflict-resumed"));
    ensure!(
        recorded.map_or_else(
            || entry.failed_heads.contains(&pr.head_sha)
                && (prior == Some(&pr.head_sha)
                    || conflict.is_some_and(
                        |e| e.data.get("head_sha").and_then(serde_json::Value::as_str) == Some(&pr.head_sha)
                    )),
            |head| head == pr.head_sha
        ),
        "previous fix belongs to another or unknown head"
    );
    Ok(())
}

pub(in crate::drive) fn verify(ctx: &LaneCtx<'_>, entry: &QueueEntry, pr: &HostPr, cwd: &Path) -> Result<()> {
    let cfg = ctx.cfg;
    ensure!(
        entry.pr_number == Some(pr.number)
            && entry.head_sha.as_ref() == Some(&pr.head_sha)
            && entry.workflow.pr_head_branch.as_ref() == Some(&pr.head_branch)
            && pr.same_repo
            && pr.base_branch == cfg.integration
            && !pr.draft
            && pr.state.eq_ignore_ascii_case("open"),
        "PR or head changed"
    );
    idle(entry, ctx.lanes, cwd, &[IssueStage::Fix, IssueStage::Queued])?;
    history(ctx, entry, pr)?;
    let bare = cwd.parent().ok_or_else(|| anyhow!("missing repo"))?.join("repo.git");
    ensure!(!broken_checkout(cwd, &bare)?, "unregistered checkout");
    let git = |args: &[&str]| git_with_auth(cfg, args, Some(cwd));
    ensure!(
        git(&["symbolic-ref", "HEAD"])?.trim() == format!("refs/heads/{}", pr.head_branch)
            && git(&["rev-parse", "--verify", "HEAD"])?.trim() == pr.head_sha
            && git(&[
                "rev-parse",
                "--verify",
                &format!("refs/remotes/origin/{}", pr.head_branch)
            ])?
            .trim()
                == pr.head_sha,
        "checkout or published head changed"
    );
    ensure!(merge_parent(cfg, cwd)?.is_none(), "pending Git operation (MERGE_HEAD)");
    operations(ctx, cwd)?;
    ensure!(
        git(&["ls-files", "--unmerged"])?.is_empty() && is_dirty(cfg, cwd)?,
        "index or local edits changed"
    );
    Ok(())
}

/// No cherry-pick, revert, rebase, sequencer, bisect or index lock is pending in `cwd`.
fn operations(ctx: &LaneCtx<'_>, cwd: &Path) -> Result<()> {
    match pending_operation(ctx.cfg, cwd)? {
        Some(marker) => anyhow::bail!("pending Git operation ({marker})"),
        None => Ok(()),
    }
}

/// Whether `cwd` is dirty, or `None` when the action belongs to another path. Validate the checkout
/// before any Git command that can run repository configuration (status runs core.fsmonitor). A
/// recognized broken pointer goes to the normal save-and-rebuild repair, which waits for the checkout
/// to be idle, and a lone pending merge to the interrupted-merge path. Any other operation blocks,
/// also alongside a merge, and so does a merge left by an in-place recovery.
fn inspect(ctx: &LaneCtx<'_>, entry: &QueueEntry, cwd: &Path) -> Result<Option<bool>> {
    match state(ctx, cwd)? {
        State::Broken => Ok(None),
        State::Merge => unrecorded_merge(ctx, entry).map(|()| None),
        State::Plain => is_dirty(ctx.cfg, cwd).map(Some),
    }
}

/// What an existing checkout path holds, as far as dispatch is concerned.
enum State {
    /// A damaged or missing Git pointer: the save-and-rebuild repair keeps a backup.
    Broken,
    /// A pending merge and no other operation: interrupted-merge recovery verifies it.
    Merge,
    /// A registered checkout with no pending Git operation.
    Plain,
}

/// Any pending Git operation besides a merge is an error, even next to a merge, since merge recovery
/// would carry it along. No Git command runs in a broken checkout.
fn state(ctx: &LaneCtx<'_>, cwd: &Path) -> Result<State> {
    let repo = cwd.parent().ok_or_else(|| anyhow!("missing repo"))?.join("repo.git");
    if broken_checkout(cwd, &repo)? {
        return Ok(State::Broken);
    }
    operations(ctx, cwd)?;
    Ok(if merge_parent(ctx.cfg, cwd)?.is_some() {
        State::Merge
    } else {
        State::Plain
    })
}

/// Whether nothing at all exists at `cwd`. A directory without `.git` is a broken checkout instead.
fn absent(cwd: &Path) -> bool {
    matches!(cwd.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Interrupted-merge recovery rebuilds a merge only from a recorded conflict. An in-place recovery
/// lane starts from local edits instead, so a merge it leaves behind cannot be verified: wait.
fn unrecorded_merge(ctx: &LaneCtx<'_>, entry: &QueueEntry) -> Result<()> {
    let events = ctx.store.with(|s| s.conflict_attempt(entry))?;
    let recovery = events.iter().find(|e| e.kind == "spawn-fix").is_some_and(|e| {
        e.data
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|reason| reason.starts_with(RECOVER))
    });
    ensure!(
        !recovery,
        "the in-place recovery lane left a merge (MERGE_HEAD) that Drover cannot verify; finish or abort it by hand, keeping the edits"
    );
    Ok(())
}

/// A checkout that is gone entirely is rebuilt from local `branch` in the bare mirror, which resets it: that branch
/// must not hold commits no remote has (see `creatable` in the worktree module).
fn missing(ctx: &LaneCtx<'_>, cwd: &Path, branch: &str) -> Result<()> {
    let repo = cwd.parent().ok_or_else(|| anyhow!("missing repo"))?.join("repo.git");
    if !repo.join("HEAD").exists() {
        return Ok(());
    }
    ensure!(
        !unpublished_branch(ctx.cfg, &repo, branch)?,
        "the checkout is missing and local branch {branch} has commits no remote has; preserve them before Drover rebuilds it"
    );
    Ok(())
}

/// A clean checkout may still have a live editor or local commits, on its branch or a detached
/// HEAD. Normal preparation would move it to the published head, so it must wait.
fn clean(ctx: &LaneCtx<'_>, entry: &QueueEntry, pr: &HostPr, cwd: &Path) -> Result<()> {
    unowned(entry, ctx.lanes, cwd)?;
    ensure!(
        !unpushed_commits(ctx.cfg, cwd, &pr.head_branch)?,
        "local commits are not on the published head"
    );
    Ok(())
}

pub(in crate::drive) fn route(
    ctx: &LaneCtx<'_>,
    worktrees: &dyn WorktreeManager,
    facts: &IssueFacts,
    action: FlowAction,
) -> FlowAction {
    let Some(pr) = facts.pr.as_ref() else { return action };
    // Every fix or update dispatch against this checkout passes the same ownership checks,
    // whatever stage queued it or whatever host signal (behind, unmergeable) triggered it.
    if !matches!(action, FlowAction::Update { .. } | FlowAction::SpawnFix { .. }) {
        return action;
    }
    let Some(cwd) = worktrees.issue_worktree(ctx.repo_name, ctx.cfg, facts.entry.issue) else {
        return action;
    };
    let wait = |err: anyhow::Error| FlowAction::Wait {
        reason: format!(
            "{WAIT} on PR #{} at {}: {err}. Inspect git status and preserve the edits before retrying.",
            pr.number, pr.head_sha
        ),
    };
    if absent(&cwd) {
        return missing(ctx, &cwd, &pr.head_branch).map_or_else(wait, |()| action);
    }
    match inspect(ctx, &facts.entry, &cwd) {
        Ok(None) => return action,
        Ok(Some(false)) => return clean(ctx, &facts.entry, pr, &cwd).map_or_else(wait, |()| action),
        Ok(Some(true)) => {
            if let Err(err) = verify(ctx, &facts.entry, pr, &cwd) {
                return wait(err);
            }
        }
        Err(err) => return wait(err),
    }
    let base = format!("origin/{}", ctx.cfg.integration);
    let mut files = shared_changed_files(ctx.cfg, &cwd, &base, &pr.head_sha);
    files.truncate(12);
    let overlap = if files.is_empty() {
        String::new()
    } else {
        format!(" Check overlapping files for conflicts: {}.", files.join(", "))
    };
    let reason = format!("{RECOVER} Inspect git status and both staged and unstaged diffs, including untracked files. Preserve all existing edits. Resolve the prior findings and integrate {base} safely.{overlap} Never reset, stash, overwrite or discard work. Stop if ownership or HEAD changes or any edit is unclear.");
    fix_or_escalate(
        facts,
        pr,
        reason,
        "has unfinished edits and needs an integration update",
    )
}

/// Checked before preparation can move the checkout and again right before an update or fix uses it:
/// no live editor, pending Git operation or commit no remote has (on `branch` or a detached `HEAD`),
/// and with `clean`, no uncommitted edit. A checkout that is gone must not be rebuilt over unpublished
/// commits on `branch`. A broken or missing pointer and a lone pending merge keep their own verified
/// paths (save-and-rebuild, which backs up the checkout and pins the tip, and interrupted-merge recovery).
pub(in crate::drive) fn settled(
    ctx: &LaneCtx<'_>,
    entry: &QueueEntry,
    branch: &str,
    cwd: &Path,
    clean: bool,
) -> Result<()> {
    let branch = branch.strip_prefix("origin/").unwrap_or(branch);
    if absent(cwd) {
        return missing(ctx, cwd, branch);
    }
    if !matches!(state(ctx, cwd)?, State::Plain) {
        return Ok(());
    }
    unowned(entry, ctx.lanes, cwd)?;
    ensure!(
        !unpushed_commits(ctx.cfg, cwd, branch)?,
        "local commits are not on the published head"
    );
    ensure!(!clean || !is_dirty(ctx.cfg, cwd)?, "uncommitted local edits");
    Ok(())
}

/// The checkout a fix lane may start in, or `None` after recording why it may not. A recovery
/// inspects the existing checkout in place. An ordinary fix is checked before preparation (which may
/// move a clean checkout) and again after it, since an editor may arrive or edit meanwhile.
#[allow(
    clippy::too_many_arguments,
    reason = "dispatch guard threads lane context, worktrees, entry, expected PR, branch, spec, PR, reason, actor and report"
)]
pub(in crate::drive) fn fix_checkout(
    ctx: &LaneCtx<'_>,
    worktrees: &dyn WorktreeManager,
    entry: &mut QueueEntry,
    expected_pr: &ExpectedPrState,
    branch: &str,
    spec: &CheckoutSpec<'_>,
    pr: Option<&HostPr>,
    reason: &str,
    actor: &str,
    report: &mut DriveReport,
) -> Result<Option<PathBuf>> {
    let existing = worktrees.issue_worktree(ctx.repo_name, ctx.cfg, entry.issue);
    let checked = if reason.starts_with(RECOVER) {
        let Some(cwd) = existing else { return Ok(None) };
        pr.ok_or_else(|| anyhow!("missing PR"))
            .and_then(|pr| verify(ctx, entry, pr, &cwd))
            .map(|()| cwd)
    } else if let Err(err) = existing.map_or(Ok(()), |cwd| settled(ctx, entry, branch, &cwd, false)) {
        Err(err)
    } else {
        let Some(cwd) = prepare_verified_checkout(ctx, worktrees, entry, expected_pr, branch, spec, actor, report)?
        else {
            return Ok(None);
        };
        settled(ctx, entry, branch, &cwd, true)
            .and_then(|()| super::verify_dispatch(ctx.store, entry, ctx.cfg, ctx.lanes, &cwd, pr))
            .map(|()| cwd)
    };
    match checked {
        Ok(cwd) => Ok(Some(cwd)),
        Err(err) => {
            entry.waiting = Some(format!("refused fix: {err}"));
            entry.updated_at = Store::now_ts();
            ctx.store.with(|s| s.queue_save_drive_expected(entry, expected_pr))?;
            Ok(None)
        }
    }
}
