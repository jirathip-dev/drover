use super::{Check, Held, RUNNING};
use crate::check_runner::digest;
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store, StoreAccess};
use crate::drive::DriveReport;
use crate::model::{FailedInput, HostPr, IssueStage, QueueEntry};
use anyhow::{ensure, Result};
use serde_json::{json, Value};

const UNSAVED: &str = "checks-unsaved";

pub(super) fn command_digest(cfg: &RepoConfig) -> String {
    digest(cfg.check_cmd.as_deref().unwrap_or_default())
}

pub(in crate::drive) fn is_for_another_check(entry: &QueueEntry, pr: &HostPr, cfg: &RepoConfig) -> bool {
    let checked = entry.workflow.checked_input.as_ref();
    let command = command_digest(cfg);
    let same = |c: &FailedInput| {
        let same_command = c.command_digest.as_ref().is_none_or(|d| *d == command);
        same_command && c.matches(pr) && c.body_digest == digest(&pr.body)
    };
    checked.is_some_and(|c| c.head == pr.head_sha && !same(c))
}

pub(in crate::drive) fn legacy_recheck(entry: &QueueEntry, pr: &HostPr) -> bool {
    entry.failed_heads.contains(&pr.head_sha) && !entry.workflow.checked_input.as_ref().is_some_and(|c| c.matches(pr))
}

impl Check {
    /// Save why a running check has no result yet, also under a claim made meanwhile. `false` if the entry changed, or if the check was left running for the next Drover.
    pub fn hold_running(&self, held: Held, store: StoreAccess<'_>, actor: &str) -> Result<bool> {
        if matches!(held, Held::Left) {
            return Ok(false);
        }
        let expected = ExpectedPrState::from_entry(&self.entry);
        end(store, &self.entry, &expected, actor, |entry| self.hold(held, entry))
    }

    pub(crate) fn reserve(&mut self, store: StoreAccess<'_>, expected: &ExpectedPrState) -> Result<()> {
        let e = &mut self.entry;
        e.head_sha = Some(self.head.clone());
        e.stage = IssueStage::Checking;
        e.waiting = Some(RUNNING.into());
        e.workflow.slot_wait = None;
        let failed = e.workflow.failed_input.as_mut();
        if let Some(failed) = failed.filter(|f| f.pr == self.pr && f.head == self.head) {
            failed.recheck_due = true;
        }
        e.updated_at = Store::now_ts();
        ensure!(
            store.with(|s| s.queue_save_drive_expected(e, expected))?,
            "PR changed before CI dispatch"
        );
        Ok(())
    }

    pub(super) fn refused(
        &self,
        store: StoreAccess<'_>,
        expected: &ExpectedPrState,
        actor: &str,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let entry = &self.entry;
        let Some(why) = store.with(|s| s.queue_check_refusal(key(entry), expected))? else {
            return Ok(false);
        };
        let (kind, data) = unsaved(Some(self.pr), Some(&self.head), why);
        store.with(|s| s.append_event(&entry.repo, Some(entry.issue), kind, actor, &data))?;
        let (repo, issue, pr) = (&entry.repo, entry.issue, self.pr);
        report.actions.push(format!(
            "{repo}#{issue}: PR #{pr} checks ended, but the result was not saved: {why}"
        ));
        Ok(true)
    }
}

fn key(entry: &QueueEntry) -> (&str, u64, u32) {
    (&entry.repo, entry.issue, entry.round)
}

fn unsaved(pr: Option<u64>, head: Option<&str>, why: &str) -> (&'static str, Value) {
    (UNSAVED, json!({"pr": pr, "head_sha": head, "reason": why}))
}

pub(super) fn end(
    store: StoreAccess<'_>,
    checked: &QueueEntry,
    expected: &ExpectedPrState,
    actor: &str,
    end: impl FnOnce(&mut QueueEntry) -> (&'static str, Value),
) -> Result<bool> {
    store.with(|s| {
        let mut told = None;
        let refused = s.queue_end_check(key(checked), expected, |entry| told = Some(end(entry)))?;
        let (kind, data) = match (refused, told) {
            (None, Some(told)) => told,
            (why, _) => {
                let why = why.unwrap_or("queue entry changed");
                unsaved(checked.pr_number, checked.head_sha.as_deref(), why)
            }
        };
        s.append_event(&checked.repo, Some(checked.issue), kind, actor, &data)?;
        Ok(refused.is_none())
    })
}

pub(super) fn end_posted(
    store: StoreAccess<'_>,
    checked: &QueueEntry,
    expected: &ExpectedPrState,
    actor: &str,
    told: (&'static str, Value),
) -> Result<bool> {
    let saved = end(store, checked, expected, actor, |entry| {
        entry.clone_from(checked);
        told
    })?;
    if !saved {
        let posted_for = &checked.workflow.checked_input;
        store.with(|s| {
            s.queue_update_workflow(&checked.repo, checked.issue, |_, saved| {
                saved.checked_input.clone_from(posted_for);
                Ok(true)
            })
        })?;
    }
    Ok(saved)
}

#[cfg(test)]
mod tests;
