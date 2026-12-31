pub(super) mod dirty;

use super::{LaneRunner, RepoConfig, Store, StoreAccess};
use crate::db::FixAttempt;
use crate::flow::FlowAction;
use crate::git::git_with_auth;
use crate::model::notes::record_findings;
use crate::model::{HostPr, IssueStage, QueueEntry, UpdateConflict};
use crate::worktree::manager::{repo_wide, Deferred, RepoWide};
use crate::worktree::{broken_checkout, merge_parent, pending_operation, resolve};
use anyhow::{anyhow, ensure, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const RESUMABLE: [IssueStage; 2] = [IssueStage::Fix, IssueStage::Queued];

#[derive(Debug)]
pub(super) struct Unresumable(String);

impl std::fmt::Display for Unresumable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unresumable {}

fn unresumable(err: &anyhow::Error) -> anyhow::Error {
    Unresumable(format!("{err:#}")).into()
}

pub(super) fn owner_question(
    ctx: &super::LaneCtx<'_>,
    worktrees: &dyn super::WorktreeManager,
    entry: &QueueEntry,
    pr: u64,
    err: &anyhow::Error,
) -> Option<String> {
    let why = err.downcast_ref::<Unresumable>()?;
    let place = worktrees
        .issue_worktree(ctx.repo_name, ctx.cfg, entry.issue)
        .map_or_default(|cwd| format!(" in {}", cwd.display()));
    let branch = entry.workflow.pr_head_branch.as_deref().unwrap_or("the PR branch");
    Some(format!(
        "{}#{} (PR #{pr}) has an interrupted merge of origin/{}{place} that Drover cannot resume: {why}. \
         Nothing in the checkout was changed. Finish the merge by hand and push it to {branch}, or abort it, keeping the \
         edits you need, then retry. A finished merge that is not pushed still blocks Drover.",
        entry.repo, entry.issue, ctx.cfg.integration
    ))
}

pub(super) fn keep_escalation(planned: &FlowAction, routed: FlowAction) -> FlowAction {
    match (planned, routed) {
        (FlowAction::EscalateAsk { question, options }, FlowAction::Wait { reason }) => FlowAction::EscalateAsk {
            question: format!("{question}\n{reason}"),
            options: options.clone(),
        },
        (_, routed) => routed,
    }
}

fn clear_stopped(
    ctx: &super::LaneCtx<'_>,
    worktrees: &dyn super::WorktreeManager,
    entry: &QueueEntry,
    pr: Option<&HostPr>,
    lane_live: bool,
) -> Result<()> {
    let Some(cwd) = worktrees.issue_worktree(ctx.repo_name, ctx.cfg, entry.issue) else {
        return Ok(());
    };
    let Some(started) = resolve::left_at(&cwd).filter(|_| !lane_live) else {
        return Ok(());
    };
    unowned(entry, ctx.lanes, &cwd)?;
    resolve::recover(ctx.cfg, &cwd, &super::pr_branch(pr, entry), &started)
}

pub(super) fn route_interrupted(
    ctx: &super::LaneCtx<'_>,
    worktrees: &dyn super::WorktreeManager,
    entry: &QueueEntry,
    pr: Option<&HostPr>,
    lane_live: bool,
    decided: FlowAction,
) -> Result<FlowAction> {
    match clear_stopped(ctx, worktrees, entry, pr, lane_live) {
        Err(err) if err.is::<RepoWide>() => return Err(err),
        Err(err) => {
            let reason = format!("cannot clear the update a stopped Drover left: {err}");
            return Ok(FlowAction::Wait { reason });
        }
        Ok(()) => {}
    }
    let Some(pr) = pr.filter(|pr| {
        pr.state.eq_ignore_ascii_case("open") && !pr.draft && pr.same_repo && pr.base_branch == ctx.cfg.integration
    }) else {
        return Ok(decided);
    };
    let pending = || {
        worktrees
            .issue_worktree(ctx.repo_name, ctx.cfg, entry.issue)
            .filter(|cwd| cwd.join(".git").exists())
            .is_some_and(|cwd| merge_parent(ctx.cfg, &cwd).is_ok_and(|parent| parent.is_some()))
    };
    if (matches!(decided, FlowAction::SpawnFix { .. } | FlowAction::EscalateAsk { .. })
        || dirty::needs_checkout(&decided))
        && RESUMABLE.contains(&entry.stage)
        && entry.workflow.update_conflict.is_none()
        && !lane_live
        && pending()
    {
        return Ok(FlowAction::Update {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
        });
    }
    Ok(decided)
}

pub(super) enum Tried {
    Held,
    Resumed,
    Ran(Result<super::UpdateOutcome>),
}

pub(super) fn try_update(
    ctx: &super::LaneCtx<'_>,
    worktrees: &dyn super::WorktreeManager,
    entry: &mut QueueEntry,
    expected: &super::ExpectedPrState,
    (branch, head): (&str, &str),
    actor: &str,
) -> Result<Tried> {
    let update = match update_checkout(ctx, worktrees, entry, expected, branch, actor) {
        Ok(None) => return Ok(Tried::Held),
        Ok(Some(cwd)) => update_or_resume(ctx, worktrees, entry, expected, (branch, head), &cwd, actor),
        Err(err) => Err(err),
    };
    Ok(match update {
        Ok(None) => Tried::Resumed,
        Ok(Some(outcome)) => Tried::Ran(Ok(outcome)),
        Err(err) if err.is::<RepoWide>() => return Err(err),
        Err(err) if err.is::<Deferred>() => {
            ctx.wait_for_lane(entry, expected, &err.to_string(), actor)?;
            Tried::Held
        }
        Err(err) => Tried::Ran(Err(err)),
    })
}

fn update_checkout(
    ctx: &super::LaneCtx<'_>,
    worktrees: &dyn super::WorktreeManager,
    entry: &mut QueueEntry,
    expected: &super::ExpectedPrState,
    branch: &str,
    actor: &str,
) -> Result<Option<PathBuf>> {
    if let Some(existing) = worktrees.issue_worktree(ctx.repo_name, ctx.cfg, entry.issue) {
        dirty::settled(ctx, entry, branch, &existing, false)?;
    }
    ctx.prepare_or_hold(worktrees, entry, expected, branch, actor)
}

fn update_or_resume(
    ctx: &super::LaneCtx<'_>,
    worktrees: &dyn super::WorktreeManager,
    entry: &QueueEntry,
    expected: &super::ExpectedPrState,
    (branch, head): (&str, &str),
    cwd: &Path,
    actor: &str,
) -> Result<Option<super::UpdateOutcome>> {
    if RESUMABLE.contains(&entry.stage) && cwd.join(".git").exists() && merge_parent(ctx.cfg, cwd)?.is_some() {
        ensure!(expected.matches(entry), "PR changed during conflict repair");
        idle(entry, ctx.lanes, cwd, &RESUMABLE)?;
        same_head(entry, head)?;
        resume(ctx.store, ctx.lanes, ctx.cfg, cwd, entry, true, actor)?;
        return Ok(None);
    }
    if cwd.join(".git").exists() {
        unowned(entry, ctx.lanes, cwd)?;
    }
    let stop = || ctx.stopping();
    let update = resolve::Prepared {
        cwd,
        branch,
        head,
        stop: &stop,
    };
    worktrees
        .update_prepared(ctx.repo_name, ctx.cfg, entry.issue, &update)
        .map(Some)
}

fn same_head(entry: &QueueEntry, head: &str) -> Result<()> {
    let started = entry.head_sha.as_deref().unwrap_or("an unknown commit");
    if started == head {
        return Ok(());
    }
    Err(Unresumable(format!(
        "the PR head moved from {started} to {head} since the interrupted fix started, \
         so a finished merge must include {head} before it can be pushed"
    ))
    .into())
}

const INSTRUCTIONS: &str = "An interrupted integration merge is still in progress (MERGE_HEAD). \
    Inspect git status and the unmerged index. Keep existing resolutions and finish this merge in place. \
    Do not abort, reset, stash, start another merge or discard edits. Stop if HEAD, the branch or the merge \
    parent no longer matches. Resolve only the conflict files, stage them explicitly, review the staged diff \
    and commit the merge before testing. If the reason names files edited outside the conflict, \
    review each one with git status and git diff AUTO_MERGE. Keep every such edit, and commit it only when it \
    clearly belongs to this change. Leave an edit that does not belong uncommitted and name the file in your \
    final message: Drover asks the owner about it. If one is unclear, stop and name the file.";

fn original_conflict(entry: &QueueEntry, attempt: &FixAttempt, integration: &str) -> Result<UpdateConflict> {
    let [ended, started, conflict] = attempt.events.as_slice() else {
        anyhow::bail!("missing interrupted repair history");
    };
    let pr = entry.pr_number.ok_or_else(|| anyhow!("missing PR"))?;
    let branch = entry
        .workflow
        .pr_head_branch
        .as_deref()
        .ok_or_else(|| anyhow!("missing branch"))?;
    let head = entry.head_sha.as_deref().ok_or_else(|| anyhow!("missing head"))?;
    let round = started.data.get("round").and_then(serde_json::Value::as_u64);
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
            && (round == Some(u64::from(entry.round))
                || (entry.stage == IssueStage::Queued && round == Some(u64::from(entry.round) + 1))),
        "the most recent lane was not this PR's interrupted fix"
    );
    ensure!(
        matches!(conflict.kind.as_str(), "update-conflict" | "conflict-resumed")
            && conflict.data.get("pr").and_then(serde_json::Value::as_u64) == Some(pr)
            && conflict.data.get("head_sha").and_then(serde_json::Value::as_str) == Some(head),
        "no matching conflict for this PR head"
    );
    let paths = |key: &str| -> Result<Vec<String>> {
        Ok(conflict
            .data
            .get(key)
            .map_or_else(|| Ok(Vec::new()), |paths| serde_json::from_value(paths.clone()))?)
    };
    let recorded = UpdateConflict {
        head: head.into(),
        files: paths("files")?,
        extra: paths("extra")?,
    };
    let reason = format!("merging origin/{integration} conflicts in {}", recorded.scope());
    ensure!(
        !recorded.files.is_empty() && attempt.reason.as_ref() == Some(&reason),
        "the last fix was not for this integration conflict"
    );
    Ok(recorded)
}

