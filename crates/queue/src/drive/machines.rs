use super::checks::{is_errored, Reservation};
use super::StoreAccess;
use crate::check_runner::{Offers, RUNNER_WAIT, WORKER_WAIT};
use crate::config::runners::{RunnerConfig, RunnerName};
use crate::config::Config;
use crate::db::Store;
use crate::flow::in_flight_limit;
use crate::model::{
    CheckSlots, HostPr, LaneInfo, Place, QueueEntry, RepoStatus, RunnerSkip, RunsOn, SlotNeed, StatusSnapshot,
};
use crate::records::batch::Batch;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// The open pull requests of each repo, as its host last listed them.
pub type OpenPrs = HashMap<String, Arc<[HostPr]>>;

/// The checks that run now, with the saved batches of their repos to tell which pull requests a batch check has.
#[derive(Default)]
pub struct Running {
    checks: Vec<Reservation>,
    batches: Vec<Batch>,
    open: Arc<OpenPrs>,
    live: Option<HashSet<String>>,
}

impl Running {
    pub fn load(store: &Store, checks: Vec<Reservation>, open: Arc<OpenPrs>) -> Result<Self> {
        let repos: BTreeSet<_> = checks.iter().filter_map(Reservation::batch_repo).collect();
        let found: Vec<_> = repos.into_iter().map(|r| store.batches(r)).collect::<Result<_>>()?;
        let batches = found.into_iter().flatten().collect();
        Ok(Self {
            checks,
            batches,
            open,
            live: None,
        })
    }

    /// Counts only the lanes that `listed` shows as live. Without a list, every saved lane counts as one that runs.
    #[must_use]
    pub fn with_lanes(self, listed: Option<&[LaneInfo]>) -> Self {
        let live = |lanes: &[LaneInfo]| lanes.iter().filter(|l| l.is_live()).map(|l| l.name.clone()).collect();
        Self {
            live: listed.map(live),
            ..self
        }
    }

    fn check(&self, entry: &QueueEntry) -> Option<&Reservation> {
        let check = self.checks.iter().find(|r| r.checks(entry, &self.batches))?;
        (!self.moved(entry)).then_some(check)
    }

    /// Whether a lane of this issue runs, or a check of it, alone or in a batch and at whatever head.
    pub fn works_on(&self, entry: &QueueEntry) -> bool {
        let lane = |name: &String| self.live.as_ref().is_none_or(|live| live.contains(name));
        let covers = |c: &Reservation| c.covers(&entry.repo, entry.issue, &self.batches);
        entry.lane.as_ref().is_some_and(lane) || self.checks.iter().any(covers)
    }

    fn moved(&self, entry: &QueueEntry) -> bool {
        let mut open = self.open.get(&entry.repo).into_iter().flat_map(|prs| prs.iter());
        let live = open.find(|pr| entry.pr_number == Some(pr.number));
        live.is_some_and(|pr| !pr.head_sha.is_empty() && entry.head_sha.as_ref() != Some(&pr.head_sha))
    }
}

pub(super) fn drop_ended_choices(
    store: StoreAccess<'_>,
    entry: &mut QueueEntry,
    offers: &Offers,
    head: &str,
) -> Result<()> {
    let now = Store::now_ts();
    if offers.drop_ended_choices(&mut entry.workflow.runner_skips, Some(head), now) {
        store.with(|s| {
            s.queue_update_workflow(&entry.repo, entry.issue, |_, saved| {
                Ok(offers.drop_ended_choices(&mut saved.runner_skips, Some(head), now))
            })
        })?;
    }
    Ok(())
}

/// Drops the saved choices for this host that `cfg` does not allow, also in a paused repo and in one that `cfg` does not list.
pub fn end_choices(store: &Store, cfg: &Config) -> Result<()> {
    let now = Store::now_ts();
    for mut entry in store.queue_list(None, false)? {
        let repo = entry.repo.as_str();
        let offers = cfg.repo.get(repo).map(|r| Offers::new(cfg, repo, r, &[]));
        let offers = offers.unwrap_or_default();
        let end = |skips: &mut Vec<RunnerSkip>| offers.drop_ended_choices(skips, None, now);
        if end(&mut entry.workflow.runner_skips) {
            store.queue_update_workflow(&entry.repo, entry.issue, |_, saved| Ok(end(&mut saved.runner_skips)))?;
        }
    }
    Ok(())
}

