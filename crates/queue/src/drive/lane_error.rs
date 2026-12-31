use super::{
    impl_retry_backoff_secs, verify_checkout, CheckoutSpec, DriveReport, ExpectedPrState, FlowAction, LaneCtx,
    QueueEntry, Store, WorktreeManager,
};
use crate::model::{IssueStage, LaneError, LaneStep};
use crate::worktree::manager::{repo_wide, Deferred, RepoWide};
use anyhow::{Error, Result};
use serde_json::json;
use std::path::{Path, PathBuf};

pub(crate) fn waits(entry: &QueueEntry) -> bool {
    let is_note = |waiting: &str| {
        entry
            .workflow
            .lane_errors
            .iter()
            .any(|(step, e)| e.note(*step) == waiting)
    };
    let waiting = entry.waiting.as_deref();
    waiting.is_some_and(|w| Deferred::is_reason(w) || is_note(w))
}

pub(crate) fn paused(entry: &QueueEntry) -> Option<String> {
    let errors = entry.workflow.lane_errors.iter();
    let (step, last) = errors.max_by_key(|(_, e)| e.retry_at)?;
    (last.retry_at > Store::now_ts()).then(|| last.note(*step))
}

pub(super) fn pause(entry: &QueueEntry, decided: FlowAction) -> FlowAction {
    let starts = matches!(
        decided,
        FlowAction::RunChecks { .. }
            | FlowAction::Update { .. }
            | FlowAction::SpawnPreImpl { .. }
            | FlowAction::SpawnImpl
            | FlowAction::SpawnReview { .. }
            | FlowAction::SpawnVerify { .. }
            | FlowAction::SpawnFix { .. }
            | FlowAction::SpawnSpike
    );
    let held = if starts { paused(entry) } else { None };
    held.map_or(decided, |reason| FlowAction::Wait { reason })
}

impl LaneCtx<'_> {
    pub(super) fn tell_paused(&self, report: &mut DriveReport) -> Result<()> {
        for entry in self.store.with(|s| s.queue_list(Some(self.repo_name), false))? {
            let Some(note) = paused(&entry).filter(|_| !entry.is_claimed_at(Store::now_ts())) else {
                continue;
            };
            report
                .actions
                .push(format!("{}#{}: {note}", self.repo_name, entry.issue));
            let owners_turn = matches!(entry.stage, IssueStage::Parked | IssueStage::WaitingAsk)
                || self.store.with(|s| s.has_open_ask(self.repo_name, entry.issue))?;
            report.lane_failed |= !owners_turn;
        }
        Ok(())
    }

    pub(super) fn prepare(
        &self,
        worktrees: &dyn WorktreeManager,
        issue: u64,
        branch: &str,
        actor: &str,
    ) -> Result<PathBuf> {
        let (cwd, saved) = worktrees.prepare_for_lane(self.repo_name, self.cfg, issue, branch, self.lanes)?;
        if let Some(saved) = saved {
            let data = json!({"branch": branch, "path": cwd, "saved": saved});
            let told = |s: &Store| s.append_event(self.repo_name, Some(issue), "worktree-repaired", actor, &data);
            repo_wide(self.store.with(told))?;
        }
        Ok(cwd)
    }

    pub(crate) fn prepare_or_hold(
        &self,
        worktrees: &dyn WorktreeManager,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        branch: &str,
        actor: &str,
    ) -> Result<Option<PathBuf>> {
        let tried = self.prepare(worktrees, entry.issue, branch, actor);
        self.ready_or_hold(entry, expected, actor, tried)
    }

    pub(super) fn ready_or_hold<T>(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        actor: &str,
        tried: Result<T>,
    ) -> Result<Option<T>> {
        match tried {
            Ok(ready) => {
                self.checkout_ready(entry, expected, actor)?;
                Ok(Some(ready))
            }
            Err(err) => {
                self.hold_failed(entry, expected, LaneStep::Worktree, err, actor)?;
                Ok(None)
            }
        }
    }

    fn checkout_ready(&self, entry: &mut QueueEntry, expected: &ExpectedPrState, actor: &str) -> Result<()> {
        let failed = entry.workflow.lane_errors.remove(&LaneStep::Worktree);
        let old = |w: &str| Deferred::is_reason(w) || failed.as_ref().is_some_and(|e| e.note(LaneStep::Worktree) == w);
        let told = entry.waiting.as_deref().is_some_and(old);
        if told {
            entry.waiting = None;
        }
        if told || failed.is_some() {
            self.save_errors(entry, expected, None, actor)?;
        }
        Ok(())
    }

    fn save_errors(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        event: Option<&serde_json::Value>,
        actor: &str,
    ) -> Result<()> {
        entry.updated_at = Store::now_ts();
        let saved = self
            .store
            .with(|s| s.queue_save_lane_error(entry, expected, event, actor));
        repo_wide(saved).map(drop)
    }

    pub(super) fn hold_failed(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        step: LaneStep,
        err: Error,
        actor: &str,
    ) -> Result<()> {
        if err.is::<RepoWide>() {
            return Err(err);
        }
        if err.is::<Deferred>() {
            return self.wait_for_lane(entry, expected, &err.to_string(), actor);
        }
        let error = self.cfg.scrub(&format!("{err:#}"));
        let event = json!({"step": step, "error": error});
        let before = entry.workflow.lane_errors.get(&step).map_or(0, |e| e.tries);
        let tries = before.saturating_add(1);
        let pause_secs = impl_retry_backoff_secs(tries, None).unwrap_or_default();
        let failed = LaneError {
            error,
            tries,
            pause_secs,
            retry_at: Store::now_ts().saturating_add(pause_secs),
        };
        if entry.lane.is_none() {
            entry.waiting = Some(failed.note(step));
        }
        entry.workflow.lane_errors.insert(step, failed);
        self.save_errors(entry, expected, (before == 0).then_some(&event), actor)
    }

    pub(super) fn wait_for_lane(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        reason: &str,
        actor: &str,
    ) -> Result<()> {
        if entry.waiting.as_deref() == Some(reason) {
            return Ok(());
        }
        entry.waiting = Some(reason.to_string());
        self.save_errors(entry, expected, None, actor)
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "prepare+verify helper threads lane context, worktrees, entry, expected PR, branch, spec, actor, and report"
)]
pub(super) fn prepare_verified_checkout(
    ctx: &LaneCtx,
    worktrees: &dyn WorktreeManager,
    entry: &mut QueueEntry,
    expected: &ExpectedPrState,
    branch: &str,
    spec: &CheckoutSpec<'_>,
    actor: &str,
    report: &mut DriveReport,
) -> Result<Option<PathBuf>> {
    let Some(cwd) = ctx.prepare_or_hold(worktrees, entry, expected, branch, actor)? else {
        return Ok(None);
    };
    let (repo, cfg, store) = (ctx.repo_name, ctx.cfg, ctx.store);
    let at: &Path = &cwd;
    let verified = verify_checkout(repo, cfg, store, worktrees, at, entry, expected, spec, report)?;
    Ok(verified.then_some(cwd))
}

#[cfg(test)]
pub(super) mod tests;
