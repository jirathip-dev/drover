use super::{acquire_drive_lock, DriveReport, DroverService, RepoConfig};
use crate::db::ExpectedPrState;
use crate::drive::batch::{BatchCheck, Verdict};
use crate::drive::checks::{Check, HeadWatch, Held, Ran, Reservation, Settled, Work, STALE, STARTED};
use crate::drive::slot::{Claimed, Place};
use crate::lockfile::{self, LockGuard, Mode};
use crate::model::HostPr;
use anyhow::{ensure, Result};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

fn same_but_paused(now: &RepoConfig, then: &RepoConfig) -> Result<bool> {
    let paused = then.paused;
    same_check(&RepoConfig { paused, ..now.clone() }, then)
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
                (Some(claim.issue), STARTED, check.started())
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
        let verdict = match check.run(cfg, store, self.worktrees.as_ref(), actor, self.ci.command_wait) {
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
        let host = self.host(&check.entry.repo)?;
        let newer = HeadWatch::start(host, &check, self.ci.look_every)?;
        let watch = held.watch(&stop, Some(&newer));
        let wait = self.ci.command_wait;
        let result = match check.run(cfg, store, self.worktrees.as_ref(), actor, wait, &watch)? {
            Ran::Done(result) => *result,
            Ran::NoCapacity => {
                check.defer_capacity(store)?;
                return Ok(false);
            }
            Ran::Held(Held::Outdated(now)) => return self.record_stale(&check, &now, actor),
            Ran::Held(held) => {
                let wake = !matches!(held, Held::Stopped);
                check.hold_running(held, store, actor)?;
                return Ok(wake);
            }
        };
        let repo = check.entry.repo.clone();
        let live = || {
            let same = same_but_paused(self.read_cfg()?.repo(&repo)?, cfg)?;
            Ok((same, self.host(&repo)?))
        };
        let lock = self.drive_lock.as_deref();
        let (host, _guard) = match check.settle(cfg, store, self.worktrees.as_ref(), &newer, lock, live)? {
            Settled::Fits(host, guard) => (host, guard),
            Settled::Stale(now) => return self.record_stale(&check, &now, actor),
        };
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

    fn record_stale(&self, check: &Check, now: &HostPr, actor: &str) -> Result<bool> {
        let entry = &check.entry;
        if let Ok(host) = self.host(&entry.repo) {
            host.invalidate_cache();
        }
        self.append_event(&entry.repo, Some(entry.issue), STALE, actor, &check.stale(now))?;
        Ok(true)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl DroverService {
    #[must_use]
    pub fn with_config_path(mut self, path: std::path::PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }
}

#[cfg(test)]
impl DroverService {
    pub(crate) fn with_slot(mut self, set: impl FnOnce(&mut crate::drive::slot::Slot)) -> Self {
        if let Some(slot) = Arc::get_mut(&mut self.ci) {
            set(slot);
        }
        self
    }

    pub(crate) fn wait_check_worker(&self) {
        self.wait_idle(self.ci.running.lock().unwrap_or_else(PoisonError::into_inner));
    }
}
