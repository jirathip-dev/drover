use super::{host_fault, Guards, Verdict};
use crate::drive::checks::repeat::{event, Rounds};
use crate::model::Failed;
use crate::ratchet::check::run_guards;
use crate::worktree::Bounds;
use anyhow::{anyhow, Result};
use std::cell::RefCell;
use std::collections::BTreeMap;

#[cfg(test)]
pub(in crate::drive) mod tests;

impl Guards<'_> {
    pub(super) fn rounds(&mut self, env: &BTreeMap<String, String>) -> Result<Option<Verdict>> {
        let (check, cfg) = (self.check, self.cfg);
        let clock = self.clock.take();
        let fault = RefCell::new(None);
        let run = |command: &str, left| {
            let run = self
                .tree
                .check(&check.cwd, command, env, self.lease, &Bounds::within(left))?;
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
                Ok(true)
            },
        };
        let ended = rounds.go(None, clock, cfg.ci_flaky_retries.max(1));
        if let Some(why) = fault.take() {
            return Ok(Some(Verdict::HostError(why)));
        }
        let ended = ended?;
        if let Some(cut) = ended.cut {
            return Err(cut);
        }
        self.clock = ended.clock;
        Ok((!ended.ok).then(|| Verdict::Red(cfg.scrub(&ended.tail), ended.failed)))
    }

    pub(super) fn combined(&self) -> Result<Verdict> {
        let Some(mut lab) = self.lab()? else {
            return Ok(Verdict::Green(Vec::new()));
        };
        let outcome = run_guards(lab.as_mut(), &self.check.base, &self.check.head)?;
        self.in_time()?;
        outcome.host_worked()?;
        if !outcome.refusals.is_empty() {
            return Ok(Verdict::Red(self.cfg.scrub(&outcome.report()), Failed::default()));
        }
        let Some(why) = outcome.checks_alone() else {
            return Ok(Verdict::Green(outcome.notes().map(|note| lab.mask(&note)).collect()));
        };
        let why = self.scrubbed(&why);
        let members = self.check.members.iter().map(|m| (m.clone(), why.clone()));
        Ok(Verdict::LeftOut(members.collect()))
    }
}
