use super::{lockfile, DroverService, Store, Turn};
use crate::config::{Config, OnTimeout};
use crate::lockfile::LockGuard;
use crate::model::{EventRecord, RunningCheck, SelfUpdateState, SelfUpdateStatus};
use crate::release::{self, NotPublished};
use crate::self_update::{self, Build, Host, UpdateOpts, World};
use anyhow::{anyhow, ensure, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::Duration;

const POLL: Duration = Duration::from_secs(5);
const TURN: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum Phase {
    #[default]
    Idle,
    Waiting {
        build: Build,
        since: i64,
        until: i64,
        told: bool,
    },
    Installing {
        build: Build,
        since: i64,
    },
    Deferred {
        build: Build,
        since: i64,
        until: i64,
    },
    Failed {
        build: Build,
        since: i64,
        detail: String,
    },
    Blocked {
        since: i64,
        detail: String,
    },
}

/// What one self-update pass leaves for its caller: when to run the next one, and whether the status changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfUpdatePass {
    pub next: Duration,
    pub changed: bool,
}

fn after(now: i64, secs: u64) -> i64 {
    now.saturating_add(i64::try_from(secs).unwrap_or(i64::MAX))
}

pub(crate) struct Updater<'a> {
    pub(crate) world: &'a dyn World,
    pub(crate) cfg: &'a Config,
    pub(crate) exe: &'a Path,
    pub(crate) turn: Duration,
}

impl Updater<'_> {
    fn staged(&self) -> PathBuf {
        self_update::staged_path(self.exe)
    }

    fn every(&self) -> Duration {
        Duration::from_secs(self.cfg.self_update.check_secs)
    }
}

impl DroverService {
    /// Look for a newer build, wait for the running checks or hand the restart over, whichever is due. Meant for the server's own loop with `[self_update] auto`.
    pub fn self_update_pass(&self, exe: &Path) -> SelfUpdatePass {
        let before = self.phase();
        let opts = UpdateOpts {
            exe: exe.to_path_buf(),
            dry_run: false,
            channel: None,
            restart: true,
        };
        let next = match (self.read_cfg(), self.config_path.as_deref()) {
            (Ok(cfg), Some(cfg_path)) => {
                let world = Host {
                    cfg: &cfg,
                    cfg_path,
                    opts: &opts,
                };
                let up = Updater {
                    world: &world,
                    cfg: &cfg,
                    exe,
                    turn: TURN,
                };
                self.self_update_step(&up, Store::now_ts())
            }
            _ => Duration::from_mins(5),
        };
        SelfUpdatePass {
            next,
            changed: before != self.phase(),
        }
    }

    pub(crate) fn self_update_step(&self, up: &Updater<'_>, now: i64) -> Duration {
        let every = up.every();
        let step = match self.phase() {
            Phase::Deferred { until, .. } if now < until => {
                let left = u64::try_from(until.saturating_sub(now)).unwrap_or(0);
                return every.min(Duration::from_secs(left));
            }
            Phase::Waiting {
                build,
                since,
                until,
                told,
            } => self.wait_or_install(up, &build, (since, until, told), now),
            _ => self.look(up, now),
        };
        step.unwrap_or_else(|e| {
            let detail = format!("{e:#}");
            let since = match self.phase() {
                Phase::Blocked { since, detail: told } if told == detail => since,
                _ => now,
            };
            self.enter_phase(Phase::Blocked { since, detail });
            every
        })
    }

