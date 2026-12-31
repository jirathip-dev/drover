use super::{local_branch, Check, ResultAtHead, Watch, RUNNING};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, StoreAccess};
use crate::drive::remote::Repeat;
use crate::host::RepoHost;
use crate::lockfile::{self, LockGuard};
use crate::model::{name_files, HostPr, IssueStage};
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
pub(super) const CHECKOUT_LIMIT: Duration = Duration::from_mins(5);
pub const STALE: &str = "checks-stale";
pub(super) const CHECKOUT_CHANGED: &str = "checkout changed";

/// Why the result of a check no longer counts, with the PR as it was at that moment, or `None` when the host was down.
#[derive(Debug, Clone)]
pub struct Outdated {
    pub now: Option<HostPr>,
    pub reason: &'static str,
    /// The uncommitted files that are the reason, as far as they are known.
    pub files: Vec<String>,
}

impl Outdated {
    pub(super) fn said(&self) -> String {
        match self.files.as_slice() {
            [] => self.reason.into(),
            files => format!("{} ({})", self.reason, name_files(files)),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Seen {
    Intact,
    Edited(Vec<String>),
    Moved,
}

impl Seen {
    pub(super) fn blocks(self, failed: bool) -> Option<Vec<String>> {
        match self {
            Self::Edited(files) if !failed => Some(files),
            Self::Moved => Some(Vec::new()),
            Self::Intact | Self::Edited(_) => None,
        }
    }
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
                        let files = Vec::new();
                        drop(found.set(Outdated { now, reason, files }));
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

    fn is_edited(
        &self,
        check: &Check,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
    ) -> bool {
        let now = self.host.get_pr_fresh(check.pr).ok();
        let differs = now
            .as_ref()
            .and_then(|now| check.pr_differs(cfg, now))
            .or_else(|| check.queue_differs(store).ok().flatten());
        let stop = || self.changed().is_some();
        let checkout = || check.checked_out(cfg, worktrees, &stop, CHECKOUT_LIMIT).ok();
        let checkout = differs.is_none().then(checkout).flatten();
        if let Some(reason) = differs.or_else(|| (checkout == Some(Seen::Moved)).then_some(CHECKOUT_CHANGED)) {
            let files = Vec::new();
            drop(self.seen.set(Outdated { now, reason, files }));
        }
        matches!(checkout, Some(Seen::Edited(_)))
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
    inspect: impl Fn() -> Result<Option<Vec<String>>>,
) -> Result<(Option<Vec<String>>, Option<LockGuard>)> {
    loop {
        let blocked = inspect()?;
        let Some(path) = lock.filter(|_| blocked.is_none()) else {
            return Ok((blocked, None));
        };
        if let Some(turn) = lockfile::try_acquire(path)? {
            return Ok((None, Some(turn)));
        }
        drop(lockfile::acquire_until(path, stop)?);
    }
}

impl Check {
    pub fn stale(&self, Outdated { now, reason, .. }: &Outdated) -> Value {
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
        let wait = format!("the check no longer counts: {}{next}", outdated.said());
        let (entry, expected) = (&self.entry, ExpectedPrState::from_entry(&self.entry));
        store.with(|s| s.queue_replace_check_wait(&entry.repo, entry.issue, &expected, RUNNING, &wait))?;
        Ok(())
    }

    pub(super) fn repeats(
        &self,
        again: &Repeat<'_>,
        watch: &Watch<'_>,
        stop: Option<&dyn Fn() -> bool>,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
    ) -> Result<bool> {
        go_on(stop)?;
        let edited = match watch.outdated {
            Some(newer) => newer.is_edited(self, cfg, store, worktrees),
            None => self
                .checked_out(cfg, worktrees, watch.stop, CHECKOUT_LIMIT)
                .is_ok_and(|seen| seen != Seen::Intact),
        };
        go_on(stop)?;
        if !edited {
            self.kept.forget();
            self.note_repeat(again, cfg, store, actor)?;
        }
        Ok(!edited)
    }

    pub fn settle(
        &self,
        result: &ResultAtHead,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        newer: &HeadWatch,
        lock: Option<&Path>,
        live: impl FnOnce() -> Result<(bool, Arc<dyn RepoHost>)>,
    ) -> Result<Settled> {
        let compare = || {
            let stop = || newer.changed().is_some();
            let inspect = || {
                let seen = self.checked_out(cfg, worktrees, &stop, CHECKOUT_LIMIT)?;
                Ok(seen.blocks(!result.ok))
            };
            let (blocked, turn) = drive_turn(lock, &stop, inspect)?;
            go_on(Some(&stop))?;
            let (same, host) = live()?;
            let now = host.get_pr_fresh(self.pr)?;
            let differs = match self.pr_differs(cfg, &now) {
                None => self.queue_differs(store)?,
                reason => reason,
            };
            let reason = match differs {
                None if !same => Some("settings changed"),
                None if blocked.is_some() => Some(CHECKOUT_CHANGED),
                reason => reason,
            };
            Ok(match reason {
                None => Settled::Fits(host, turn),
                Some(reason) => {
                    let files = blocked.filter(|_| reason == CHECKOUT_CHANGED).unwrap_or_default();
                    let now = Some(now);
                    Settled::Stale(Box::new(Outdated { now, reason, files }))
                }
            })
        };
        let settled = compare();
        match newer.changed() {
            Some(now) => Ok(Settled::Stale(Box::new(now.clone()))),
            None => settled,
        }
    }

    pub(super) fn checked_out(
        &self,
        cfg: &RepoConfig,
        worktrees: &dyn WorktreeManager,
        stop: &dyn Fn() -> bool,
        limit: Duration,
    ) -> Result<Seen> {
        let bounds = Bounds {
            limit: Some(limit.into()),
            stop: Some(stop),
            hold: None,
            keep: None,
        };
        let seen = worktrees.checkout_within(cfg, &self.cwd, &bounds)?;
        let same = seen.head.is_none_or(|head| head == self.head)
            && seen.branch.is_none_or(|branch| branch == local_branch(&self.branch));
        Ok(match seen.dirty {
            _ if !same => Seen::Moved,
            Some(true) => Seen::Edited(seen.edited),
            _ => Seen::Intact,
        })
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
