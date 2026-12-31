use super::Check;
use crate::config::runners::RunnerName;
use crate::config::{Config, RepoConfig};
use crate::db::Store;
use crate::disk::Live;
use crate::drive::batch::BatchCheck;
use crate::model::{BatchState, CheckRun, QueueEntry, RunningCheck};
use crate::records::batch::Batch;
use std::path::{Path, PathBuf};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Reservation {
    pub repo: String,
    pub issue: u64,
    pr: u64,
    branch: String,
    head: String,
    heavy: bool,
    overflow: bool,
    #[serde(default)]
    pub runner: RunnerName,
    #[serde(default)]
    batch: bool,
    #[serde(default)]
    batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    members: Vec<u64>,
    #[serde(default)]
    since: Option<i64>,
}

impl Reservation {
    pub(crate) fn new(check: &Check, cfg: &RepoConfig) -> Self {
        Self {
            repo: check.entry.repo.clone(),
            issue: check.entry.issue,
            pr: check.pr,
            branch: check.branch.clone(),
            head: check.head.clone(),
            heavy: cfg.heavy && cfg.command_pool.is_none() && check.runner.is_local(),
            overflow: check.overflow,
            runner: check.runner.name,
            batch: false,
            batch_id: None,
            members: Vec::new(),
            since: check.kept.since.or_else(|| Some(Store::now_ts())),
        }
    }

    pub(crate) fn batch(check: &BatchCheck, cfg: &RepoConfig) -> Self {
        Self {
            repo: check.repo.clone(),
            issue: check.lead,
            pr: 0,
            branch: String::new(),
            head: check.head.clone(),
            heavy: cfg.heavy && cfg.command_pool.is_none(),
            overflow: check.overflow,
            runner: check.runner.name,
            batch: true,
            batch_id: Some(check.id.clone()),
            members: check.members.iter().take(check.count).map(|m| m.issue).collect(),
            since: Some(Store::now_ts()),
        }
    }

    pub(in crate::drive) fn holds(&self, repo: &str, issue: u64) -> bool {
        !self.batch && self.repo == repo && self.issue == issue
    }

    pub(in crate::drive) fn covers(&self, repo: &str, issue: u64, batches: &[Batch]) -> bool {
        let member = |b: &Batch| self.runs_batch(repo, b) && b.members.iter().any(|m| m.issue == issue);
        self.holds(repo, issue)
            || self.batch && self.repo == repo && self.members.contains(&issue)
            || self.members.is_empty() && batches.iter().any(|b| b.repo == repo && member(b))
    }

    pub(in crate::drive) fn runs_batch(&self, repo: &str, batch: &Batch) -> bool {
        self.batch && self.repo == repo && batch.members.iter().any(|m| m.commit == self.head)
    }

    pub(crate) fn shown(&self) -> RunningCheck {
        RunningCheck {
            repo: self.repo.clone(),
            issue: self.issue,
            pr: (!self.batch).then_some(self.pr),
            head_sha: self.head.clone(),
            runner: self.runner,
        }
    }

    pub(in crate::drive) fn run(&self, cfg: &Config) -> CheckRun {
        CheckRun {
            runs_on: cfg.machine(self.runner),
            since: self.since,
        }
    }

    pub(in crate::drive) fn batch_repo(&self) -> Option<&str> {
        self.batch.then_some(self.repo.as_str())
    }

    fn checks_in(&self, batch: &Batch, entry: &QueueEntry) -> bool {
        let place = entry.batch.as_ref().filter(|p| p.state == BatchState::Checking);
        place.is_some_and(|p| p.id == batch.id)
            && self.batch_id.as_ref().is_none_or(|id| *id == batch.id)
            && batch.repo == entry.repo
            && self.runs_batch(&entry.repo, batch)
            && batch.members.iter().any(|m| {
                m.issue == entry.issue && entry.pr_number == Some(m.pr) && entry.head_sha.as_ref() == Some(&m.head)
            })
    }

    pub(in crate::drive) fn checks(&self, entry: &QueueEntry, batches: &[Batch]) -> bool {
        if self.batch {
            batches.iter().any(|b| self.checks_in(b, entry))
        } else {
            self.holds(&entry.repo, entry.issue)
                && entry.pr_number == Some(self.pr)
                && entry.head_sha.as_ref() == Some(&self.head)
        }
    }

    pub fn checkout(&self, work_dir: &Path) -> PathBuf {
        let repo = work_dir.join(&self.repo);
        if self.batch {
            repo.join(crate::drive::batch::DIR)
        } else {
            repo.join(format!("issue-{}", self.issue))
        }
    }

    /// The checkouts of the running checks. Nothing builds in the one of a single pull request that is checked on another machine.
    pub fn live(running: &[Self], work_dir: &Path) -> Live {
        let (elsewhere, here): (Vec<_>, Vec<_>) =
            running.iter().partition(|c| !c.batch && c.runner != RunnerName::Local);
        let [here, elsewhere] = [here, elsewhere].map(|c| c.iter().map(|c| c.checkout(work_dir)).collect());
        Live { here, elsewhere }
    }

    pub(in crate::drive) fn owns(&self, entry: &QueueEntry, pr: Option<&crate::model::HostPr>) -> bool {
        !self.batch
            && self.repo == entry.repo
            && (entry.issue == self.issue
                || entry.pr_number == Some(self.pr)
                || pr.is_some_and(|p| p.head_branch == self.branch || p.head_sha == self.head))
    }

    pub fn account(&self, slots: &mut crate::heavy::HeavySlots) {
        if self.heavy && !self.overflow {
            slots.take(crate::heavy::HeavyHolder {
                repo: self.repo.clone(),
                issue: Some(self.issue),
                lane: format!("check-{}-{}", self.repo, self.issue),
                role: "check".into(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Reservation;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_check_uses_its_checkout_here_unless_it_is_of_one_pull_request_on_another_machine() -> anyhow::Result<()> {
        let mut running = Vec::<Reservation>::new();
        for (issue, runner, batch) in [
            (1, "runners", false),
            (2, "local", false),
            (3, "runners", true),
            (4, "local", true),
        ] {
            running.push(serde_json::from_value(serde_json::json!({
                "repo": format!("r{issue}"), "issue": issue, "pr": issue, "branch": "b", "head": "abc",
                "heavy": false, "overflow": false, "runner": runner, "batch": batch,
            }))?);
        }
        let live = Reservation::live(&running, Path::new("/w"));
        assert_eq!(live.elsewhere, [PathBuf::from("/w/r1/issue-1")]);
        let batch = |repo: &str| Path::new("/w").join(repo).join(crate::drive::batch::DIR);
        assert_eq!(live.here, [PathBuf::from("/w/r2/issue-2"), batch("r3"), batch("r4")]);
        Ok(())
    }
}