    fn look(&self, up: &Updater<'_>, now: i64) -> Result<Duration> {
        let (world, cfg, exe) = (up.world, up.cfg, up.exe);
        let settings = &cfg.self_update;
        let every = up.every();
        let head = world.head(&settings.drover.repo, &settings.channel)?;
        let live = release::sha_of(&world.version_of(exe)?)
            .ok_or_else(|| anyhow!("this build names no commit, run `drover self-update` once"))?;
        if live == head {
            drop(std::fs::remove_file(up.staged()));
            self.enter_phase(Phase::Idle);
            return Ok(every);
        }
        let build = Build::new(&settings.channel, &head, Some(&live));
        ensure!(
            world.is_newer(&live, &head)?,
            "{} on `{}` does not contain the installed commit {live}, so it is not newer",
            build.tag,
            settings.channel
        );
        if let Some((since, detail)) = self.tried_before(cfg, &build)? {
            drop(std::fs::remove_file(up.staged()));
            self.enter_phase(Phase::Failed { build, since, detail });
            return Ok(every);
        }
        ensure!(
            world.serves_here()?,
            "{} does not run this server, so it cannot restart itself (`drover timer install`)",
            crate::timer::SERVE
        );
        if let Err(e) = self_update::stage_beside(world, cfg, &build, exe) {
            if e.downcast_ref::<NotPublished>().is_none() {
                return Err(e.context(format!("downloading {}", build.tag)));
            }
            self.enter_phase(Phase::Idle);
            return Ok(every);
        }
        let wait = (now, after(now, settings.max_wait_secs), false);
        self.enter_phase(Phase::Waiting {
            build: build.clone(),
            since: wait.0,
            until: wait.1,
            told: wait.2,
        });
        self.wait_or_install(up, &build, wait, now)
    }

    fn last_try(&self, cfg: &Config, build: &Build) -> Result<Option<EventRecord>> {
        let repo = &cfg.self_update.drover.repo;
        let events = self.with_store(|s| s.events_of_kinds(repo, &self_update::KINDS))?;
        let same = |e: &EventRecord| e.data.get("sha").and_then(Value::as_str) == Some(&build.sha);
        Ok(events.into_iter().rev().find(same))
    }

    fn tried_before(&self, cfg: &Config, build: &Build) -> Result<Option<(i64, String)>> {
        self.settle(cfg, build, "the update did not finish")?;
        let last = self.last_try(cfg, build)?;
        Ok(last.map(|last| {
            let error = last.data.get("error").and_then(Value::as_str);
            let detail = error.unwrap_or("it was installed before and has been replaced");
            (last.ts, detail.to_string())
        }))
    }

    fn settle(&self, cfg: &Config, build: &Build, error: &str) -> Result<()> {
        let last = self.last_try(cfg, build)?;
        if last.is_some_and(|last| last.kind == self_update::STARTED) {
            drop(self_update::alone(cfg)?);
            self.record_update(cfg, self_update::FAILED, build, &json!({"error": error}))?;
        }
        Ok(())
    }

    fn wait_or_install(
        &self,
        up: &Updater<'_>,
        build: &Build,
        (since, until, told): (i64, i64, bool),
        now: i64,
    ) -> Result<Duration> {
        let cfg = up.cfg;
        let running = self.ci.running_here();
        let turn = if running.is_empty() {
            self.update_turn(up.turn)?
        } else {
            Turn::Busy
        };
        let turn = match turn {
            Turn::Held(guard) if self.ci.running_here().is_empty() => Some(guard),
            _ => None,
        };
        if let Some(guard) = turn {
            return self.install(up, build, &[], guard, now);
        }
        if now < until {
            if !told && !running.is_empty() {
                self.record_update(
                    cfg,
                    "self-update-waiting",
                    build,
                    &json!({"checks": running, "until": until}),
                )?;
                self.enter_phase(Phase::Waiting {
                    build: build.clone(),
                    since,
                    until,
                    told: true,
                });
            }
            return Ok(POLL);
        }
        if cfg.self_update.on_timeout == OnTimeout::Restart {
            return self.install(up, build, &running, None, now);
        }
        let retry = after(now, cfg.self_update.retry_secs);
        self.enter_phase(Phase::Deferred {
            build: build.clone(),
            since: now,
            until: retry,
        });
        let waited = now.saturating_sub(since);
        let data = json!({"checks": running, "waited_secs": waited, "retry_at": retry});
        self.record_update(cfg, "self-update-deferred", build, &data)?;
        self.kick(None, "self-update deferred");
        Ok(Duration::from_secs(
            cfg.self_update.check_secs.min(cfg.self_update.retry_secs),
        ))
    }

