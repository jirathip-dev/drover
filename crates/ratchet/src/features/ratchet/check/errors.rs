use super::{Outcome, Refusal};
use crate::process::{is_host_fault, HostFault};
use anyhow::{ensure, Error, Result};
use std::collections::BTreeSet;
use std::fmt::Display;

/// What could not be measured. An error of the host says nothing about the PR.
#[derive(Debug, Default)]
pub struct Errors {
    said: Vec<String>,
    host: Vec<String>,
    host_jobs: BTreeSet<String>,
}

impl Errors {
    pub(super) fn add(&mut self, what: impl Display, err: &Error) {
        let line = format!("{what}: {err:#}");
        if is_host_fault(err) {
            self.host.push(line);
        } else {
            self.said.push(line);
        }
    }

    pub(super) fn add_of_job(&mut self, job: &str, what: impl Display, err: &Error) {
        if is_host_fault(err) {
            self.host_jobs.insert(job.into());
        }
        self.add(what, err);
    }

    pub(super) fn add_host_errors(&mut self, other: Self) {
        self.host.extend(other.host);
        self.host_jobs.extend(other.host_jobs);
    }

    pub fn is_empty(&self) -> bool {
        self.said.is_empty() && self.host.is_empty()
    }

    pub(crate) fn only_of_the_host(&self) -> bool {
        self.said.is_empty() && !self.host.is_empty()
    }

    pub(super) fn lines(&self) -> impl Iterator<Item = &str> {
        self.said.iter().chain(&self.host).map(String::as_str)
    }

    pub(super) fn joined(&self) -> String {
        self.lines().collect::<Vec<_>>().join("; ")
    }
}

impl Outcome {
    /// A `HostFault` if errors of the host are all that is wrong, so the PR has no verdict yet.
    pub fn host_worked(&self) -> Result<()> {
        let blamed = !self.refusals.is_empty() || !self.errors.said.is_empty();
        ensure!(
            blamed || self.errors.host.is_empty(),
            HostFault(format!(
                "the ratchet part could not be measured: {}",
                self.errors.joined()
            ))
        );
        Ok(())
    }

    pub(super) fn drop_unmeasured(&mut self, job: Option<&str>) {
        let Some(job) = job.filter(|_| !self.errors.host.is_empty()) else {
            return;
        };
        if self.errors.host_jobs.contains(job) || !self.rows.iter().any(|r| r.row.job == job) {
            let unproven = |r: &Refusal| matches!(r, Refusal::Flat { .. } | Refusal::NoBaseline(_));
            self.refusals.retain(|r| !unproven(r));
        }
    }
}

#[cfg(test)]
mod tests;
