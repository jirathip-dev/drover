use super::{DriveReport, LaneCtx, WorktreeManager};
use crate::db::{ExpectedPrState, PendingDriveAsk, Store};
use crate::flow::{FlowAction, IssueFacts};
use crate::host::{MergeDeferred, MergeRefused, RepoHost};
use crate::model::{
    AskRecord, HostPr, MergeRetry, QueueEntry, MERGE_ASK_KIND, PARK_FOR_INSPECTION_OPTION, RETRY_STUCK_MERGE_OPTION,
};
use anyhow::Result;
use serde_json::json;

pub(crate) const MERGE_TRIES: u32 = 3;
const REFUSED_SECS: i64 = 60;
pub(crate) const UNCONFIRMED_SECS: i64 = 600;

pub(super) fn pause(first: i64, tries: u32) -> i64 {
    first.saturating_mul(1_i64 << tries.saturating_sub(1).min(6))
}

pub(super) fn refreshed(entry: &mut QueueEntry, from: &str, to: &str) {
    if let Some(retry) = entry.workflow.merge_retry.as_mut().filter(|r| r.head == from) {
        retry.refresh = false;
        retry.update_error = None;
        retry.head = to.to_string();
    }
}

pub(super) fn refresh_failed(entry: &mut QueueEntry, head: &str, why: &str) {
    let retry = entry.workflow.merge_retry.as_mut();
    if let Some(retry) = retry.filter(|r| r.refresh && r.head == head) {
        retry.refresh = false;
        retry.update_error = Some(why.to_string());
        retry.retry_at = Store::now_ts().saturating_add(pause(REFUSED_SECS, retry.tries));
    }
}

pub(super) fn route(facts: &IssueFacts, action: FlowAction) -> FlowAction {
    let (FlowAction::Merge { pr_number, .. }, Some(pr)) = (&action, &facts.pr) else {
        return action;
    };
    let retry = facts.entry.workflow.merge_retry.as_ref();
    if retry.is_some_and(|r| r.refresh && r.is_for(pr)) {
        return FlowAction::Update {
            pr_number: *pr_number,
            head_sha: pr.head_sha.clone(),
        };
    }
    action
}

pub(super) enum Gate {
    Go,
    Wait,
    Landed(Box<HostPr>),
}

pub(super) struct Merging<'a> {
    pub(super) ctx: &'a LaneCtx<'a>,
    pub(super) host: &'a dyn RepoHost,
    pub(super) worktrees: &'a dyn WorktreeManager,
    pub(super) actor: &'a str,
    pub(super) pr: &'a HostPr,
}

