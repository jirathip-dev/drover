use super::{record_refusal, DriveReport, LaneCtx, WorktreeManager};
use crate::db::ExpectedPrState;
use crate::git::git_with_auth;
use crate::model::QueueEntry;
use anyhow::Result;
use std::path::{Path, PathBuf};

impl LaneCtx<'_> {
    fn starts_with_old_work(&self, entry: &QueueEntry, cwd: &Path) -> Result<bool> {
        if entry.workflow.left_branch.as_ref().is_none_or(|left| left.started) {
            return Ok(false);
        }
        let own = format!("origin/{}..HEAD", self.cfg.integration);
        let own = git_with_auth(self.cfg, &["rev-list", "--max-count=1", &own], Some(cwd))?;
        Ok(!own.trim().is_empty())
    }

    fn wrong_branch(
        &self,
        worktrees: &dyn WorktreeManager,
        entry: &QueueEntry,
        branch: &str,
        cwd: &Path,
    ) -> Result<Option<String>> {
        let on = worktrees.checked_out_branch(self.cfg, cwd)?;
        let on = on.filter(|on| on != branch.strip_prefix("origin/").unwrap_or(branch));
        let base = &self.cfg.integration;
        Ok(match on.as_deref() {
            Some("") => Some(format!("on no branch and could not move to {branch}")),
            Some(on) => Some(format!("on {on} and could not move to {branch}")),
            None => self
                .starts_with_old_work(entry, cwd)?
                .then(|| format!("on {branch}, which has commits that are not on {base}")),
        })
    }

    pub(super) fn impl_checkout(
        &self,
        worktrees: &dyn WorktreeManager,
        entry: &mut QueueEntry,
        branch: &str,
        expected: &ExpectedPrState,
        actor: &str,
        report: &mut DriveReport,
    ) -> Result<Option<PathBuf>> {
        let tried = self
            .prepare(worktrees, entry.issue, branch, actor)
            .and_then(|cwd| Ok((self.wrong_branch(worktrees, entry, branch, &cwd)?, cwd)));
        let Some((fault, cwd)) = self.ready_or_hold(entry, expected, actor, tried)? else {
            return Ok(None);
        };
        let Some(fault) = fault else {
            return Ok(Some(cwd));
        };
        let reason = format!(
            "no impl lane started: {} is {fault}. Publish or move its local work",
            cwd.display()
        );
        record_refusal(self.repo_name, self.store, entry, expected, &reason, report)?;
        Ok(None)
    }
}
