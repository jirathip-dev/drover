use crate::config::{Config, RepoConfig};
use crate::heavy::HeavySlots;
use crate::model::LaneInfo;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

#[derive(Default)]
pub struct Schedule {
    pub jobs: Rotation,
    pub ratchets: Rotation,
    pub mirror_sync: Rotation,
    pub mirror_watch: Rotation,
    pub outbound_ci: Rotation,
    drive: Rotation,
    history: Mutex<History>,
}

#[derive(Default)]
pub struct Rotation(AtomicUsize);

impl Rotation {
    pub fn targets(
        &self,
        cfg: &Config,
        repo: Option<&str>,
        eligible: impl Fn(&RepoConfig) -> bool,
    ) -> anyhow::Result<Vec<String>> {
        let mut targets = cfg.target_repos(repo)?;
        targets.retain(|name| cfg.repo.get(name).is_some_and(&eligible));
        self.rotate(&mut targets);
        Ok(targets)
    }

    fn rotate<T>(&self, targets: &mut [T]) {
        if targets.len() > 1 {
            let start = self.0.fetch_add(1, Ordering::Relaxed) % targets.len();
            targets.rotate_left(start);
        }
    }
}

pub struct DriveBudget {
    pub heavy: HeavySlots,
    pub held_serial: HashSet<String>,
}

impl DriveBudget {
    /// The slots and serial locks the listed lanes hold. `None`, when Shed could not list them, leaves nothing free.
    pub fn from_listing(cfg: &Config, listed: Option<&[LaneInfo]>) -> Self {
        let Some(lanes) = listed else {
            return Self {
                heavy: HeavySlots::unknown_lanes(cfg),
                held_serial: cfg.repo.values().flat_map(|repo| repo.serial.iter().cloned()).collect(),
            };
        };
        let held_serial = lanes
            .iter()
            .filter(|lane| lane.is_live())
            .filter_map(|lane| cfg.repo.get(lane.repo.as_deref()?))
            .flat_map(|repo| repo.serial.iter().cloned())
            .collect();
        Self {
            heavy: HeavySlots::from_lanes(cfg, lanes),
            held_serial,
        }
    }
}

#[derive(Default)]
struct History {
    sequence: u64,
    repos: HashMap<String, LastTurn>,
}

#[derive(Default)]
struct LastTurn {
    lane: u64,
    overflow: u64,
    waiting: Waiting,
}

#[derive(Clone, Copy, Default)]
pub struct Waiting {
    pub heavy: bool,
    pub serial: bool,
}

impl Waiting {
    fn competes(self, repo: &RepoConfig, peer: &RepoConfig, budget: &DriveBudget) -> bool {
        (self.heavy && repo.heavy && peer.heavy && budget.heavy.free())
            || (self.serial
                && !repo.serial.iter().any(|lock| budget.held_serial.contains(lock))
                && repo.serial.iter().any(|lock| peer.serial.contains(lock)))
    }
}

impl Schedule {
    pub fn drive_order<'a>(
        &self,
        cfg: &'a Config,
        kicked: Option<&BTreeSet<String>>,
        budget: &DriveBudget,
    ) -> Vec<&'a str> {
        let mut history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
        history.repos.retain(|name, _| cfg.repo.contains_key(name));
        let mut targets: Vec<_> = cfg
            .repo
            .iter()
            .filter(|(name, repo)| {
                kicked.is_none_or(|names| {
                    names.contains(*name)
                        || history.repos.get(*name).is_some_and(|last| {
                            names
                                .iter()
                                .filter_map(|r| cfg.repo.get(r))
                                .any(|peer| last.waiting.competes(repo, peer, budget))
                        })
                })
            })
            .map(|(name, _)| name.as_str())
            .collect();
        self.drive.rotate(&mut targets);
        targets.sort_by_key(|name| history.repos.get(*name).map_or(0, |last| last.lane));
        targets
    }

    pub fn order_checks<T>(&self, turns: &mut VecDeque<(&str, T)>) {
        let history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
        turns
            .make_contiguous()
            .sort_by_key(|(name, _)| history.repos.get(*name).map_or(0, |last| last.overflow));
    }

    pub fn record(&self, name: &str, lane: bool, overflow: bool, waiting: Waiting) {
        let mut history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
        history.sequence = history.sequence.wrapping_add(1);
        let seq = history.sequence;
        let last = history.repos.entry(name.to_string()).or_default();
        last.waiting = waiting;
        if lane {
            last.lane = seq;
        }
        if overflow {
            last.overflow = seq;
        }
    }
}
