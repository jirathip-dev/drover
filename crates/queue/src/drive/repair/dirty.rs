use super::{idle, unowned, FlowAction, HostPr, IssueStage, Path, QueueEntry};
use crate::db::{ExpectedPrState, FixAttempt};
use crate::drive::{lane_push, prepare_verified_checkout, CheckoutSpec, DriveReport, LaneCtx, Store, WorktreeManager};
use crate::flow::{fix_or_escalate, IssueFacts};
use crate::git::git_with_auth;
use crate::model::rounds::{PUBLISH, RECOVER, SETTLE};
use crate::model::{name_files, EventRecord, PARK_OPTION, RETRY_MERGE_OPTION};
use crate::worktree::manager::{Deferred, RepoWide};
use crate::worktree::{
    broken_checkout, edited_files, is_dirty, merge_parent, pending_operation, shared_changed_files, unpublished_beyond,
    unpublished_branch, unpushed_commit_times, unpushed_commits,
};
use anyhow::{anyhow, ensure, Result};
use std::path::PathBuf;

mod settle;

pub(in crate::drive) const WAIT: &str = "update blocked by local edits";
const PUBLISH_ATTEMPTS: usize = 3;
const UNPUBLISHED: &str = "local commits are not on the published head";
const AFTER_ANSWER: &str = "is still blocked after your last answer";
const AFTER_SETTLING: &str = "is blocked after a fix lane was told to settle the edits in its checkout and left some";

