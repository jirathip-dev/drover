use super::Check;
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::process::Stop;
use crate::ratchet::check::Lab;
use crate::worktree::manager::WorktreeManager;
use anyhow::Result;
use std::fs::File;
use std::time::Instant;

impl Check {
    pub(super) fn lab(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        lease: Option<&File>,
        end: Option<Instant>,
        stop: Option<Stop>,
    ) -> Result<Option<Box<dyn Lab>>> {
        let bugs = store.with(|s| crate::ratchet::store::fixed_bug_issues(s, &self.entry.repo))?;
        let Some(mut lab) = worktrees.ratchet_lab(cfg, &self.cwd, bugs) else {
            return Ok(None);
        };
        if let Some(lease) = lease {
            lab.hold_lease(lease.try_clone()?);
        }
        if let Some(end) = end {
            lab.finish_by(end);
        }
        if let Some(stop) = stop {
            lab.stop_when(stop);
        }
        Ok(Some(lab))
    }
}