fn idle(entry: &QueueEntry, lanes: &dyn LaneRunner, cwd: &Path, stages: &[IssueStage]) -> Result<()> {
    ensure!(
        stages.contains(&entry.stage) && entry.lane.is_none() && !entry.pr_draft,
        "not an idle fix"
    );
    unowned(entry, lanes, cwd).map_err(|err| if err.is::<Deferred>() { anyhow!("{err}") } else { err })
}

fn unowned(entry: &QueueEntry, lanes: &dyn LaneRunner, cwd: &Path) -> Result<()> {
    for lane in repo_wide(lanes.list_lanes(None))? {
        let owned = lane.repo.as_deref() == Some(&entry.repo) && lane.issue == Some(entry.issue);
        let inside = !lane.cwd.is_empty() && crate::process::path_eq_or_inside(Path::new(&lane.cwd), cwd);
        ensure!(
            !(owned || inside) || matches!(lane.state.as_str(), "done" | "exited" | "gone"),
            Deferred::in_use(&lane.name)
        );
    }
    Ok(())
}

pub(super) struct PendingMerge {
    id: String,
    extra: Vec<String>,
}

fn verify_merge(cfg: &RepoConfig, cwd: &Path, branch: &str, conflict: &UpdateConflict) -> Result<PendingMerge> {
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
    let snapshot = rev("AUTO_MERGE^{tree}")?;
    let mut extra = BTreeSet::new();
    for paths in [
        git(&["ls-files", "--others", "--exclude-standard", "-z"])?,
        git(&["diff", "--name-only", "--no-renames", "-z", &snapshot, "--"])?,
        git(&["diff", "--cached", "--name-only", "--no-renames", "-z", &snapshot, "--"])?,
    ] {
        extra.extend(
            paths
                .split_terminator('\0')
                .filter(|path| !conflict.files.iter().any(|f| f == path))
                .map(ToOwned::to_owned),
        );
    }
    Ok(PendingMerge {
        id: format!("{parent} {snapshot}"),
        extra: extra.into_iter().collect(),
    })
}

