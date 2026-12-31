use super::{acquire_drive_lock, DriveReport, DroverService, RepoConfig};
use crate::config::Config;
use crate::db::ExpectedPrState;
use crate::drive::batch::{BatchCheck, Verdict};
use crate::drive::checks::{
    Check, HeadWatch, Held, Outdated, Ran, Reservation, Settled, Work, STALE, STARTED, TAKEN_BACK,
};
use crate::drive::slot::{Claimed, Place};
use crate::lockfile::{self, LockGuard, Mode};
use crate::model::LaneInfo;
use crate::process::Stopped;
use crate::records::apns::Warning;
use anyhow::{ensure, Result};
use serde_json::json;
use std::cell::RefCell;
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

    /// Start no more drives, scheduled jobs, checks or lanes. A drive that is running stops before its next repo, issue or lane, without a `drive-error`.
    pub fn begin_shutdown(&self) {
        self.ci.shutting_down.store(true, Ordering::Release);
    }

    pub(crate) fn stopping(&self) -> bool {
        self.ci.stopping()
    }

    /// Stop taking daemon CI work, end remote checks, leave a kept local check running for the next Drover, and drain the local worker before tearing down the runtime.
    pub fn drain_check_worker(&self) {
        self.begin_shutdown();
        self.wait_idle(self.ci.running.lock().unwrap_or_else(PoisonError::into_inner));
    }

    pub(super) fn record_drive_error(&self, name: &str, cfg: &RepoConfig, actor: &str, error: &anyhow::Error) {
        if error.is::<Stopped>() {
            return;
        }
        let detail = json!({ "error": cfg.scrub(&format!("{error:#}")) });
        drop(self.append_event(name, None, "drive-error", actor, &detail));
        self.apns_warn(Warning::DriveError, name, true);
    }

    pub(super) fn finish_drive_selected(
        &self,
        cfg: &Config,
        lanes: Option<&[LaneInfo]>,
        actor: &str,
        locked: bool,
        disk_wait: &mut dyn FnMut() -> Option<String>,
    ) {
        if self.stopping() {
            return;
        }
        let low_disk = disk_wait();
        if locked {
            self.apns_warn_reserve(low_disk.as_deref());
        }
        self.apns_refresh();
        if let Err(err) = self.note_progress(cfg, lanes) {
            let detail = json!({ "error": format!("{err:#}") });
            drop(self.append_event("drover", None, "lane-progress-failed", actor, &detail));
        }
        self.announce_needs_you();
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
        let claim = self.launch(work, cfg, actor)?;
        claim.account(slots);
        Ok(claim)
    }

    pub(super) fn running_checks(
        &self,
        cfg: &Config,
        heavy: &mut crate::heavy::HeavySlots,
        actor: &str,
        daemon: Option<&Arc<Self>>,
    ) -> Result<Vec<Reservation>> {
        if let Some(svc) = daemon {
            let found = RefCell::new(BTreeMap::new());
            let wanted = |note: &str| {
                let check = Check::from_note(note, cfg, self.store_access(), |repo| self.host(repo));
                let fits = check.is_some();
                found.borrow_mut().extend(check.map(|check| (note.to_string(), check)));
                fits
            };
            let taken = self.ci.look_back(&cfg.work_dir, &wanted);
            let (mut found, mut refused) = (found.into_inner(), false);
            for run in taken {
                let Some(check) = found.remove(&run.note) else { continue };
                let repo = check.entry.repo.clone();
                let work = Work::Pr(Box::new(check.goes_on(run.running)));
                refused |= svc.launch(work, cfg.repo(&repo)?, actor).is_err();
            }
            if refused {
                drop(self.ci.look_back(&cfg.work_dir, &|_| false));
            }
        }
        self.ci.accounted(heavy)
    }

    fn launch(self: &Arc<Self>, work: Work, cfg: &RepoConfig, actor: &str) -> Result<Reservation> {
        let held = self.ci.claim(work.reservation(cfg), work.slots())?;
        let claim = held.claim.clone();
        let svc = Arc::clone(self);
        let (issue, kind, data) = match &work {
            Work::Pr(check) => {
                if check.retry {
                    self.ci.record_retry(&claim.repo, claim.issue);
                }
                let kind = if check.is_taken_back() { TAKEN_BACK } else { STARTED };
                (Some(claim.issue), kind, check.started())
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
        Ok(claim)
    }

    fn finish_check(&self, check: Check, cfg: &RepoConfig, actor: &str, held: &Claimed) -> bool {
        let marker = check.marker();
        match self.complete_check(check, cfg, actor, held) {
            Ok(wake) => wake,
            Err(err) => {
                marker.record(cfg, self.store_access(), &err, actor);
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
        let stop = || self.ci.stopping();
        let wait = self.ci.command_wait;
        let verdict = match check.run(cfg, store, self.worktrees.as_ref(), actor, wait, &stop) {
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
            Ran::NoCapacity(why) => {
                check.defer_capacity(store, why)?;
                return Ok(false);
            }
            Ran::Held(Held::Outdated(now)) => return self.record_stale(&check, &now, actor),
            Ran::Held(held) => {
                let wake = !matches!(held, Held::Stopped | Held::Left);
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
        let (host, _guard) = match check.settle(&result, cfg, store, self.worktrees.as_ref(), &newer, lock, live)? {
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

    fn record_stale(&self, check: &Check, now: &Outdated, actor: &str) -> Result<bool> {
        let entry = &check.entry;
        if let Ok(host) = self.host(&entry.repo) {
            host.invalidate_cache();
        }
        self.append_event(&entry.repo, Some(entry.issue), STALE, actor, &check.stale(now))?;
        let paused = self.read_cfg()?.repo(&entry.repo).is_ok_and(|cfg| cfg.paused);
        check.say_stale(now, paused, self.store_access())?;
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