/// Adds the checks that run now to a status: their build slots, the machine of each lane and check, and the slots of each machine. While `held` says why no check may start, no pull request waits for a slot.
pub fn show(snapshot: &mut StatusSnapshot, cfg: &Config, now: &Running, held: Option<&str>) {
    let running = now.checks.as_slice();
    for check in running {
        check.account(&mut snapshot.heavy);
    }
    snapshot.heavy_in_flight = snapshot.heavy.active;
    for lane in snapshot
        .active_lanes
        .iter_mut()
        .filter(|l| l.is_live() && l.exit.is_none())
    {
        lane.runs_on = Some(lane_machine(cfg, lane));
    }
    let waiting = if held.is_none() {
        waiting(cfg, running, &snapshot.queue_items, snapshot.now)
    } else {
        BTreeMap::new()
    };
    snapshot.check_slots = slots(cfg, running, &waiting);
    recount(snapshot, cfg, now);
    let run = |entry: &QueueEntry| now.check(entry).map(|r| r.run(cfg));
    if snapshot.queue_items.iter().any(|e| run(e).is_some()) {
        let with_check = |entry: &QueueEntry| QueueEntry {
            check: run(entry),
            ..entry.clone()
        };
        snapshot.queue_items = snapshot.queue_items.iter().map(with_check).collect();
    }
}

fn recount(snapshot: &mut StatusSnapshot, cfg: &Config, now: &Running) {
    let items = &snapshot.queue_items;
    let claimed = items.iter().filter(|e| e.has_claim());
    let repos: BTreeSet<&str> = claimed.map(|e| e.repo.as_str()).collect();
    if repos.is_empty() {
        return;
    }
    let count = |status: &RepoStatus| {
        let mut status = status.clone();
        if let Some(repo) = cfg
            .repo
            .get(&status.name)
            .filter(|_| repos.contains(status.name.as_str()))
        {
            let own: Vec<_> = items.iter().filter(|e| e.repo == status.name).cloned().collect();
            status.limit = in_flight_limit(repo, &own, |e| now.works_on(e));
        }
        status
    };
    snapshot.repos = snapshot.repos.iter().map(count).collect();
}

fn lane_machine(cfg: &Config, lane: &LaneInfo) -> RunsOn {
    if lane.cloud {
        RunsOn {
            place: Place::Cloud,
            name: cfg.cloud.label.trim().into(),
        }
    } else {
        cfg.machine(RunnerName::Local)
    }
}

fn slot_wait(entry: &QueueEntry) -> Option<&SlotNeed> {
    let shown = entry.waiting.as_deref().filter(|_| !entry.pr_draft)?;
    let current = is_errored(entry) || shown.contains(WORKER_WAIT) || shown.contains(RUNNER_WAIT);
    entry.workflow.slot_wait.as_ref().filter(|_| current)
}

fn waiting(cfg: &Config, running: &[Reservation], entries: &[QueueEntry], now: i64) -> BTreeMap<RunnerName, usize> {
    let running: Vec<_> = running.iter().map(|r| r.runner).collect();
    let mut waiting = BTreeMap::new();
    let mut batches = HashSet::new();
    for entry in entries {
        let Some(repo) = cfg.repo.get(&entry.repo).filter(|r| !r.paused) else {
            continue;
        };
        let Some(need) = slot_wait(entry) else {
            continue;
        };
        let full = Offers::new(cfg, &entry.repo, repo, &running).waits_at(entry, need, now);
        let mut first = || {
            let batch = entry.batch.as_ref();
            batch.is_none_or(|b| batches.insert((entry.repo.as_str(), b.id.as_str())))
        };
        if let Some(runner) = full.filter(|_| first()) {
            *waiting.entry(runner).or_default() += 1;
        }
    }
    waiting
}

fn slots(cfg: &Config, running: &[Reservation], waiting: &BTreeMap<RunnerName, usize>) -> Vec<CheckSlots> {
    let row = |runner: RunnerName| {
        let settings = cfg.check_runner.get(&runner);
        let on = runner == RunnerName::Local || settings.is_some_and(|s| s.enabled);
        let active = running.iter().filter(|r| r.runner == runner).count();
        (on || active > 0).then(|| CheckSlots {
            runs_on: cfg.machine(runner),
            active,
            max: if on { settings.map_or(1, RunnerConfig::slots) } else { 0 },
            waiting: waiting.get(&runner).copied().unwrap_or_default(),
        })
    };
    let set_up = cfg.check_runner.keys().copied().chain(running.iter().map(|r| r.runner));
    let all: BTreeSet<_> = std::iter::once(RunnerName::Local).chain(set_up).collect();
    all.into_iter().filter_map(row).collect()
}

#[cfg(test)]
mod tests;
