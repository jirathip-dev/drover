use super::{acquire_drive_lock, DriveReport, DroverService, RepoConfig};
use crate::config::runners::{RunnerName, MAX_RUNNING};
use crate::db::ExpectedPrState;
use crate::drive::batch::{BatchCheck, Verdict};
use crate::drive::checks::{Check, Held, Ran, Reservation, Watch, Work};
use crate::lockfile::{self, LockGuard, Mode};
use crate::model::RunningCheck;
use anyhow::{anyhow, ensure, Result};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

type Place = (RunnerName, usize);

pub(crate) struct Slot {
    path: Option<PathBuf>,
    running: Mutex<BTreeMap<Place, Reservation>>,
    retried: Mutex<HashMap<String, u64>>,
    shutting_down: AtomicBool,
    idle: Condvar,
}

impl Slot {
    pub(super) fn new(db: Option<&Path>) -> Self {
        Self {
            path: db.map(Path::to_path_buf),
            running: Mutex::default(),
            retried: Mutex::default(),
            shutting_down: AtomicBool::new(false),
            idle: Condvar::new(),
        }
    }

    fn lock_path(&self, (runner, slot): Place) -> Option<PathBuf> {
        let db = self.path.as_ref()?;
        Some(match (runner, slot) {
            (RunnerName::Local, 0) => db.with_extension("ci.lock"),
            _ => db.with_extension(format!("ci-{}-{slot}.lock", runner.as_str())),
        })
    }

    pub(super) fn running_here(&self) -> Vec<RunningCheck> {
        let local = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        local.values().map(Reservation::shown).collect()
    }

    pub(super) fn current(&self) -> Result<Vec<Reservation>> {
        let local = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all: Vec<_> = local.values().cloned().collect();
        for place in RunnerName::RUNNABLE
            .into_iter()
            .flat_map(|r| (0..MAX_RUNNING).map(move |n| (r, n)))
            .filter(|place| !local.contains_key(place))
        {
            let Some(path) = self.lock_path(place) else { break };
            if !path.try_exists()? {
                continue;
            }
            let mut file = lockfile::open(&path)?;
            match file.try_lock() {
                Ok(()) => drop(LockGuard::new(file)),
                Err(TryLockError::WouldBlock) => all.push(serde_json::from_reader(&mut file)?),
                Err(TryLockError::Error(err)) => return Err(err.into()),
            }
        }
        Ok(all)
    }

    pub(super) fn accounted(&self, heavy: &mut crate::heavy::HeavySlots) -> Result<Vec<Reservation>> {
        let active = self.current()?;
        for claim in &active {
            claim.account(heavy);
        }
        Ok(active)
    }

