use super::{IssueStage, QueueEntry};
use anyhow::{anyhow, Result};

impl QueueEntry {
    pub fn check_unclaim(&self, by: Option<&str>, force: bool) -> Result<()> {
        let name = format!("{}#{}", self.repo, self.issue);
        if !self.has_claim() {
            return Err(anyhow!("{name} is not claimed"));
        }
        let holder = self.claimed_by.as_deref();
        match by {
            Some(req) if !force && holder != Some(req) => Err(anyhow!(
                "{name} is claimed by {}, not {req}; pass --force to override",
                holder.unwrap_or("unknown")
            )),
            _ => Ok(()),
        }
    }

    pub fn yield_to_claim(&mut self) -> bool {
        if !self.has_claim()
            || self.pr_number.is_some()
            || self.stage.is_terminal()
            || matches!(self.stage, IssueStage::Parked | IssueStage::WaitingAsk)
        {
            return false;
        }
        self.stage = IssueStage::Queued;
        self.lane = None;
        self.workflow.impl_started_at = None;
        self.workflow.impl_retry_after = None;
        if let Some(spike) = self.workflow.spike.as_mut().filter(|s| s.findings.is_none()) {
            spike.started_at = None;
            spike.wrapup_at = None;
        }
        true
    }
}
