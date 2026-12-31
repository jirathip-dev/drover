use super::{local_branch, Check, Watch, RUNNING};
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
const CHECKOUT_CHANGED: &str = "checkout changed";

/// Why the result of a check no longer counts, with the PR as it was at that moment, or `None` when the host was down.
#[derive(Debug, Clone)]
pub struct Outdated {
    pub now: Option<HostPr>,
    pub reason: &'static str,
}

/// Looks at a PR while its check runs, until it is dropped or the PR has another head or text or is no longer open.
pub struct HeadWatch {
    host: Arc<dyn RepoHost>,
    seen: Arc<OnceLock<Outdated>>,
    _running: mpsc::Sender<()>,
}

impl HeadWatch {
    pub fn start(host: Arc<dyn RepoHost>, check: &Check, every: Duration) -> Result<Self> {
        let (running, ended) = mpsc::channel::<()>();
        let seen = Arc::new(OnceLock::new());
        let (found, asked) = (Arc::clone(&seen), Arc::clone(&host));
        let (number, head, body) = (check.pr, check.head.clone(), check.body.clone());
        std::thread::Builder::new()
            .name("drover-pr-head".into())
            .spawn(move || {
                while ended.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                    let Ok(now) = asked.get_pr_fresh(number) else { continue };
                    let reason = (now.number == number).then(|| moved(&now, &head, &body)).flatten();
                    if let Some(reason) = reason {
                        let now = Some(now);
                        drop(found.set(Outdated { now, reason }));
                        break;
                    }
                }
            })?;
        Ok(Self {
            host,
            seen,
            _running: running,
        })
    }

    pub fn changed(&self) -> Option<&Outdated> {
        self.seen.get()
    }

    fn look_now(&self, check: &Check, cfg: &RepoConfig, store: StoreAccess<'_>, worktrees: &dyn WorktreeManager) {
        let now = self.host.get_pr_fresh(check.pr).ok();
        let checkout = || check.checked_out(cfg, worktrees, self, CHECKOUT_LIMIT);
        let reason = now
            .as_ref()
            .and_then(|now| check.pr_differs(cfg, now))
            .or_else(|| check.queue_differs(store).ok().flatten())
            .or_else(|| checkout().is_ok_and(|intact| !intact).then_some(CHECKOUT_CHANGED));
        if let Some(reason) = reason {
            drop(self.seen.set(Outdated { now, reason }));
        }
    }

    pub(super) fn stop(&self) -> Stop {
        let seen = Arc::clone(&self.seen);
        Rc::new(move || seen.get().is_some())
    }
}

/// Whether a finished check still fits its PR. `Fits` holds the drive lock.
pub enum Settled {
    Fits(Arc<dyn RepoHost>, Option<LockGuard>),
    Stale(Box<Outdated>),
}

impl Watch<'_> {
    pub(super) fn changed(&self) -> Option<&Outdated> {
        self.outdated?.changed()
    }
}

fn moved(now: &HostPr, head: &str, body: &str) -> Option<&'static str> {
    if !now.state.eq_ignore_ascii_case("open") {
        Some("PR closed")
    } else if !now.head_sha.is_empty() && now.head_sha != head {
        Some("new head")
    } else {
        (now.body != body).then_some("text changed")
    }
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
    pub fn stale(&self, Outdated { now, reason }: &Outdated) -> Value {
        let (head, state) = now.as_ref().map(|now| (&now.head_sha, &now.state)).unzip();
        json!({"pr": self.pr, "head_sha": self.head, "new_head_sha": head, "pr_state": state, "reason": reason})
    }

    /// The item no longer says that its check runs, unless something else about it changed meanwhile.
    pub fn say_stale(&self, outdated: &Outdated, paused: bool, store: StoreAccess<'_>) -> Result<()> {
        let next = if paused {
            ", waiting for the end of the pause"
        } else {
            ""
        };
        let wait = format!("the check no longer counts: {}{next}", outdated.reason);
        let (entry, expected) = (&self.entry, ExpectedPrState::from_entry(&self.entry));
        store.with(|s| s.queue_replace_check_wait(&entry.repo, entry.issue, &expected, RUNNING, &wait))?;
        Ok(())
    }

    pub(super) fn may_repeat(
        &self,
        watch: &Watch<'_>,
        stop: Option<&dyn Fn() -> bool>,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
    ) -> Result<()> {
        go_on(stop)?;
        if let Some(outdated) = watch.outdated {
            outdated.look_now(self, cfg, store, worktrees);
        }
        go_on(stop)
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
            let differs = match self.pr_differs(cfg, &now) {
                None => self.queue_differs(store)?,
                reason => reason,
            };
            let reason = match differs {
                None if !same => Some("settings changed"),
                None if !intact => Some(CHECKOUT_CHANGED),
                reason => reason,
            };
            Ok(match reason {
                None => Settled::Fits(host, turn),
                Some(reason) => Settled::Stale(Box::new(Outdated { now: Some(now), reason })),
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
            keep: None,
        };
        let seen = worktrees.checkout_within(cfg, &self.cwd, &bounds)?;
        Ok(seen.head.is_none_or(|head| head == self.head)
            && seen.branch.is_none_or(|branch| branch == local_branch(&self.branch))
            && seen.dirty != Some(true))
    }

    fn pr_differs(&self, cfg: &RepoConfig, now: &HostPr) -> Option<&'static str> {
        let other = now.number != self.pr
            || now.draft
            || !now.same_repo
            || now.issue.is_some_and(|n| n != self.entry.issue)
            || now.head_branch != self.branch
            || now.head_sha != self.head
            || now.base_branch != cfg.integration;
        moved(now, &self.head, &self.body).or_else(|| other.then_some("PR changed"))
    }

    fn queue_differs(&self, store: StoreAccess<'_>) -> Result<Option<&'static str>> {
        store.with(|s| {
            let Some((fresh, ask)) = s.queue_get_with_open_ask(&self.entry.repo, self.entry.issue)? else {
                return Ok(Some("queue entry changed"));
            };
            let same = !ask
                && fresh.stage == IssueStage::Checking
                && fresh.lane.is_none()
                && !fresh.pr_draft
                && fresh.round == self.entry.round
                && ExpectedPrState::from_entry(&self.entry).matches(&fresh);
            Ok((!same).then_some("queue entry changed"))
        })
    }
}

#[cfg(test)]
mod tests;
