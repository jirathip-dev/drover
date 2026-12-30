use super::{one_line, save_member, BatchCtx};
use crate::db::Store;
use crate::drive::checks::record_failure;
use crate::drive::premerge::Premerge;
use crate::drive::DriveReport;
use crate::model::{self, BatchMark};
use crate::process::Stopped;
use crate::records::batch::{numbers, Batch, Member};
use anyhow::{Context, Result};
use serde_json::json;

pub(super) struct Failed {
    pub(super) findings: String,
    pub(super) tail: String,
    pub(super) check: model::Failed,
}

fn first_failing(premerge: &Premerge<'_>, batch: &Batch) -> Result<Option<(usize, String)>> {
    let total = batch.members.len();
    let Some(log) = premerge.judge_commit(batch.head(total)?)? else {
        return Ok(None);
    };
    for count in 1..total {
        if let Some(log) = premerge.judge_commit(batch.head(count)?)? {
            return Ok(Some((count, log)));
        }
    }
    Ok(Some((total, log)))
}

impl BatchCtx<'_> {
    pub(super) fn passes_premerge(&self, batch: &Batch, report: &mut DriveReport) -> Result<bool> {
        let stop = || self.lane.stopping();
        let lead = batch.members.first().map(|m| m.issue);
        let Some(premerge) = Premerge::of(self.lane, self.worktrees, lead, &stop)? else {
            return Ok(true);
        };
        let failing = match first_failing(&premerge, batch) {
            Err(err) if err.is::<Stopped>() => return Ok(false),
            failing => failing?,
        };
        let Some((count, tail)) = failing else {
            return Ok(true);
        };
        if let Some(why) = self.stale(batch)? {
            self.dissolve(batch, &why, false, report)?;
            return Ok(false);
        }
        let (upto, _) = batch.members.split_at_checked(count).context("no such member")?;
        let (culprit, before) = upto.split_last().context("an empty batch")?;
        let staging = &self.cfg().integration;
        let on = if before.is_empty() {
            format!("`{staging}` at {}", batch.base)
        } else {
            let with = numbers(before.iter().map(|m| m.issue));
            format!(
                "`{staging}` at {} with {with}, which passed without this PR and may land first",
                batch.base
            )
        };
        let failed = Failed {
            findings: premerge.findings(&on, &tail),
            tail,
            check: model::Failed::default(),
        };
        let why = format!("`premerge_cmd` failed with PR #{}", culprit.pr);
        self.dissolve(batch, &why, false, report)?;
        self.tx(|s| self.send_back(s, &batch.id, culprit, before, &failed))?;
        Ok(false)
    }

    pub(super) fn fails_premerge_again(&self, batch: &Batch) -> Result<Option<String>> {
        let stop = || self.lane.stopping();
        let lead = batch.members.first().map(|m| m.issue);
        let Some(premerge) = Premerge::of(self.lane, self.worktrees, lead, &stop)? else {
            return Ok(None);
        };
        let log = premerge.judge_commit(batch.head(batch.members.len())?)?;
        Ok(log.map(|log| format!("`premerge_cmd` failed: {}", one_line(&log))))
    }

    pub(super) fn send_back(
        &self,
        s: &Store,
        id: &str,
        culprit: &Member,
        after: &[Member],
        failed: &Failed,
    ) -> Result<()> {
        save_member(s, self.repo(), culprit.issue, |e| {
            if e.head_sha.as_deref() != Some(culprit.head.as_str()) {
                return;
            }
            e.workflow.batch_mark = Some(BatchMark::culprit(&culprit.head, id));
            e.waiting = Some(format!("checks failed in batch {id}"));
            record_failure(e, culprit.pr, &culprit.head, &failed.findings, &failed.check);
        })?;
        self.event(
            s,
            Some(culprit.issue),
            "batch-culprit",
            &json!({"batch": id, "pr": culprit.pr, "head_sha": culprit.head,
                "after": after.iter().map(|m| m.issue).collect::<Vec<_>>(), "tail": failed.tail}),
        )
    }
}