    pub(crate) fn stopping(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub(crate) fn claim(self: &Arc<Self>, claim: Reservation, slots: usize) -> Result<Claimed> {
        let mut local = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        ensure!(!self.stopping(), "check worker shutting down");
        for place in (0..slots).map(|n| (claim.runner, n)) {
            if local.contains_key(&place) {
                continue;
            }
            let file = match self.lock_path(place) {
                Some(path) => {
                    let Some(guard) = lockfile::try_acquire(&path)? else {
                        continue;
                    };
                    guard.file().set_len(0)?;
                    serde_json::to_writer(guard.file(), &claim)?;
                    Some(guard)
                }
                None => None,
            };
            local.insert(place, claim.clone());
            return Ok(Claimed {
                slots: Arc::clone(self),
                place,
                file,
                claim,
            });
        }
        Err(anyhow!("{} check worker busy", claim.runner.as_str()))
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

pub(crate) struct Claimed {
    slots: Arc<Slot>,
    place: Place,
    file: Option<LockGuard>,
    claim: Reservation,
}

impl Claimed {
    pub(crate) fn watch<'a>(&'a self, stop: &'a dyn Fn() -> bool) -> Watch<'a> {
        Watch {
            slot: self.file.as_ref().map(LockGuard::file),
            stop,
        }
    }
}

impl Drop for Claimed {
    fn drop(&mut self) {
        let mut local = self.slots.running.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.file.take());
        local.remove(&self.place);
        drop(local);
        self.slots.idle.notify_all();
    }
}

fn same_check(now: &RepoConfig, then: &RepoConfig) -> Result<bool> {
    let [now, then] = [now, then].map(|cfg| {
        serde_json::to_value(RepoConfig {
            check_runners: Vec::new(),
            ..cfg.clone()
        })
    });
    Ok(now? == then?)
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

    /// Stop taking daemon CI work, end remote checks and drain the local worker before tearing down the runtime.
    pub fn drain_check_worker(&self) {
        let local = self.ci.running.lock().unwrap_or_else(PoisonError::into_inner);
        self.ci.shutting_down.store(true, Ordering::Release);
        self.wait_idle(local);
    }

    #[cfg(test)]
    pub(crate) fn wait_check_worker(&self) {
        self.wait_idle(self.ci.running.lock().unwrap_or_else(PoisonError::into_inner));
    }

    fn wait_idle(&self, local: std::sync::MutexGuard<'_, BTreeMap<Place, Reservation>>) {
        drop(
            self.ci
                .idle
                .wait_while(local, |slots| !slots.is_empty())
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
            self.ci.current()?.is_empty(),
            "a check is running, retry cleanup after it finishes"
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
        let held = self.ci.claim(work.reservation(cfg), work.slots())?;
        let claim = held.claim.clone();
        let svc = Arc::clone(self);
        let (issue, kind, data) = match &work {
            Work::Pr(check) => {
                if check.retry {
                    self.ci.record_retry(&claim.repo, claim.issue);
                }
                let data = json!({"pr": check.pr, "head_sha": check.head, "runner": claim.runner});
                (Some(claim.issue), "checks-started", data)
            }
            Work::Batch(check) => (None, "batch-checks-started", check.event()),
        };
        let actor = actor.to_string();
        let cfg = cfg.clone();
        self.append_event(&claim.repo, issue, kind, &actor, &data)?;
        std::thread::Builder::new().name("drover-ci".into()).spawn(move || {
            let wake = match work {
                Work::Pr(check) => svc.finish_check(*check, &cfg, &actor, &held),
                Work::Batch(check) => svc.finish_batch_check(&check, &cfg, &actor),
            };
            drop(held);
            if wake {
                svc.kick(None, "local check finished");
            }
        })?;
        claim.account(slots);
        Ok(claim)
    }

    fn finish_check(&self, check: Check, cfg: &RepoConfig, actor: &str, held: &Claimed) -> bool {
        let marker = check.marker();
        let (repo, issue) = (check.entry.repo.clone(), check.entry.issue);
        match self.complete_check(check, cfg, actor, held) {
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
        let verdict = match check.run(cfg, store, self.worktrees.as_ref(), actor, Duration::from_secs(15)) {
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
        if !same_check(live.repo(&check.repo)?, cfg)? {
            self.append_event(&check.repo, None, "batch-stale", actor, &check.event())?;
            return Ok(true);
        }
        check.publish(verdict, store, actor)?;
        Ok(true)
    }

    fn complete_check(&self, check: Check, cfg: &RepoConfig, actor: &str, held: &Claimed) -> Result<bool> {
        let store = self.store_access();
        let stop = || self.ci.stopping();
        let watch = held.watch(&stop);
        let wait = Duration::from_secs(15);
        let result = match check.run(cfg, store, self.worktrees.as_ref(), actor, wait, &watch)? {
            Ran::Done(result) => *result,
            Ran::NoCapacity => {
                check.defer_capacity(store)?;
                return Ok(false);
            }
            Ran::Held(held) => {
                let wake = !matches!(held, Held::Stopped);
                check.hold_running(held, store, actor)?;
                return Ok(wake);
            }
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
        if !same_check(current, cfg)? || !check.current(current, store, host.as_ref(), self.worktrees.as_ref())? {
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
            self.announce_ask(ask);
        }
        published.map(|()| true)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl DroverService {
    #[must_use]
    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }
}
