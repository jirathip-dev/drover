use super::{Outcome, Pr, Refusal};
use crate::db::StoreAccess;
use crate::process::unless_stopped;
use crate::ratchet::measure::BaseOnly;
use anyhow::Result;
use serde_json::json;

/// A measurement that works at the PR's head and fails at its base, so there is nothing to compare with.
#[derive(Debug)]
pub struct NotCompared {
    pub job: String,
    pub what: String,
    pub why: String,
}

impl Outcome {
    pub(crate) fn missed(&mut self, job: &str, what: &str, err: anyhow::Error) -> Result<()> {
        let err = unless_stopped(err)?;
        let why = format!("{err:#}");
        if err.is::<BaseOnly>() {
            self.not_compared.push(NotCompared {
                job: job.into(),
                what: what.into(),
                why,
            });
        } else {
            self.errors.push(format!("{job} {what}: {why}"));
        }
        Ok(())
    }

    pub fn has_news(&self) -> bool {
        !self.ok() || !self.not_compared.is_empty()
    }

    pub fn notes(&self) -> impl Iterator<Item = String> + '_ {
        let said = |n: &NotCompared| format!("ratchet note, not a failure: {} {}: {}", n.job, n.what, n.why);
        self.not_compared.iter().map(said)
    }

    pub(super) fn ask_no_proof(&mut self, job: Option<&str>) {
        if self.not_compared.iter().any(|n| Some(n.job.as_str()) == job) {
            let unproven = |r: &Refusal| matches!(r, Refusal::Flat { link: None, .. } | Refusal::NoBaseline(_));
            self.refusals.retain(|r| !unproven(r));
        }
    }

    pub(super) fn record_notes(
        &self,
        store: StoreAccess<'_>,
        pr: &Pr<'_>,
        mask: &dyn Fn(&str) -> String,
        actor: &str,
    ) -> Result<()> {
        for n in &self.not_compared {
            let (job, metric, why) = (mask(&n.job), mask(&n.what), mask(&n.why));
            let data = json!({"job": job, "metric": metric, "head_sha": pr.head_sha, "why": why});
            store.with(|s| s.append_event(pr.repo, Some(pr.issue), "ratchet-not-compared", actor, &data))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
