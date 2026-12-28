use super::{host_fault, Guards, Verdict};
use crate::drive::checks::repeat::{event, Rounds};
use crate::worktree::Bounds;
use anyhow::{anyhow, Result};
use std::cell::RefCell;
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;

impl Guards<'_> {
    pub(super) fn rounds(&mut self, env: &BTreeMap<String, String>) -> Result<Option<Verdict>> {
        let (check, cfg) = (self.check, self.cfg);
        let clock = self.clock.take();
        let fault = RefCell::new(None);
        let run = |command: &str, left| {
            let run = self.tree.check(&check.cwd, command, env, self.lease, left)?;
            let ok = run.code == Some(0);
            if let Some(why) = host_fault(&run, &check.cwd).filter(|_| !ok) {
                fault.replace(Some(cfg.scrub(&why)));
                return Err(anyhow!(why));
            }
            Ok((ok, run.tail))
        };
        let rounds = Rounds {
            cfg,
            cwd: &check.cwd,
            command: &check.command,
            limit: check.runner.limit(),
            ready: &|left| self.worktrees.confirm_base(cfg, &check.cwd, &Bounds::within(left)),
            run: &run,
            note: &|again| {
                let data = event(check.event(), again, cfg);
                self.store
                    .with(|s| s.append_event(&check.repo, None, "batch-checks-repeat", self.actor, &data))?;
                Ok(())
            },
        };
        let ended = rounds.go(None, clock, cfg.ci_flaky_retries.max(1));
        if let Some(why) = fault.take() {
            return Ok(Some(Verdict::HostError(why)));
        }
        let ended = ended?;
        self.clock = ended.clock;
        Ok((!ended.ok).then(|| Verdict::Red(cfg.scrub(&ended.tail), ended.failed)))
    }
}