pub fn resume(
    store: StoreAccess<'_>,
    lanes: &dyn LaneRunner,
    cfg: &RepoConfig,
    cwd: &Path,
    entry: &QueueEntry,
    apply: bool,
    actor: &str,
) -> Result<UpdateConflict> {
    ensure!(entry.workflow.update_conflict.is_none(), "a conflict is already queued");
    let attempt = store.with(|s| {
        ensure!(
            !s.has_open_ask(&entry.repo, entry.issue)?,
            "waiting for an owner answer"
        );
        s.conflict_attempt(entry)
    })?;
    idle(entry, lanes, cwd, &RESUMABLE)?;
    let mut conflict = original_conflict(entry, &attempt, &cfg.integration).map_err(|err| unresumable(&err))?;
    let branch = entry
        .workflow
        .pr_head_branch
        .as_deref()
        .ok_or_else(|| anyhow!("missing branch"))?;
    let merge = verify_merge(cfg, cwd, branch, &conflict).map_err(|err| unresumable(&err))?;
    conflict.extra = merge.extra;
    idle(entry, lanes, cwd, &RESUMABLE)?;
    if apply {
        let mut next = entry.clone();
        next.workflow.conflicted(conflict.clone());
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
                &format!(
                    "{INSTRUCTIONS}\nExpected MERGE_HEAD and AUTO_MERGE: {}\n{previous}",
                    merge.id
                ),
            );
        }
        ensure!(
            store.with(|s| s.restore_conflict(entry, &next, &merge.id, actor))?,
            "queue changed during inspection"
        );
    }
    Ok(conflict)
}

