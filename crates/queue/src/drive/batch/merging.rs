use super::land::ensure_checked;
#[cfg(test)]
pub(super) use super::tests::clock;
use super::{host_error, one_line, show, BatchCtx, RETRY_SECS};
use crate::config::RepoConfig;
use crate::db::Store;
use crate::drive::stuck_merge::UNCONFIRMED_SECS;
use crate::drive::DriveReport;
use crate::host::MergeDeferred;
use crate::model::HostPr;
use crate::records::batch::Batch;
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::json;

pub(crate) const MERGING: &str = "waiting for the merge of batch PR #";

pub(super) const MERGE_LIMIT_SECS: i64 = 1800;

pub(super) fn waits_for(pr: u64) -> String {
    format!("{MERGING}{pr}")
}

#[cfg(not(test))]
pub(super) fn clock() -> i64 {
    Store::now_ts()
}

pub(super) fn overdue(sent: i64) -> bool {
    clock() >= sent.saturating_add(MERGE_LIMIT_SECS)
}

pub(super) enum Seen {
    Landed,
    Gone(String),
    Open(Box<HostPr>),
}

fn pause(batch: &mut Batch, why: &str, deferred: bool, store: &Store) -> Result<()> {
    let secs = if deferred { UNCONFIRMED_SECS } else { RETRY_SECS };
    batch.retry_at = Store::now_ts().saturating_add(secs);
    let waits = waits_for(batch.pr.unwrap_or_default());
    let note = match batch.merge_refused.as_ref().or(batch.merge_stale.as_ref()) {
        Some(settled) => format!(
            "{waits}, looking again in {secs}s: {}; {}",
            one_line(settled),
            one_line(why)
        ),
        None => format!("{waits}, asking again in {secs}s: {}", one_line(why)),
    };
    show(store, batch, &note)
}

impl BatchCtx<'_> {
    pub(super) fn with_integration(&self) -> Result<Vec<Batch>> {
        let found = self.lane.store.with(|s| s.batches(self.repo()))?;
        if found.iter().all(|b| !b.integration.is_empty()) {
            return Ok(found);
        }
        self.tx(|s| {
            let mut batches = s.batches(self.repo())?;
            for batch in batches.iter_mut().filter(|b| b.integration.is_empty()) {
                batch.integration.clone_from(&self.cfg().integration);
                s.batch_put(batch)?;
            }
            Ok(batches)
        })
    }

    pub(super) fn cfg_of(&self, batch: &Batch) -> RepoConfig {
        RepoConfig {
            integration: batch.integration.clone(),
            ..self.cfg().clone()
        }
    }

    pub(super) fn host_trouble(&self, batch: &Batch, error: &anyhow::Error) -> Result<()> {
        let why = self.cfg().scrub(&format!("{error:#}"));
        let deferred = error.is::<MergeDeferred>();
        self.tx(|s| {
            let Some(mut fresh) = s.batch_get(self.repo(), &batch.id)?.filter(Batch::active) else {
                return Ok(());
            };
            if fresh.merge_sent.is_some() {
                pause(&mut fresh, &why, deferred, s)?;
            } else {
                host_error(&mut fresh, &why, s)?;
            }
            s.batch_put(&fresh)?;
            self.event(s, None, "batch-error", &json!({"batch": batch.id, "error": why}))
        })
    }

    pub(super) fn batch_pr_now(&self, batch: &Batch, number: u64) -> Result<Seen> {
        self.host.invalidate_cache();
        let pr = self.host.get_pr(number)?;
        ensure!(
            pr.number == number,
            "the host answered with PR #{} for batch PR #{number}",
            pr.number
        );
        if pr.state.eq_ignore_ascii_case("open") {
            return Ok(Seen::Open(Box::new(pr)));
        }
        if !pr.state.eq_ignore_ascii_case("merged") {
            return Ok(Seen::Gone(format!("batch PR #{number} was closed")));
        }
        let target = batch.target(number)?;
        if target.matches(&pr, &target.base) {
            return Ok(Seen::Landed);
        }
        let (head, branch, base) = (&pr.head_sha, &pr.head_branch, &pr.base_branch);
        Ok(Seen::Gone(format!(
            "batch PR #{number} merged `{head}` from `{branch}` into `{base}`, not the checked `{}` from `{}` into `{}`",
            target.head, target.branch, target.base
        )))
    }

    pub(super) fn confirm_merge(&self, batch: &mut Batch, number: u64, report: &mut DriveReport) -> Result<()> {
        let unconfirmed = || {
            MergeDeferred(format!(
                "the host accepted the merge of PR #{number}, but does not show it as merged"
            ))
        };
        match self.batch_pr_now(batch, number) {
            Ok(Seen::Landed) => self.landed(batch, number, report),
            Ok(Seen::Gone(why)) => self.dissolve(batch, &why, true, report),
            Ok(Seen::Open(pr)) => {
                self.keep_change(batch, number, Some(&pr))?;
                Err(unconfirmed().into())
            }
            Err(err) => {
                self.keep_change(batch, number, None)?;
                Err(err).with_context(unconfirmed)
            }
        }
    }

    fn keep_change(&self, batch: &mut Batch, number: u64, open: Option<&HostPr>) -> Result<()> {
        if batch.merge_refused.is_some() || batch.merge_stale.is_some() {
            return Ok(());
        }
        let retargeted = open.and_then(|pr| ensure_checked(batch, pr, number).err());
        let changed = match retargeted {
            Some(changed) => Some(changed.to_string()),
            None => self.stale(batch).unwrap_or_default(),
        };
        changed.map_or(Ok(()), |why| self.only_look(batch, number, &why))
    }

    pub(super) fn await_merge(&self, batch: &mut Batch, sent: i64, due: bool, report: &mut DriveReport) -> Result<()> {
        let number = batch.pr.ok_or_else(|| anyhow!("batch {} has no PR", batch.id))?;
        let seen = self.batch_pr_now(batch, number);
        let late = overdue(sent);
        let open = match seen {
            Ok(Seen::Landed) => return self.landed(batch, number, report),
            Ok(Seen::Gone(why)) => return self.dissolve(batch, &why, true, report),
            Err(err) if !late => {
                self.keep_change(batch, number, None)?;
                return Err(err);
            }
            Ok(Seen::Open(pr)) => Some(pr),
            Err(_) => None,
        };
        if let Some(why) = batch.merge_refused.clone() {
            return self.dissolve(batch, &why, true, report);
        }
        let Some(pr) = open.filter(|_| !late) else {
            let minutes = MERGE_LIMIT_SECS.div_euclid(60);
            let why = format!("batch PR #{number} was not confirmed as merged within {minutes} minutes");
            return self.dissolve(batch, &why, true, report);
        };
        let changed = match (&batch.merge_stale, ensure_checked(batch, &pr, number)) {
            (Some(why), _) => Some(why.clone()),
            (None, Err(changed)) => Some(changed.to_string()),
            (None, Ok(())) if due => return self.merge_again(batch, number, report),
            (None, Ok(())) => self.stale(batch)?,
        };
        changed.map_or(Ok(()), |why| self.only_look(batch, number, &why))
    }

    pub(super) fn only_look(&self, batch: &mut Batch, number: u64, why: &str) -> Result<()> {
        let note = format!("{}, not asked again: {why}", waits_for(number));
        batch.merge_stale = Some(why.to_string());
        self.tx(|s| {
            s.batch_put(batch)?;
            show(s, batch, &note)
        })
    }
}
