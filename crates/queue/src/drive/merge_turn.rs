use super::premerge::MOVING_BASE;
use super::slot::LEFTOVER_WAIT;
use super::{body_gate, checks, is_open_ready_same_repo_pr, LaneCtx, PrSnapshot, LAND_HOLD_WAIT, SERIAL_WAIT};
use crate::check_runner::{FELL_BACK, REST_HERE, RUNNER_WAIT, WORKER_WAIT};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store};
use crate::flow::{unresolved_blockers, FlowAction, IssueFacts};
use crate::heavy::{commands, HEAVY_WAIT};
use crate::model::{CheckState, HostPr, IssueStage, MergeTurn, QueueEntry};
use anyhow::Result;
use std::collections::{HashSet, VecDeque};

const IN_LINE: &str = "ready, merges after PR #";
const MOVING: [&str; 16] = [
    IN_LINE,
    "lane working (",
    checks::RUNNING,
    WORKER_WAIT,
    RUNNER_WAIT,
    FELL_BACK,
    REST_HERE,
    "waiting for Drover to update to ",
    LEFTOVER_WAIT,
    HEAVY_WAIT,
    commands::WAIT,
    commands::TURN_WAIT,
    SERIAL_WAIT,
    LAND_HOLD_WAIT,
    body_gate::PUSH_WAIT,
    MOVING_BASE,
];

fn limit(cfg: &RepoConfig) -> Option<i64> {
    (cfg.merge_turn_secs > 0 && cfg.batch_limit().is_none())
        .then(|| i64::try_from(cfg.merge_turn_secs).unwrap_or(i64::MAX))
}

fn holds(turn: MergeTurn, limit: i64, now: i64) -> bool {
    now.saturating_sub(turn.since) < limit
}

fn next(entries: &[QueueEntry]) -> MergeTurn {
    let last = entries.iter().filter_map(|e| e.workflow.merge_turn).map(|t| t.place);
    MergeTurn {
        place: last.max().map_or(1, |place| place.saturating_add(1)),
        since: Store::now_ts(),
    }
}

fn update_failed(entry: &QueueEntry, pr: &HostPr) -> bool {
    let retry = entry.workflow.merge_retry.as_ref();
    retry.is_some_and(|r| r.update_error.is_some() && r.is_for(pr))
}

fn moves(entry: &QueueEntry) -> bool {
    let Some(waiting) = entry.waiting.as_deref() else {
        return true;
    };
    let retry = entry.workflow.merge_retry.as_ref();
    MOVING.iter().any(|known| waiting.starts_with(known))
        || waiting.starts_with("PR #") && waiting.ends_with(" checks pending")
        || retry.is_some_and(|r| r.note() == waiting)
}

fn can_land(entry: &QueueEntry, done: &HashSet<u64>) -> bool {
    matches!(
        entry.stage,
        IssueStage::Queued | IssueStage::Checking | IssueStage::Review | IssueStage::Verify
    ) && entry.pr_number.is_some()
        && !entry.pr_draft
        && !entry.has_claim()
        && moves(entry)
        && unresolved_blockers(entry, done).is_empty()
}

fn fits(cfg: &RepoConfig, pr: &HostPr) -> bool {
    is_open_ready_same_repo_pr(pr) && pr.mergeable && pr.base_branch == cfg.integration
}

pub(super) fn take(ctx: &LaneCtx, entry: &mut QueueEntry) -> Result<()> {
    let Some(limit) = limit(ctx.cfg) else {
        return Ok(());
    };
    let now = Store::now_ts();
    if !entry.workflow.merge_turn.is_some_and(|t| holds(t, limit, now)) {
        let entries = ctx.store.with(|s| s.queue_list(Some(ctx.repo_name), false))?;
        entry.workflow.merge_turn = Some(next(&entries));
    }
    Ok(())
}

pub(super) fn wait(
    ctx: &LaneCtx,
    entry: &mut QueueEntry,
    pr: &HostPr,
    done: &HashSet<u64>,
    prs: &mut PrSnapshot<'_>,
) -> Result<Option<String>> {
    let sent = entry.workflow.pending_merge.as_ref();
    let sent = sent.is_some_and(|target| target.matches(pr, &ctx.cfg.integration));
    let Some(limit) = limit(ctx.cfg).filter(|_| !sent) else {
        return Ok(None);
    };
    let entries = ctx.store.with(|s| s.queue_list(Some(ctx.repo_name), false))?;
    let mine = entry.workflow.merge_turn.unwrap_or_else(|| next(&entries));
    let now = Store::now_ts();
    let mut ahead: Vec<(u64, u64, &QueueEntry)> = entries
        .iter()
        .filter(|e| e.issue != entry.issue && can_land(e, done))
        .filter_map(|e| Some((e.workflow.merge_turn?, e.pr_number?, e)))
        .filter(|(turn, ..)| turn.place < mine.place && holds(*turn, limit, now))
        .map(|(turn, number, e)| (turn.place, number, e))
        .collect();
    ahead.sort_unstable_by_key(|(place, number, _)| (*place, *number));
    for (_, number, peer) in ahead {
        let issue = peer.issue;
        let asks = ctx.store.with(|s| s.has_open_ask(ctx.repo_name, issue))?;
        let can_merge = |pr: HostPr| fits(ctx.cfg, &pr) && !update_failed(peer, &pr);
        if !asks && prs.lookup_tracked_pr(number).is_ok_and(can_merge) {
            entry.workflow.merge_turn = Some(mine);
            return Ok(Some(format!(
                "{IN_LINE}{number} (issue #{issue}), which is ahead in line"
            )));
        }
    }
    Ok(None)
}

pub(super) fn give_up(
    ctx: &LaneCtx,
    entry: &mut QueueEntry,
    expected: &ExpectedPrState,
    facts: &IssueFacts,
    decided: &FlowAction,
) -> Result<()> {
    let out = facts.open_ask
        || facts.checks == CheckState::Fail
        || matches!(
            decided,
            FlowAction::SpawnFix { .. } | FlowAction::EscalateAsk { .. } | FlowAction::SpawnImpl
        );
    if out && entry.workflow.merge_turn.take().is_some() {
        let clear = |e: &mut QueueEntry| e.workflow.merge_turn = None;
        ctx.store
            .with(|s| edit(s, ctx.repo_name, entry.issue, expected, clear))?;
    }
    Ok(())
}

fn edit(
    store: &Store,
    repo: &str,
    issue: u64,
    expected: &ExpectedPrState,
    change: impl FnOnce(&mut QueueEntry),
) -> Result<bool> {
    store.in_immediate_tx(|s| {
        let Some(fresh) = s.queue_get(repo, issue)?.filter(|e| !e.stage.is_terminal()) else {
            return Ok(false);
        };
        let mut entry = fresh.clone();
        change(&mut entry);
        entry.updated_at = Store::now_ts();
        s.queue_save_drive_in_tx(&fresh, &entry, expected, false)
    })
}

pub(super) fn first(cfg: &RepoConfig, batching: bool, queues: [&mut VecDeque<u64>; 2], entries: &[QueueEntry]) {
    if batching || limit(cfg).is_none() {
        return;
    }
    let place = |issue: u64| {
        let entry = entries.iter().find(|e| e.issue == issue);
        entry.and_then(|e| e.workflow.merge_turn).map_or(u64::MAX, |t| t.place)
    };
    for queue in queues {
        queue.make_contiguous().sort_by_key(|issue| place(*issue));
    }
}

#[cfg(test)]
pub(super) mod tests;
