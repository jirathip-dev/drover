use super::checks::{HeadWatch, Reservation, Watch, LOOK_EVERY};
use crate::config::runners::{RunnerName, MAX_RUNNING};
use crate::lockfile::{self, LockGuard};
use crate::model::RunningCheck;
use anyhow::{anyhow, ensure, Result};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

const COMMAND_WAIT: Duration = Duration::from_secs(15);

pub type Place = (RunnerName, usize);

pub struct Slot {
    path: Option<PathBuf>,
    pub running: Mutex<BTreeMap<Place, Reservation>>,
    retried: Mutex<HashMap<String, u64>>,
    pub shutting_down: AtomicBool,
    pub idle: Condvar,
    pub look_every: Duration,
    pub command_wait: Duration,
}

impl Slot {
    pub fn new(db: Option<&Path>) -> Self {
        Self {
            path: db.map(Path::to_path_buf),
            running: Mutex::default(),
            retried: Mutex::default(),
            shutting_down: AtomicBool::new(false),
            idle: Condvar::new(),
            look_every: LOOK_EVERY,
            command_wait: COMMAND_WAIT,
        }
    }

    fn lock_path(&self, (runner, slot): Place) -> Option<PathBuf> {
        let db = self.path.as_ref()?;
        Some(match (runner, slot) {
            (RunnerName::Local, 0) => db.with_extension("ci.lock"),
            _ => db.with_extension(format!("ci-{}-{slot}.lock", runner.as_str())),
        })
    }

    fn places(&self) -> Result<Vec<Place>> {
        let Some(db) = &self.path else { return Ok(Vec::new()) };
        let dir = db.parent().filter(|d| !d.as_os_str().is_empty());
        let dir = dir.unwrap_or_else(|| Path::new("."));
        let stem = db.file_stem().and_then(OsStr::to_str).unwrap_or_default();
        let place = |file: &str| -> Option<Place> {
            let slot = file.strip_prefix(stem)?.strip_prefix(".ci")?.strip_suffix(".lock")?;
            if slot.is_empty() {
                return Some((RunnerName::Local, 0));
            }
            let (runner, n) = slot.strip_prefix('-')?.rsplit_once('-')?;
            let n = n.parse().ok().filter(|n| *n < MAX_RUNNING)?;
            Some((RunnerName::try_from(runner.to_string()).ok()?, n))
        };
        let mut found = Vec::new();
        if dir.try_exists()? {
            for file in std::fs::read_dir(dir)? {
                found.extend(file?.file_name().to_str().and_then(place));
            }
        }
        found.sort_unstable();
        Ok(found)
    }

    pub fn running_here(&self) -> Vec<RunningCheck> {
        let local = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        local.values().map(Reservation::shown).collect()
    }

    fn held_elsewhere(&self, place: Place) -> Result<Option<Reservation>> {
        let Some(path) = self.lock_path(place) else {
            return Ok(None);
        };
        if !path.try_exists()? {
            return Ok(None);
        }
        let mut file = lockfile::open(&path)?;
        match file.try_lock() {
            Ok(()) => {
                drop(LockGuard::new(file));
                Ok(None)
            }
            Err(TryLockError::WouldBlock) => Ok(Some(serde_json::from_reader(&mut file)?)),
            Err(TryLockError::Error(err)) => Err(err.into()),
        }
    }

    fn claims(&self) -> Result<Vec<Result<Reservation>>> {
        let local = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let places = self.places()?.into_iter().filter(|place| !local.contains_key(place));
        let elsewhere = places.filter_map(|place| self.held_elsewhere(place).transpose());
        Ok(local.values().cloned().map(Ok).chain(elsewhere).collect())
    }

    pub fn current(&self) -> Result<Vec<Reservation>> {
        self.claims()?.into_iter().collect()
    }

    /// The running checks to show. It leaves out a slot that another process has locked but not described yet; use `current` to decide what may start or be removed.
    pub fn readable(&self) -> Vec<Reservation> {
        self.claims().into_iter().flatten().flatten().collect()
    }

    pub fn accounted(&self, heavy: &mut crate::heavy::HeavySlots) -> Result<Vec<Reservation>> {
        let active = self.current()?;
        for claim in &active {
            claim.account(heavy);
        }
        Ok(active)
    }

    pub fn stopping(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub fn claim(self: &Arc<Self>, claim: Reservation, slots: usize) -> Result<Claimed> {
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

    pub fn record_retry(&self, repo: &str, issue: u64) {
        self.retried
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(repo.to_string(), issue);
    }

    pub fn retry_cursor(&self, repo: &str) -> Option<u64> {
        self.retried
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repo)
            .copied()
    }
}

pub struct Claimed {
    slots: Arc<Slot>,
    place: Place,
    file: Option<LockGuard>,
    pub claim: Reservation,
}

impl Claimed {
    pub fn watch<'a>(&'a self, stop: &'a dyn Fn() -> bool, outdated: Option<&'a HeadWatch>) -> Watch<'a> {
        Watch {
            slot: self.file.as_ref().map(LockGuard::file),
            stop,
            outdated,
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

#[cfg(test)]
mod tests;