type Verify = fn(&LaneCtx<'_>, &QueueEntry, &HostPr, &Path) -> Result<()>;

fn began_with(attempt: &FixAttempt) -> Option<&EventRecord> {
    let before = attempt.events.get(2);
    before.filter(|e| matches!(e.kind.as_str(), "update-conflict" | "conflict-resumed"))
}

fn history(ctx: &LaneCtx<'_>, entry: &QueueEntry, pr: &HostPr) -> Result<()> {
    let attempt = ctx.store.with(|s| {
        ensure!(!s.has_open_ask(&entry.repo, entry.issue)?, "owner answer pending");
        s.conflict_attempt(entry)
    })?;
    let [end, start, ..] = attempt.events.as_slice() else {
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
    let recorded = start.data.get("head_sha").and_then(serde_json::Value::as_str);
    let prior = entry.workflow.notes.get(crate::model::notes::LAST_FAILURE_HEAD_NOTE);
    let conflict = began_with(&attempt);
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
    same_pr(ctx, entry, pr)?;
    idle(entry, ctx.lanes, cwd, &[IssueStage::Fix, IssueStage::Queued])?;
    history(ctx, entry, pr)?;
    edits_on_head(ctx, pr, cwd)
}

fn same_pr(ctx: &LaneCtx<'_>, entry: &QueueEntry, pr: &HostPr) -> Result<()> {
    ensure!(
        entry.pr_number == Some(pr.number)
            && entry.head_sha.as_ref() == Some(&pr.head_sha)
            && entry.workflow.pr_head_branch.as_ref() == Some(&pr.head_branch)
            && pr.same_repo
            && pr.base_branch == ctx.cfg.integration
            && !pr.draft
            && pr.state.eq_ignore_ascii_case("open"),
        "PR or head changed"
    );
    Ok(())
}

fn edits_on_head(ctx: &LaneCtx<'_>, pr: &HostPr, cwd: &Path) -> Result<()> {
    let cfg = ctx.cfg;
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

fn operations(ctx: &LaneCtx<'_>, cwd: &Path) -> Result<()> {
    match pending_operation(ctx.cfg, cwd)? {
        Some(marker) => anyhow::bail!("pending Git operation ({marker})"),
        None => Ok(()),
    }
}

fn inspect(ctx: &LaneCtx<'_>, entry: &QueueEntry, cwd: &Path) -> Result<Option<bool>> {
    match state(ctx, cwd)? {
        State::Broken => Ok(None),
        State::Merge => unrecorded_merge(ctx, entry).map(|()| None),
        State::Plain => is_dirty(ctx.cfg, cwd).map(Some),
    }
}

enum State {
    Broken,
    Merge,
    Plain,
}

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

fn absent(cwd: &Path) -> bool {
    matches!(cwd.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn unrecorded_merge(ctx: &LaneCtx<'_>, entry: &QueueEntry) -> Result<()> {
    let attempt = ctx.store.with(|s| s.conflict_attempt(entry))?;
    if attempt.events.first().is_some_and(|e| e.kind == "conflict-resumed") {
        return Ok(());
    }
    let in_place = |reason: &str| reason.starts_with(RECOVER);
    let last = attempt.events.iter().find(|e| e.kind == "spawn-fix");
    let recovery = last
        .and_then(|e| e.data.get("reason").and_then(serde_json::Value::as_str))
        .is_some_and(in_place)
        && (attempt.reason.as_deref().is_none_or(in_place) || began_with(&attempt).is_none());
    ensure!(
        !recovery,
        "the in-place recovery lane left a merge (MERGE_HEAD) that Drover cannot verify; finish or abort it by hand, keeping the edits"
    );
    Ok(())
}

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

fn clean(ctx: &LaneCtx<'_>, facts: &IssueFacts, pr: &HostPr, cwd: &Path, action: FlowAction) -> Result<FlowAction> {
    unowned(&facts.entry, ctx.lanes, cwd)?;
    if unpushed_commits(ctx.cfg, cwd, &pr.head_branch)? {
        publish(ctx, facts, pr, cwd)
    } else {
        Ok(action)
    }
}

fn unpublished(ctx: &LaneCtx<'_>, entry: &QueueEntry, pr: &HostPr, cwd: &Path) -> Result<()> {
    let cfg = ctx.cfg;
    ensure!(
        entry.pr_number == Some(pr.number)
            && entry.lane.is_none()
            && pr.same_repo
            && pr.base_branch == cfg.integration
            && !pr.draft
            && pr.state.eq_ignore_ascii_case("open"),
        "PR changed"
    );
    unowned(entry, ctx.lanes, cwd)?;
    ensure!(
        matches!(state(ctx, cwd)?, State::Plain),
        "pending merge or broken checkout"
    );
    ensure!(!is_dirty(cfg, cwd)?, "uncommitted local edits");
    let git = |args: &[&str]| git_with_auth(cfg, args, Some(cwd));
    let published = format!("refs/remotes/origin/{}", pr.head_branch);
    ensure!(
        git(&["symbolic-ref", "HEAD"])?.trim() == format!("refs/heads/{}", pr.head_branch)
            && git(&["rev-parse", "--verify", &published])?.trim() == pr.head_sha,
        "checkout or published head changed"
    );
    ensure!(
        lane_push::has_leak(entry) || git(&["merge-base", "HEAD", &pr.head_sha])?.trim() == pr.head_sha,
        "the branch diverged from the PR head"
    );
    let lanes = ["impl", "fix"].map(|role| crate::shed::default_lane_name(&entry.repo, entry.issue, role));
    let ended = ctx
        .store
        .with(|s| {
            ensure!(!s.has_open_ask(&entry.repo, entry.issue)?, "owner answer pending");
            s.last_lane_end(&entry.repo, entry.issue, &lanes)
        })?
        .ok_or_else(|| anyhow!("no ended lane made them"))?;
    ensure!(
        unpushed_commit_times(cfg, cwd)?.iter().all(|&at| at <= ended),
        "they are newer than the last lane"
    );
    Ok(())
}

fn publish(ctx: &LaneCtx<'_>, facts: &IssueFacts, pr: &HostPr, cwd: &Path) -> Result<FlowAction> {
    let entry = &facts.entry;
    unpublished(ctx, entry, pr, cwd).map_err(|err| {
        if err.is::<RepoWide>() {
            err
        } else {
            anyhow!("{UNPUBLISHED} ({err})")
        }
    })?;
    let tried = ctx
        .store
        .with(|s| s.fix_attempts(&entry.repo, entry.issue, &pr.head_sha, PUBLISH))?;
    ensure!(
        tried < PUBLISH_ATTEMPTS,
        "{UNPUBLISHED} after {tried} lanes were asked to push them"
    );
    let work = if lane_push::has_leak(entry) {
        "Rewrite them as the leak scan section below says, keep every other change, and run the checks."
    } else if ctx.cfg.drover_pushes() {
        "Run the checks and fix any failure in new commits. Never reset, rebase, amend, stash or discard this work."
    } else {
        "Run the checks, fix any failure in new commits and push the branch. Never reset, rebase, amend, stash or discard this work."
    };
    let reason = format!(
        "{PUBLISH} The last lane ended with local commits that are not on the PR head. Review `git log {}..HEAD`. {work} Stop if ownership or HEAD changes unexpectedly.",
        pr.head_sha
    );
    Ok(fix_or_escalate(facts, pr, reason, "has unpushed local commits"))
}

pub(super) fn needs_checkout(action: &FlowAction) -> bool {
    matches!(
        action,
        FlowAction::RunChecks { .. } | FlowAction::SpawnReview { .. } | FlowAction::SpawnVerify { .. }
    )
}

fn uses_published_head(action: &FlowAction) -> bool {
    needs_checkout(action) || matches!(action, FlowAction::Merge { .. })
}

fn stranded(ctx: &LaneCtx<'_>, facts: &IssueFacts, pr: &HostPr, cwd: &Path) -> Result<bool> {
    if absent(cwd)
        || facts.entry.workflow.pending_merge.is_some()
        || !matches!(inspect(ctx, &facts.entry, cwd), Ok(Some(false)))
        || !unpushed_commits(ctx.cfg, cwd, &pr.head_branch).unwrap_or(false)
    {
        return Ok(false);
    }
    match unpublished(ctx, &facts.entry, pr, cwd) {
        Err(err) if err.is::<RepoWide>() => Err(err),
        found => Ok(found.is_ok()),
    }
}

pub(in crate::drive) fn settles(action: &FlowAction) -> bool {
    matches!(action, FlowAction::SpawnFix { reason, .. } if reason.starts_with(SETTLE))
}

pub(in crate::drive) fn route(
    ctx: &LaneCtx<'_>,
    worktrees: &dyn WorktreeManager,
    facts: &IssueFacts,
    action: FlowAction,
) -> Result<FlowAction> {
    let Some(pr) = facts.pr.as_ref() else {
        return Ok(action);
    };
    let resets = matches!(action, FlowAction::Update { .. } | FlowAction::SpawnFix { .. });
    if !resets && !uses_published_head(&action) {
        return Ok(action);
    }
    let Some(cwd) = worktrees.issue_worktree(ctx.repo_name, ctx.cfg, facts.entry.issue) else {
        return Ok(action);
    };
    let wait = |err: anyhow::Error| -> Result<FlowAction> {
        if err.is::<RepoWide>() {
            return Err(err);
        }
        let reason = if err.is::<Deferred>() {
            err.to_string()
        } else {
            format!(
                "{WAIT} on PR #{} at {}: {err}. Inspect git status and preserve the edits before retrying.",
                pr.number, pr.head_sha
            )
        };
        Ok(FlowAction::Wait { reason })
    };
    if let Some(settled) = settle::route(ctx, facts, pr, &cwd, &action).transpose() {
        return settled.or_else(wait);
    }
    if !resets {
        return if stranded(ctx, facts, pr, &cwd)? {
            publish(ctx, facts, pr, &cwd).or_else(wait)
        } else {
            Ok(action)
        };
    }
    if absent(&cwd) {
        return missing(ctx, &cwd, &pr.head_branch).map_or_else(wait, |()| Ok(action));
    }
    match inspect(ctx, &facts.entry, &cwd) {
        Ok(None) => return Ok(action),
        Ok(Some(false)) => return clean(ctx, facts, pr, &cwd, action).or_else(wait),
        Ok(Some(true)) => {
            if let Err(err) = verify(ctx, &facts.entry, pr, &cwd) {
                return wait(err);
            }
        }
        Err(err) => return wait(err),
    }
    Ok(recover(ctx, facts, pr, &cwd))
}

fn recover(ctx: &LaneCtx<'_>, facts: &IssueFacts, pr: &HostPr, cwd: &Path) -> FlowAction {
    let base = format!("origin/{}", ctx.cfg.integration);
    let mut files = shared_changed_files(ctx.cfg, cwd, &base, &pr.head_sha);
    files.truncate(12);
    let overlap = if files.is_empty() {
        String::new()
    } else {
        format!(" Check overlapping files for conflicts: {}.", files.join(", "))
    };
    let reason = format!("{RECOVER} Inspect git status and both staged and unstaged diffs, including untracked files. Preserve all existing edits. Resolve the prior findings and integrate {base} safely.{overlap} Never reset, stash, overwrite or discard work. Stop if ownership or HEAD changes or any edit is unclear.");
    let problem = "has unfinished edits and needs an integration update";
    fix_or_escalate(facts, pr, reason, problem)
}

fn left_by_lane(attempt: &FixAttempt) -> Option<&'static str> {
    let [end, start, before @ ..] = attempt.events.as_slice() else {
        return None;
    };
    if end.kind != "lane-ended" || start.kind != "spawn-fix" || end.data.get("lane") != start.data.get("lane") {
        return None;
    }
    if before.iter().any(|e| e.kind == "conflict-resumed") {
        Some("is blocked after a fix lane resumed its interrupted merge and left edits")
    } else if attempt.reason.as_ref().is_some_and(|reason| reason.starts_with(SETTLE)) {
        Some(AFTER_SETTLING)
    } else {
        None
    }
}

fn leftovers(ctx: &LaneCtx<'_>, cwd: &Path) -> Vec<String> {
    match state(ctx, cwd) {
        Ok(State::Plain) => edited_files(ctx.cfg, cwd).unwrap_or_default(),
        _ => Vec::new(),
    }
}

pub(in crate::drive) fn ask_again(
    ctx: &LaneCtx<'_>,
    worktrees: &dyn WorktreeManager,
    facts: &IssueFacts,
    action: FlowAction,
) -> Result<FlowAction> {
    let entry = &facts.entry;
    let waits = matches!(&action, FlowAction::Wait { reason } if reason.starts_with(WAIT));
    let recovers = matches!(&action, FlowAction::SpawnFix { reason, .. } if reason.starts_with(RECOVER));
    if !waits && !recovers && !needs_checkout(&action) {
        return Ok(action);
    }
    let (Some(pr), Some(cwd)) = (
        facts.pr.as_ref(),
        worktrees.issue_worktree(ctx.repo_name, ctx.cfg, entry.issue),
    ) else {
        return Ok(action);
    };
    let answered = ctx.store.with(|s| s.merge_retry_answered(&entry.repo, entry.issue))?;
    let since = if recovers {
        settle::gave_up(ctx, entry)?
    } else if answered {
        Some(AFTER_ANSWER)
    } else {
        left_by_lane(&ctx.store.with(|s| s.conflict_attempt(entry))?)
    };
    let Some(since) = since.filter(|_| unowned(entry, ctx.lanes, &cwd).is_ok()) else {
        return Ok(action);
    };
    let left = leftovers(ctx, &cwd);
    if !answered && left.is_empty() {
        return Ok(action);
    }
    let why = match &action {
        FlowAction::Wait { reason } => reason.clone(),
        _ => match settled(ctx, entry, &pr.head_branch, &cwd, true) {
            Ok(()) => return Ok(action),
            Err(err) => format!("{err:#}."),
        },
    };
    Ok(ask(entry, pr, &cwd, since, &why, &left))
}

fn uncommitted(left: &[String]) -> String {
    if left.is_empty() {
        String::new()
    } else {
        format!(" Uncommitted files: {}.", name_files(left))
    }
}

pub(in crate::drive) fn name_edits(
    ctx: &LaneCtx<'_>,
    worktrees: &dyn WorktreeManager,
    facts: &IssueFacts,
    action: FlowAction,
) -> FlowAction {
    let FlowAction::EscalateAsk { question, options } = action else {
        return action;
    };
    let place = facts
        .pr
        .as_ref()
        .zip(worktrees.issue_worktree(ctx.repo_name, ctx.cfg, facts.entry.issue));
    let place = place.filter(|(_, cwd)| !absent(cwd));
    let left = place
        .as_ref()
        .map_or_default(|(_, cwd)| uncommitted(&leftovers(ctx, cwd)));
    let question = match place {
        Some((pr, cwd)) if !left.is_empty() && !question.contains(&left) => format!(
            "{question}\nThe checkout {} has edits that are not in the PR.{left} Drover left them as they are, and \
             another fix round goes on with them. Before you park the issue or work there by hand, commit and push \
             what belongs to {}, or move the rest out of the checkout.",
            cwd.display(),
            pr.head_branch
        ),
        _ => question,
    };
    FlowAction::EscalateAsk { question, options }
}

fn ask(entry: &QueueEntry, pr: &HostPr, cwd: &Path, since: &str, why: &str, left: &[String]) -> FlowAction {
    let left = uncommitted(left);
    FlowAction::EscalateAsk {
        question: format!(
            "{}#{} (PR #{}) {since} in {}: {why}{left} Drover left the checkout as it is. \
             Commit and push what belongs to {}, or move local work out of the checkout, then retry.",
            entry.repo,
            entry.issue,
            pr.number,
            cwd.display(),
            pr.head_branch
        ),
        options: vec![RETRY_MERGE_OPTION.into(), PARK_OPTION.into()],
    }
}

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
    ensure!(!unpushed_commits(ctx.cfg, cwd, branch)?, UNPUBLISHED);
    ensure!(!clean || !is_dirty(ctx.cfg, cwd)?, "uncommitted local edits");
    Ok(())
}

pub(in crate::drive) fn all_published(
    ctx: &LaneCtx<'_>,
    worktrees: &dyn WorktreeManager,
    entry: &QueueEntry,
    pr: &HostPr,
) -> Result<()> {
    let Some(cwd) = worktrees.issue_worktree(ctx.repo_name, ctx.cfg, entry.issue) else {
        return Ok(());
    };
    let local = format!("refs/heads/{}", pr.head_branch);
    let ahead = |dir: &Path, refs: &[&str]| unpublished_beyond(ctx.cfg, dir, refs, &pr.head_sha);
    if absent(&cwd) {
        let repo = cwd.with_file_name("repo.git");
        ensure!(!repo.join("HEAD").exists() || !ahead(&repo, &[&local])?, UNPUBLISHED);
        return Ok(());
    }
    ensure!(
        matches!(state(ctx, &cwd)?, State::Plain),
        "pending merge or broken checkout"
    );
    unowned(entry, ctx.lanes, &cwd)?;
    ensure!(!ahead(&cwd, &["HEAD", &local])?, UNPUBLISHED);
    ensure!(!is_dirty(ctx.cfg, &cwd)?, "uncommitted local edits");
    Ok(())
}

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
    let in_place: [(&str, Verify); 3] = [
        (RECOVER, verify),
        (SETTLE, settle::verify_checked),
        (PUBLISH, unpublished),
    ];
    let in_place = in_place.into_iter().find(|(from, _)| reason.starts_with(from));
    let checked = if let Some((_, check)) = in_place {
        let Some(cwd) = existing else { return Ok(None) };
        pr.ok_or_else(|| anyhow!("missing PR"))
            .and_then(|pr| check(ctx, entry, pr, &cwd))
            .map(|()| cwd)
    } else if let Err(err) = existing.map_or(Ok(()), |cwd| settled(ctx, entry, branch, &cwd, false)) {
        Err(err)
    } else {
        let Some(cwd) = prepare_verified_checkout(ctx, worktrees, entry, expected_pr, branch, spec, actor, report)?
        else {
            return Ok(None);
        };
        let verified = settled(ctx, entry, branch, &cwd, true)
            .and_then(|()| super::verify_dispatch(ctx.store, entry, ctx.cfg, ctx.lanes, &cwd, pr));
        if let Ok(Some(merge)) = verified {
            super::relist(ctx.store, entry, expected_pr, merge, actor)?;
            return Ok(None);
        }
        verified.map(|_| cwd)
    };
    match checked {
        Ok(cwd) => Ok(Some(cwd)),
        Err(err) if err.is::<RepoWide>() => Err(err),
        Err(err) => {
            entry.waiting = Some(format!("refused fix: {err}"));
            entry.updated_at = Store::now_ts();
            ctx.store.with(|s| s.queue_save_drive_expected(entry, expected_pr))?;
            Ok(None)
        }
    }
}
