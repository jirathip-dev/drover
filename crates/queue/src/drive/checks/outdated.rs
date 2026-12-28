use super::{local_branch, Check, Watch};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, StoreAccess};
use crate::host::RepoHost;
use crate::lockfile::{self, LockGuard};
use crate::model::{HostPr, IssueStage};
use crate::process::{go_on, Stop};
use crate::worktree::{manager::WorktreeManager, Bounds};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub(crate) const LOOK_EVERY: Duration = Duration::from_mins(1);
const CHECKOUT_LIMIT: Duration = Duration::from_mins(5);
pub const STALE: &str = "checks-stale";

/// Looks at a PR while its check runs, until it is dropped or the PR has another head or is no longer open.
pub struct HeadWatch {
    seen: Arc<OnceLock<HostPr>>,
    _running: mpsc::Sender<()>,
}

impl HeadWatch {
    pub fn start(host: Arc<dyn RepoHost>, check: &Check, every: Duration) -> Result<Self> {
        let (running, ended) = mpsc::channel::<()>();
        let seen = Arc::new(OnceLock::new());
        let (found, number, head) = (Arc::clone(&seen), check.pr, check.head.clone());
        std::thread::Builder::new()
            .name("drover-pr-head".into())
            .spawn(move || {
                while ended.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                    let now = host.get_pr(number).ok();
                    if let Some(now) = now.filter(|now| is_outdated(now, number, &head)) {
                        drop(found.set(now));
                        break;
                    }
                }
            })?;
        Ok(Self {
            seen,
            _running: running,
        })
    }

    pub fn changed(&self) -> Option<&HostPr> {
        self.seen.get()
    }

    pub(super) fn stop(&self) -> Stop {
        let seen = Arc::clone(&self.seen);
        Rc::new(move || seen.get().is_some())
    }
}

/// Whether a finished check still fits its PR. `Fits` holds the drive lock, `Stale` has the PR as it is now.
pub enum Settled {
    Fits(Arc<dyn RepoHost>, Option<LockGuard>),
    Stale(Box<HostPr>),
}

impl Watch<'_> {
    pub(super) fn changed(&self) -> Option<&HostPr> {
        self.outdated?.changed()
    }
}

fn is_outdated(now: &HostPr, number: u64, head: &str) -> bool {
    let moved = !now.head_sha.is_empty() && now.head_sha != head;
    now.number == number && (moved || !now.state.eq_ignore_ascii_case("open"))
}

fn drive_turn(
    lock: Option<&Path>,
    stop: &dyn Fn() -> bool,
    inspect: impl Fn() -> Result<bool>,
) -> Result<(bool, Option<LockGuard>)> {
    loop {
        let intact = inspect()?;
        let Some(path) = lock.filter(|_| intact) else {
            return Ok((intact, None));
        };
        if let Some(turn) = lockfile::try_acquire(path)? {
            return Ok((true, Some(turn)));
        }
        drop(lockfile::acquire_until(path, stop)?);
    }
}

impl Check {
    pub fn stale(&self, now: &HostPr) -> Value {
        json!({"pr": self.pr, "head_sha": self.head, "new_head_sha": now.head_sha, "pr_state": now.state})
    }

    pub fn settle(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        newer: &HeadWatch,
        lock: Option<&Path>,
        live: impl FnOnce() -> Result<(bool, Arc<dyn RepoHost>)>,
    ) -> Result<Settled> {
        let compare = || {
            let stop = || newer.changed().is_some();
            let inspect = || self.checked_out(cfg, worktrees, newer, CHECKOUT_LIMIT);
            let (intact, turn) = drive_turn(lock, &stop, inspect)?;
            go_on(Some(&stop))?;
            let (same, host) = live()?;
            let now = host.get_pr_fresh(self.pr)?;
            Ok(if intact && same && self.current(cfg, store, &now)? {
                Settled::Fits(host, turn)
            } else {
                Settled::Stale(Box::new(now))
            })
        };
        let settled = compare();
        match newer.changed() {
            Some(now) => Ok(Settled::Stale(Box::new(now.clone()))),
            None => settled,
        }
    }

    fn checked_out(
        &self,
        cfg: &RepoConfig,
        worktrees: &dyn WorktreeManager,
        newer: &HeadWatch,
        limit: Duration,
    ) -> Result<bool> {
        let stop = || newer.changed().is_some();
        let bounds = Bounds {
            limit: Some(limit.into()),
            stop: Some(&stop),
            hold: None,
        };
        let seen = worktrees.checkout_within(cfg, &self.cwd, &bounds)?;
        Ok(seen.head.is_none_or(|head| head == self.head)
            && seen.branch.is_none_or(|branch| branch == local_branch(&self.branch))
            && seen.dirty != Some(true))
    }

    fn current(&self, cfg: &RepoConfig, store: StoreAccess<'_>, now: &HostPr) -> Result<bool> {
        if cfg.paused
            || now.number != self.pr
            || !now.state.eq_ignore_ascii_case("open")
            || now.draft
            || !now.same_repo
            || now.issue.is_some_and(|n| n != self.entry.issue)
            || now.head_branch != self.branch
            || now.head_sha != self.head
            || now.base_branch != cfg.integration
            || now.body != self.body
        {
            return Ok(false);
        }
        store.with(|s| {
            let Some((fresh, ask)) = s.queue_get_with_open_ask(&self.entry.repo, self.entry.issue)? else {
                return Ok(false);
            };
            Ok(!ask
                && fresh.stage == IssueStage::Checking
                && fresh.lane.is_none()
                && !fresh.pr_draft
                && fresh.round == self.entry.round
                && ExpectedPrState::from_entry(&self.entry).matches(&fresh))
        })
    }
}

#[cfg(test)]
mod tests;
