use super::{head_sha, GitLab, ShellRunner};
use crate::process::{go_on, is_timeout};
use crate::ratchet::check::Lab;
use crate::ratchet::measure::{Limits, Side};
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::time::Instant;

impl GitLab {
    pub(super) fn base_checkout(&mut self) -> Result<PathBuf> {
        go_on(self.runner.stop.as_deref())?;
        let sha = self.base_sha()?;
        if let Some(dir) = &self.base_dir {
            return Ok(dir.clone());
        }
        let name = self
            .head
            .file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned());
        let dir = self.head.with_file_name(format!("{name}-ratchet-base"));
        if dir.join(".git").exists() {
            self.git_in_time(&dir, &["checkout", "--quiet", "--force", "--detach", &sha])?;
            self.git_in_time(&dir, &["clean", "-fdq"])?;
        } else {
            let path = dir.display().to_string();
            self.git_in_time(
                &self.head,
                &["worktree", "add", "--quiet", "--force", "--detach", &path, &sha],
            )?;
        }
        self.base_dir = Some(dir.clone());
        Ok(dir)
    }

    pub(super) fn both_sides<T>(
        &mut self,
        measured: impl FnOnce(&ShellRunner, Side<'_>, Side<'_>, Limits<'_>) -> Result<T>,
    ) -> Result<T> {
        let dir = self.base_checkout()?;
        let (base, head) = (self.base_sha()?, head_sha(&self.head));
        let deadline = self.deadline;
        let limits = Limits {
            max_secs: self.max_secs,
            left_secs: &move || deadline.saturating_duration_since(Instant::now()).as_secs(),
        };
        let side = |at, dir, sha| Side { at, dir, sha };
        measured(
            &self.runner,
            side("base", &dir, &base),
            side("head", &self.head, &head),
            limits,
        )
    }

    fn git_in_time(&self, dir: &Path, args: &[&str]) -> Result<()> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        let stop = self.runner.stop.as_deref().unwrap_or(&|| false);
        crate::git::run_until(dir, args, left, stop).map_err(|e| {
            if is_timeout(&e) {
                anyhow!("checking out the PR's base: the ratchet part ran out of time (`ratchet_check_max_minutes`)")
            } else {
                e.context("checking out the PR's base")
            }
        })
    }
}
