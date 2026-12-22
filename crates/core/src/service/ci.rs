//! One local CI worker per state DB. Only admission and result publication take the drive lock.
//! The sidecar lock lives for the work itself. Unlocked metadata never represents a running check.
use super::{acquire_drive_lock, DriveReport, DroverService, PushMessage, RepoConfig};
use crate::db::ExpectedPrState;
use crate::drive::checks::{Check, Reservation};
use crate::lockfile::{self, LockGuard, Mode};
use anyhow::{anyhow, ensure, Result};
use serde_json::json;
use std::collections::HashMap;
use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

pub(super) struct Slot {
    path: Option<PathBuf>,
    running: Mutex<Option<Reservation>>,
    /// Each repository's most recently retried errored check, so its retries rotate fairly across ticks even
    /// when fresh checks or other repositories' checks run in between.
    retried: Mutex<HashMap<String, u64>>,
    shutting_down: AtomicBool,
    idle: Condvar,
}

impl Slot {
    pub(super) fn new(db: Option<&Path>) -> Self {
        Self {
            path: db.map(|p| p.with_extension("ci.lock")),
            running: Mutex::default(),
            retried: Mutex::default(),
            shutting_down: AtomicBool::new(false),
            idle: Condvar::new(),
        }
    }

    /// A different process driving this fleet must keep its hands off the same worktree too.
    pub(super) fn current(&self) -> Result<Option<Reservation>> {
        let local = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if local.is_some() {
            return Ok(local.clone());
        }
        let Some(path) = &self.path else { return Ok(None) };
        if !path.try_exists()? {
            return Ok(None);
        }
        let mut file = lockfile::open(path)?;
        match file.try_lock() {
            Ok(()) => {
                drop(LockGuard::new(file));
                Ok(None)
            }
            Err(TryLockError::WouldBlock) => Ok(Some(serde_json::from_reader(&mut file)?)),
            Err(TryLockError::Error(err)) => Err(err.into()),
        }
    }

    fn claim(&self, claim: Reservation) -> Result<Option<LockGuard>> {
        let mut local = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        ensure!(
            !self.shutting_down.load(Ordering::Acquire),
            "check worker shutting down"
        );
        ensure!(local.is_none(), "local check worker busy");
        let file = if let Some(path) = &self.path {
            let file = lockfile::open(path)?;
            file.try_lock().map_err(|e| anyhow!("claim CI worker: {e}"))?;
            let guard = LockGuard::new(file);
            guard.file().set_len(0)?;
            serde_json::to_writer(guard.file(), &claim)?;
            Some(guard)
        } else {
            None
        };
        *local = Some(claim);
        Ok(file)
    }

    fn record_retry(&self, repo: &str, issue: u64) {
        self.retried
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(repo.to_string(), issue);
    }

    /// The errored check this repository retried last, if any.
    pub(super) fn retry_cursor(&self, repo: &str) -> Option<u64> {
        self.retried
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repo)
            .copied()
    }
}

/// The worker and its checkout stay reserved until publication or any early exit, including unwind.
struct Lease {
    svc: Arc<DroverService>,
    file: Option<LockGuard>,
    wake: bool,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut local = self.svc.ci.running.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.file.take());
        *local = None;
        drop(local);
        self.svc.ci.idle.notify_all();
        if self.wake {
            self.svc.kick(None, "local check finished");
        }
    }
}

impl DroverService {
    pub(super) fn drive_guard(&self) -> Result<Option<LockGuard>> {
        self.drive_lock
            .as_deref()
            .map(|p| {
                let wait = Duration::from_millis(self.read_cfg()?.drive_lock_wait_ms);
                acquire_drive_lock(p, wait)
            })
            .transpose()
    }

    /// Stop taking daemon CI work and drain the local worker before tearing down the runtime.
    pub fn drain_check_worker(&self) {
        let local = self.ci.running.lock().unwrap_or_else(PoisonError::into_inner);
        self.ci.shutting_down.store(true, Ordering::Release);
        self.wait_idle(local);
    }

