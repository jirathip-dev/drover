use super::checkout::checked_out_branch;
use super::{broken_checkout, is_dirty, pending_operation, unpublished_branch, unpushed_commits};
use crate::config::RepoConfig;
use crate::git::git_with_auth;
use anyhow::Result;
use std::path::Path;

pub(super) struct Move<'a> {
    pub(super) cfg: &'a RepoConfig,
    pub(super) wt: &'a Path,
    pub(super) bare: &'a Path,
    pub(super) local: &'a str,
    pub(super) remote: &'a str,
    pub(super) base: &'a str,
}

impl Move<'_> {
    fn has(&self, name: &str) -> bool {
        git_with_auth(self.cfg, &["rev-parse", "--verify", name], Some(self.wt)).is_ok()
    }

    fn settled(&self) -> Result<bool> {
        Ok(!broken_checkout(self.wt, self.bare)?
            && !is_dirty(self.cfg, self.wt)?
            && pending_operation(self.cfg, self.wt)?.is_none())
    }

    fn start(&self) -> Result<Option<&str>> {
        let (cfg, wt, local) = (self.cfg, self.wt, self.local);
        if !self.settled()? {
            return Ok(None);
        }
        if self.has(self.remote) {
            return Ok((!unpushed_commits(cfg, wt, local)?).then_some(self.remote));
        }
        let on = checked_out_branch(cfg, wt)?;
        let loses = if on.is_empty() {
            unpushed_commits(cfg, wt, local)?
        } else {
            on == local || unpublished_branch(cfg, wt, local)?
        };
        Ok((!loses && self.has(self.base)).then_some(self.base))
    }

    pub(super) fn run(&self, before: impl Fn() -> Result<()>) -> Result<()> {
        if !matches!(self.start(), Ok(Some(_))) {
            return Ok(());
        }
        before()?;
        if let Ok(Some(start)) = self.start() {
            let args = ["checkout", "--no-track", "-B", self.local, start];
            drop(git_with_auth(self.cfg, &args, Some(self.wt)));
        }
        Ok(())
    }
}
