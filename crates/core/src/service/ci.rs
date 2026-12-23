use super::{acquire_drive_lock, DriveReport, DroverService, RepoConfig};
use crate::db::ExpectedPrState;
use crate::drive::batch::{BatchCheck, Verdict};
use crate::drive::checks::{Check, Reservation, Work};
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

    pub(super) fn retry_cursor(&self, repo: &str) -> Option<u64> {
        self.retried
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repo)
            .copied()
    }
}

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
    pub(super) fn drive_guard(&self, periodic: Option<&super::maintenance::Periodic>) -> Result<Option<LockGuard>> {
        self.drive_lock
            .as_deref()
            .map(|p| {
                let wait = Duration::from_millis(self.read_cfg()?.drive_lock_wait_ms);
                super::acquire_drive_turn(p, wait, periodic)
            })
            .transpose()
    }

    /// Stop taking daemon CI work and drain the local worker before tearing down the runtime.
    pub fn drain_check_worker(&self) {
        let local = self.ci.running.lock().unwrap_or_else(PoisonError::into_inner);
        self.ci.shutting_down.store(true, Ordering::Release);
        self.wait_idle(local);
    }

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
        work: Work,
        cfg: &RepoConfig,
        actor: &str,
        slots: &mut crate::heavy::HeavySlots,
    ) -> Result<Reservation> {
        let claim = work.reservation(cfg);
        let lease = Lease {
            file: self.ci.claim(claim.clone())?,
            svc: Arc::clone(self),
            wake: false,
        };
        let (issue, kind, data) = match &work {
            Work::Pr(check) => {
                if check.retry {
                    self.ci.record_retry(&claim.repo, claim.issue);
                }
                let data = json!({"pr": check.pr, "head_sha": check.head});
                (Some(claim.issue), "checks-started", data)
            }
            Work::Batch(check) => (None, "batch-checks-started", check.event()),
        };
        let actor = actor.to_string();
        let cfg = cfg.clone();
        self.append_event(&claim.repo, issue, kind, &actor, &data)?;
        std::thread::Builder::new().name("drover-ci".into()).spawn(move || {
            let mut lease = lease;
            lease.wake = match work {
                Work::Pr(check) => lease.svc.finish_check(*check, &cfg, &actor),
                Work::Batch(check) => lease.svc.finish_batch_check(&check, &cfg, &actor),
            };
            drop(lease);
        })?;
        claim.account(slots);
        Ok(claim)
    }

    fn finish_check(&self, check: Check, cfg: &RepoConfig, actor: &str) -> bool {
        let marker = check.marker();
        let (repo, issue) = (check.entry.repo.clone(), check.entry.issue);
        match self.complete_check(check, cfg, actor) {
            Ok(wake) => wake,
            Err(err) => {
                let error = cfg.scrub(&format!("{err:#}"));
                drop(marker.record_error(self.store_access(), &error));
                drop(self.append_event(&repo, Some(issue), "checks-error", actor, &json!({"error": error})));
                false
            }
        }
    }

    fn finish_batch_check(&self, check: &BatchCheck, cfg: &RepoConfig, actor: &str) -> bool {
        match self.complete_batch_check(check, cfg, actor) {
            Ok(wake) => wake,
            Err(err) => {
                let error = cfg.scrub(&format!("{err:#}"));
                let counted = check.publish(Verdict::HostError(error.clone()), self.store_access(), actor);
                if !matches!(counted, Ok(true)) {
                    drop(self.append_event(&check.repo, None, "batch-error", actor, &json!({"error": error})));
                }
                false
            }
        }
    }

    fn complete_batch_check(&self, check: &BatchCheck, cfg: &RepoConfig, actor: &str) -> Result<bool> {
        let store = self.store_access();
        let verdict = match check.run(cfg, self.worktrees.as_ref(), Duration::from_secs(15)) {
            Ok(Some(verdict)) => verdict,
            Ok(None) => {
                check.defer_capacity(store)?;
                return Ok(false);
            }
            Err(err) => Verdict::HostError(cfg.scrub(&format!("{err:#}"))),
        };
        let _guard = self
            .drive_lock
            .as_deref()
            .map(|p| lockfile::acquire(p, Mode::Exclusive))
            .transpose()?;
        let live = self.read_cfg()?;
        if serde_json::to_value(live.repo(&check.repo)?)? != serde_json::to_value(cfg)? {
            self.append_event(&check.repo, None, "batch-stale", actor, &check.event())?;
            return Ok(true);
        }
        check.publish(verdict, store, actor)?;
        Ok(true)
    }

    fn complete_check(&self, check: Check, cfg: &RepoConfig, actor: &str) -> Result<bool> {
        let store = self.store_access();
        let Some(result) = check.run(cfg, store, self.worktrees.as_ref(), actor, Duration::from_secs(15))? else {
            check.defer_capacity(store)?;
            return Ok(false);
        };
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
            self.notify_ask(&repo, ask);
        }
        published.map(|()| true)
    }
}
