use super::{with_ratchet, Check, Held, Ran};
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::drive::remote::ReadingLab;
use crate::model::{Failed, RemotePass};
use crate::process::{Clock, Stop};
use crate::ratchet::check::Lab;
use crate::worktree::{manager::WorktreeManager, Bounds};
use anyhow::Result;
use std::fs::File;

impl Check {
    pub(super) fn confirm_base(
        &self,
        cfg: &RepoConfig,
        worktrees: &dyn WorktreeManager,
        clock: Option<&Clock>,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Result<()> {
        let bounds = Bounds {
            limit: clock.map(Clock::left).transpose()?,
            stop,
            hold: None,
            keep: None,
        };
        worktrees.confirm_base(cfg, &self.cwd, &bounds)
    }

    pub(super) fn after_remote(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
        pass: RemotePass,
        tail: &str,
        confirm: &dyn Fn() -> Result<()>,
    ) -> Result<Ran> {
        if !pass.left.is_empty() {
            return Ok(Ran::Held(Held::Here(pass)));
        }
        let bugs = store.with(|s| crate::ratchet::store::fixed_bug_issues(s, &self.entry.repo))?;
        let mut lab = worktrees.ratchet_lab(cfg, &self.cwd, bugs).map(|lab| ReadingLab {
            lab,
            must_measure: false,
        });
        if lab.is_some() {
            confirm()?;
        }
        let reading = lab.as_mut().map(ReadingLab::as_lab);
        let outcome = crate::ratchet::check::run_with_access(store, &self.part(), reading, actor)?;
        if lab.is_some_and(|l| l.must_measure) {
            return Ok(Ran::Held(Held::Here(pass)));
        }
        outcome.host_worked()?;
        let (ok, tail) = with_ratchet(&outcome, tail.into());
        Ok(Self::done(cfg, ok, &tail, Failed::default(), Some(outcome), Some(pass)))
    }

    pub(super) fn lab(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        lease: Option<&File>,
        clock: Option<&Clock>,
        stop: Option<Stop>,
    ) -> Result<Option<Box<dyn Lab>>> {
        let bugs = store.with(|s| crate::ratchet::store::fixed_bug_issues(s, &self.entry.repo))?;
        let Some(mut lab) = worktrees.ratchet_lab(cfg, &self.cwd, bugs) else {
            return Ok(None);
        };
        self.confirm_base(cfg, worktrees, clock, stop.as_deref())?;
        if let Some(lease) = lease {
            lab.hold_lease(lease.try_clone()?);
        }
        if let Some(end) = clock.and_then(Clock::end) {
            lab.finish_by(end);
        }
        if let Some(stop) = stop {
            lab.stop_when(stop);
        }
        Ok(Some(lab))
    }
}

#[cfg(test)]
mod tests;