pub(super) fn verify_dispatch(
    store: StoreAccess<'_>,
    entry: &QueueEntry,
    cfg: &RepoConfig,
    lanes: &dyn LaneRunner,
    cwd: &Path,
    pr: Option<&HostPr>,
) -> Result<Option<PendingMerge>> {
    let recovery = if entry.workflow.update_conflict.is_some() {
        store
            .with(|s| s.conflict_attempt(entry))?
            .events
            .into_iter()
            .next()
            .filter(|event| event.kind == "conflict-resumed")
    } else {
        None
    };
    if recovery.is_none() && (!cwd.join(".git").exists() || merge_parent(cfg, cwd)?.is_none()) {
        return Ok(None);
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
        event.data.get("merge").and_then(serde_json::Value::as_str) == Some(&merge.id)
            && event.data.get("pr").and_then(serde_json::Value::as_u64) == entry.pr_number
            && event.data.get("head_sha").and_then(serde_json::Value::as_str) == Some(&conflict.head),
        "queued merge changed before dispatch"
    );
    idle(entry, lanes, cwd, &RESUMABLE)?;
    let arrived = merge.extra.iter().any(|path| !conflict.extra.contains(path));
    Ok(arrived.then_some(merge))
}

pub(super) fn relist(
    store: StoreAccess<'_>,
    entry: &mut QueueEntry,
    expected: &super::ExpectedPrState,
    merge: PendingMerge,
    actor: &str,
) -> Result<()> {
    let relisted = store.with(|s| {
        let Some(before) = s
            .queue_get(&entry.repo, entry.issue)?
            .filter(|before| expected.matches(before))
        else {
            return Ok(None);
        };
        let mut next = before.clone();
        let Some(conflict) = next.workflow.update_conflict.as_mut() else {
            return Ok(None);
        };
        conflict.extra = merge.extra;
        next.updated_at = Store::now_ts();
        next.waiting = Some("more files were edited in the interrupted merge; ready for fix lane".into());
        Ok(s.restore_conflict(&before, &next, &merge.id, actor)?.then_some(next))
    })?;
    if let Some(next) = relisted {
        *entry = next;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