impl Merging<'_> {
    pub(super) fn gate(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<Gate> {
        let Some(mut retry) = entry.workflow.merge_retry.clone().filter(|r| r.is_for(self.pr)) else {
            return Ok(Gate::Go);
        };
        if retry.retry_at > Store::now_ts() {
            self.wait(entry, expected, &retry.note())?;
            return Ok(Gate::Wait);
        }
        if retry.unconfirmed {
            let now = match self.host.get_pr(self.pr.number) {
                Ok(pr) => pr,
                Err(err) => {
                    self.say(entry, report, &format!("cannot tell whether the PR merged: {err:#}"));
                    return Ok(Gate::Wait);
                }
            };
            if now.state.eq_ignore_ascii_case("merged") {
                return Ok(Gate::Landed(Box::new(now)));
            }
            if !now.state.eq_ignore_ascii_case("open") || now.head_sha != self.pr.head_sha {
                return Ok(Gate::Wait);
            }
        }
        let (repo, cfg) = (self.ctx.repo_name, self.ctx.cfg);
        let conflicts = self.worktrees.conflicts_with_integration(repo, cfg, &self.pr.head_sha);
        let clean = matches!(conflicts, Ok(false));
        let conflicts = conflicts.unwrap_or_else(|err| {
            self.say(entry, report, &format!("conflict check failed: {err:#}"));
            false
        });
        if retry.tries >= MERGE_TRIES && (!conflicts || retry.update_error.is_some()) {
            if clean && self.retry_by_rule(entry, expected, &retry, report)? {
                return Ok(Gate::Go);
            }
            self.ask(entry, expected, &retry, report, opened_asks)?;
            return Ok(Gate::Wait);
        }
        if !conflicts {
            return Ok(Gate::Go);
        }
        if retry.update_error.is_some() {
            retry.tries = retry.tries.saturating_add(1);
        }
        retry.unconfirmed = false;
        retry.refresh = true;
        entry.workflow.pending_merge = None;
        entry.workflow.merge_retry = Some(retry);
        entry.updated_at = Store::now_ts();
        if self.ctx.store.with(|s| s.queue_save_drive_expected(entry, expected))? {
            self.say(
                entry,
                report,
                &format!("conflicts with `{}`, updating it", cfg.integration),
            );
        }
        Ok(Gate::Wait)
    }

    pub(super) fn failed(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        err: &anyhow::Error,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        let empty = err.downcast_ref::<MergeRefused>().is_some_and(|r| r.empty);
        if empty && self.all_published(entry).is_ok() {
            let left = self.nothing_left().ok().flatten();
            self.ask_empty(entry, expected, left, report, opened_asks)?;
            return Ok(true);
        }
        let (reason, unconfirmed, refresh) = if let Some(deferred) = err.downcast_ref::<MergeDeferred>() {
            (&deferred.0, true, false)
        } else if let Some(refused) = err.downcast_ref::<MergeRefused>() {
            (&refused.reason, false, refused.refresh)
        } else {
            return Ok(false);
        };
        let before = entry.workflow.merge_retry.take().filter(|r| r.is_for(self.pr));
        let tries = before.as_ref().map_or(0, |r| r.tries).saturating_add(1);
        let first = if unconfirmed { UNCONFIRMED_SECS } else { REFUSED_SECS };
        let retry = MergeRetry {
            pr: self.pr.number,
            head: self.pr.head_sha.clone(),
            tries,
            retry_at: Store::now_ts().saturating_add(pause(first, tries)),
            reason: self.ctx.cfg.scrub(reason),
            unconfirmed,
            refresh: refresh && tries < MERGE_TRIES,
            update_error: before.and_then(|r| r.update_error),
            fix: false,
        };
        let data = json!({"pr": retry.pr, "head_sha": retry.head, "reason": retry.reason, "try": tries,
            "retry_at": retry.retry_at});
        let reason = retry.reason.clone();
        if !unconfirmed {
            entry.workflow.pending_merge = None;
        }
        entry.waiting = Some(retry.note());
        entry.workflow.merge_retry = Some(retry);
        self.record(entry, expected, &data, &reason, report)?;
        Ok(true)
    }

    pub(super) fn note_failure(&self, issue: u64, error: &str) -> Result<()> {
        let data = json!({"pr": self.pr.number, "head_sha": self.pr.head_sha, "error": error});
        self.ctx
            .store
            .with(|s| s.append_event(self.ctx.repo_name, Some(issue), "merge-failed", self.actor, &data))?;
        Ok(())
    }

    pub(super) fn law_refused(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        reason: &str,
        report: &mut DriveReport,
    ) -> Result<()> {
        if entry.waiting.as_deref() == Some(reason) {
            return Ok(());
        }
        entry.waiting = Some(reason.to_string());
        let data = json!({"pr": self.pr.number, "head_sha": self.pr.head_sha, "reason": reason});
        self.record(entry, expected, &data, reason, report)
    }

    fn record(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        data: &serde_json::Value,
        reason: &str,
        report: &mut DriveReport,
    ) -> Result<()> {
        entry.updated_at = Store::now_ts();
        let saved = self.ctx.store.with(|s| {
            let saved = s.queue_save_drive_expected(entry, expected)?;
            if saved {
                s.append_event(self.ctx.repo_name, Some(entry.issue), "merge-refused", self.actor, data)?;
            }
            Ok(saved)
        })?;
        if saved {
            report
                .actions
                .push(format!("{}#{}: {reason}", self.ctx.repo_name, entry.issue));
        }
        Ok(())
    }

    pub(super) fn wait(&self, entry: &mut QueueEntry, expected: &ExpectedPrState, note: &str) -> Result<()> {
        if entry.waiting.as_deref() != Some(note) {
            entry.waiting = Some(note.to_string());
            entry.updated_at = Store::now_ts();
            self.ctx.store.with(|s| s.queue_save_drive_expected(entry, expected))?;
        }
        Ok(())
    }

    pub(super) fn say(&self, entry: &QueueEntry, report: &mut DriveReport, what: &str) {
        report.actions.push(format!(
            "{}#{}: PR #{} {what}",
            self.ctx.repo_name, entry.issue, self.pr.number
        ));
    }

    fn retry_by_rule(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        retry: &MergeRetry,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let offered = [RETRY_STUCK_MERGE_OPTION.to_string()];
        let Some(rule) = self.ctx.cfg.auto_answer(MERGE_ASK_KIND, &offered) else {
            return Ok(false);
        };
        let evidence = json!({"head_sha": retry.head, "checks": "pass", "review": "pass", "conflicts": false,
            "tries": retry.tries, "reason": retry.note()});
        let mut answered = entry.clone();
        answered.workflow.merge_retry = Some(MergeRetry {
            tries: MERGE_TRIES - 1,
            ..retry.clone()
        });
        self.ctx
            .answer_by_rule(rule, (entry, answered), expected, &evidence, self.actor, report)
    }

    fn ask(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        retry: &MergeRetry,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<()> {
        let question = format!(
            "{}#{} (PR #{}) did not merge after {} tries: {}. How should we proceed?",
            self.ctx.repo_name,
            entry.issue,
            retry.pr,
            retry.tries,
            retry.note()
        );
        let options = [
            RETRY_STUCK_MERGE_OPTION.to_string(),
            PARK_FOR_INSPECTION_OPTION.to_string(),
        ];
        entry.updated_at = Store::now_ts();
        let pending = PendingDriveAsk::Standard {
            kind: MERGE_ASK_KIND,
            question: &question,
            options: &options,
            images: &[],
            waiting: None,
        };
        let opened = self
            .ctx
            .store
            .with(|s| s.queue_save_drive_with_ask_expected(entry, expected, Some(pending), None, &[], self.actor))?;
        if let Some((ask, created)) = opened {
            self.say(entry, report, &format!("did not merge, escalated ask {}", ask.id));
            if created {
                opened_asks.push(ask);
            }
        }
        Ok(())
    }
}