    fn install(
        &self,
        up: &Updater<'_>,
        build: &Build,
        cut_off: &[RunningCheck],
        guard: Option<LockGuard>,
        now: i64,
    ) -> Result<Duration> {
        let cfg = up.cfg;
        self_update::says(up.world, &up.staged(), &build.sha)?;
        drop(self_update::alone(cfg)?);
        self.record_update(cfg, self_update::STARTED, build, &json!({"cut_off": cut_off}))?;
        self.enter_phase(Phase::Installing {
            build: build.clone(),
            since: now,
        });
        let handed = up.world.hand_over(&build.sha, &|| self.ci.stopping());
        drop(guard);
        if self.ci.stopping() {
            return Ok(POLL);
        }
        self.enter_phase(Phase::Idle);
        self.kick(None, "self-update ended");
        if let Err(e) = handed {
            self.settle(cfg, build, &format!("{e:#}"))?;
        }
        Ok(POLL)
    }

    fn update_turn(&self, wait: Duration) -> Result<Turn> {
        let Some(path) = self.drive_lock.as_deref() else {
            return Ok(Turn::Held(None));
        };
        let file = lockfile::open(path)?;
        let locked = self
            .maintenance
            .with_turn(wait, |left| lockfile::lock_within(&file, left))?;
        Ok(if locked {
            Turn::Held(Some(LockGuard::new(file)))
        } else {
            Turn::Busy
        })
    }

    fn record_update(&self, cfg: &Config, kind: &str, build: &Build, more: &Value) -> Result<()> {
        self.append_event(&cfg.self_update.drover.repo, None, kind, "daemon", &build.event(more))
    }

    fn phase(&self) -> Phase {
        self.update.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn enter_phase(&self, phase: Phase) {
        *self.update.lock().unwrap_or_else(PoisonError::into_inner) = phase;
    }

    pub(super) fn checks_held(&self) -> Option<String> {
        match self.phase() {
            Phase::Waiting { build, .. } | Phase::Installing { build, .. } => {
                Some(format!("waiting for Drover to update to {}", build.tag))
            }
            _ => None,
        }
    }

    pub(super) fn self_update_status(&self) -> Option<SelfUpdateStatus> {
        let mut status = SelfUpdateStatus {
            state: SelfUpdateState::Waiting,
            build: None,
            sha: None,
            since: 0,
            until: None,
            checks: Vec::new(),
            detail: None,
        };
        let build = match self.phase() {
            Phase::Idle => return None,
            Phase::Waiting {
                build, since, until, ..
            } => {
                status.checks = self.ci.running_here();
                (status.since, status.until) = (since, Some(until));
                status.detail = status.checks.is_empty().then(|| "waiting for the current drive".into());
                Some(build)
            }
            Phase::Installing { build, since } => {
                status.checks = self.ci.running_here();
                (status.state, status.since) = (SelfUpdateState::Installing, since);
                Some(build)
            }
            Phase::Deferred { build, since, until } => {
                (status.state, status.since, status.until) = (SelfUpdateState::Deferred, since, Some(until));
                Some(build)
            }
            Phase::Failed { build, since, detail } => {
                (status.state, status.since, status.detail) = (SelfUpdateState::Failed, since, Some(detail));
                Some(build)
            }
            Phase::Blocked { since, detail } => {
                (status.state, status.since, status.detail) = (SelfUpdateState::Blocked, since, Some(detail));
                None
            }
        };
        if let Some(build) = build {
            (status.build, status.sha) = (Some(build.tag), Some(build.sha));
        }
        Some(status)
    }
}