    /// Wait for the local worker to release its slot without stopping new dispatch.
    #[cfg(test)]
    pub(crate) fn wait_check_worker(&self) {
        self.wait_idle(self.ci.running.lock().unwrap_or_else(PoisonError::into_inner));
    }

    fn wait_idle(&self, local: std::sync::MutexGuard<'_, Option<Reservation>>) {
        drop(
            self.ci
                .idle
                .wait_while(local, |slot| slot.is_some())
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    pub(crate) fn maintenance_guard(&self) -> Result<Option<LockGuard>> {
        self.drive_lock
            .as_deref()
            .map(|p| acquire_drive_lock(p, Duration::ZERO))
            .transpose()
    }

    pub(crate) fn protect_ci_cleanup(&self) -> Result<Option<LockGuard>> {
        let guard = self.maintenance_guard()?;
        ensure!(
            self.ci.current()?.is_none(),
            "local check is running, retry cleanup after it finishes"
        );
        Ok(guard)
    }

    pub(super) fn launch_check(
        self: &Arc<Self>,
        check: Check,
        cfg: &RepoConfig,
        actor: &str,
        slots: &mut crate::heavy::HeavySlots,
    ) -> Result<Reservation> {
        let claim = Reservation::new(&check, cfg);
        let lease = Lease {
            file: self.ci.claim(claim.clone())?,
            svc: Arc::clone(self),
            wake: false,
        };
        if check.retry {
            self.ci.record_retry(&claim.repo, claim.issue);
        }
        let actor = actor.to_string();
        let cfg = cfg.clone();
        let repo = check.entry.repo.clone();
        let issue = check.entry.issue;
        self.append_event(
            &repo,
            Some(issue),
            "checks-started",
            &actor,
            &json!({"pr":check.pr, "head_sha": check.head}),
        )?;
        std::thread::Builder::new().name("drover-ci".into()).spawn(move || {
            let mut lease = lease;
            let svc = &lease.svc;
            let marker = check.marker();
            match svc.complete_check(check, &cfg, &actor) {
                Ok(wake) => lease.wake = wake,
                Err(err) => {
                    // A persistent infrastructure failure must not generate an unbounded self-kick loop. Leave a
                    // retryable state so the next drive tries the repository's other ready checks first.
                    let error = cfg.scrub(&format!("{err:#}"));
                    drop(marker.record_error(svc.store_access(), &error));
                    drop(svc.append_event(&repo, Some(issue), "checks-error", &actor, &json!({"error": error})));
                }
            }
            drop(lease);
        })?;
        claim.account(slots);
        Ok(claim)
    }

    fn complete_check(&self, check: Check, cfg: &RepoConfig, actor: &str) -> Result<bool> {
        let store = self.store_access();
        let Some(result) = check.run(cfg, store, self.worktrees.as_ref(), actor, Duration::from_secs(15))? else {
            check.defer_capacity(store)?;
            return Ok(false);
        };
        // The dispatcher's remaining repositories can outlast a CLI drive timeout. Queue for
        // publication without holding a store lock so a finished build is not run all over again.
        let _guard = self
            .drive_lock
            .as_deref()
            .map(|p| lockfile::acquire(p, Mode::Exclusive))
            .transpose()?;
        let repo = check.entry.repo.clone();
        let live = self.read_cfg()?;
        let current = live.repo(&repo)?;
        let host = self.host(&repo)?;
        if serde_json::to_value(current)? != serde_json::to_value(cfg)?
            || !check.current(current, store, host.as_ref(), self.worktrees.as_ref())?
        {
            self.append_event(
                &repo,
                Some(check.entry.issue),
                "checks-stale",
                actor,
                &json!({"pr": check.pr, "head_sha": check.head}),
            )?;
            return Ok(true);
        }
        let expected = ExpectedPrState::from_entry(&check.entry);
        let mut opened = Vec::new();
        let published = check.publish(
            result,
            cfg,
            store,
            host.as_ref(),
            &expected,
            actor,
            &mut opened,
            &mut DriveReport::default(),
        );
        for ask in &opened {
            self.push_notify(&repo, PushMessage::for_ask(ask));
        }
        published.map(|()| true)
    }
}
