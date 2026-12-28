use super::DroverService;
use crate::config::Config;
use crate::db::Store;
use crate::disk::usage::{disk_usage, DiskUsage};
use crate::model::{AskRecord, IssueStage};
use crate::push::apns::{
    covers, plan, Alert, ApnsToken, Counters, Event, Outcome, Push, Relay, Step, TokenFilter, TokenKind, ENDED,
};
use crate::push::PushMessage;
use crate::records::apns::{TokenRow, Warning};
use crate::shed::LaneRunner;
use anyhow::{anyhow, Result};
use serde_json::json;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const BATCH: Duration = Duration::from_secs(10);
const DRAIN: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Queue {
    config: Arc<Config>,
    alerts: VecDeque<(String, Alert)>,
    refresh: bool,
    busy: bool,
    closing: bool,
    last_errors: Vec<String>,
    lanes: u64,
}

pub(super) struct Pusher {
    store: Arc<Mutex<Store>>,
    lanes: Arc<dyn LaneRunner>,
    disk: fn(&Path) -> Option<DiskUsage>,
    queue: Mutex<Queue>,
    changed: Condvar,
}

#[derive(Default)]
struct Tally {
    sent: usize,
    started: usize,
    ended: usize,
    pruned: usize,
    errors: Vec<String>,
}

impl Pusher {
    pub(super) fn new(store: Arc<Mutex<Store>>, lanes: Arc<dyn LaneRunner>) -> Self {
        Self {
            store,
            lanes,
            disk: disk_usage,
            queue: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        f(&*self.store.lock().map_err(|_| anyhow!("store lock poisoned"))?)
    }

    fn submit(self: &Arc<Self>, config: Arc<Config>, alert: Option<(String, Alert)>, inline: bool) {
        let mut queue = self.queue();
        queue.config = config;
        queue.alerts.extend(alert);
        queue.refresh = true;
        let running = std::mem::replace(&mut queue.busy, true);
        drop(queue);
        if running {
            self.changed.notify_all();
        } else if inline {
            self.run(true);
        } else {
            let worker = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("drover-apns".into())
                .spawn(move || worker.run(false));
            if spawned.is_err() {
                self.queue().busy = false;
                self.changed.notify_all();
            }
        }
    }

    fn run(&self, once: bool) {
        let mut queue = self.queue();
        loop {
            let config = Arc::clone(&queue.config);
            if let Some((repo, alert)) = queue.alerts.pop_front() {
                drop(queue);
                drop(self.send_alert(&config, &repo, &alert));
                queue = self.queue();
                continue;
            }
            let mut hold = None;
            if std::mem::take(&mut queue.refresh) {
                drop(queue);
                self.announce_asks(&config);
                hold = self.sync_activities(&config).unwrap_or_default();
                queue = self.queue();
            }
            if queue.refresh || !queue.alerts.is_empty() {
                continue;
            }
            let Some(hold) = hold.filter(|_| !once && !queue.closing) else {
                queue.busy = false;
                drop(queue);
                self.changed.notify_all();
                return;
            };
            queue = self
                .changed
                .wait_timeout_while(queue, hold, |q| !q.refresh && !q.closing)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            queue.refresh = true;
        }
    }

    fn drain(&self) {
        let mut queue = self.queue();
        queue.closing = true;
        self.changed.notify_all();
        drop(self.changed.wait_timeout_while(queue, DRAIN, |q| q.busy));
    }

    fn announce_asks(&self, cfg: &Config) {
        let fresh = self
            .with_store(|s| s.apns_new_asks(Store::now_ts()))
            .unwrap_or_default();
        for (repo, id) in fresh {
            drop(self.send_alert(cfg, &repo, &Alert::Ask(id)));
        }
    }

    fn send_alert(&self, cfg: &Config, repo: &str, alert: &Alert) -> Result<()> {
        let mut rows = self.with_store(Store::apns_tokens)?;
        rows.retain(|r| r.token.kind == TokenKind::Alert);
        if rows.is_empty() {
            return Ok(());
        }
        let mut tally = Tally::default();
        match Relay::open(&cfg.push.apns) {
            Ok(Some(relay)) => {
                let now = Store::now_ts();
                let push = Push::alert(alert, cfg.push.ttl(), now);
                let start = Instant::now();
                for (at, row) in rows.iter().enumerate() {
                    if start.elapsed() >= BATCH {
                        tally
                            .errors
                            .push(format!("{} device(s) skipped, relay too slow", rows.len() - at));
                        break;
                    }
                    if self.deliver(&relay, row, &push, &mut tally)? {
                        tally.sent += 1;
                    }
                }
            }
            Ok(None) => return Ok(()),
            Err(e) => tally.errors.push(format!("{e:#}")),
        }
        self.with_store(|s| {
            s.append_event(
                repo,
                None,
                "apns-sent",
                "drover",
                &json!({
                    "kind": alert.kind(),
                    "sent": tally.sent,
                    "pruned": tally.pruned,
                    "errors": tally.errors,
                }),
            )
        })?;
        Ok(())
    }

    fn deliver(&self, relay: &Relay, row: &TokenRow, push: &Push, tally: &mut Tally) -> Result<bool> {
        let error = match relay.send(&row.token, push, Store::now_ts()) {
            Ok(Outcome::Sent) => return Ok(true),
            Ok(Outcome::Gone) => {
                let pruned = self.with_store(|s| s.apns_prune(row))?;
                tally.pruned += usize::from(pruned);
                if pruned && row.token.kind == TokenKind::Update {
                    self.queue().refresh = true;
                }
                return Ok(false);
            }
            Ok(Outcome::Refused(why)) => why,
            Err(e) => format!("{e:#}"),
        };
        if !tally.errors.contains(&error) {
            tally.errors.push(error);
        }
        Ok(false)
    }

    fn counters(&self, cfg: &Config, open_asks: usize, alerts: usize) -> Result<Counters> {
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        let queued = self.with_store(|s| s.queue_list(None, false))?;
        let driven = |repo: &str| cfg.repo.get(repo).is_some_and(|r| !r.paused);
        let checking = queued
            .iter()
            .filter(|q| q.stage == IssueStage::Checking && driven(&q.repo))
            .count();
        let listed = self.lanes.list_lanes(None);
        let active_lanes = {
            let mut queue = self.queue();
            if let Ok(lanes) = &listed {
                queue.lanes = count(lanes.iter().filter(|l| l.is_live()).count());
            }
            queue.lanes
        };
        Ok(Counters {
            open_asks: count(open_asks),
            active_lanes,
            checking: count(checking),
            disk_free_gb: (self.disk)(&cfg.work_dir).map_or(0, |d| d.available_bytes >> 30),
            alerts: count(alerts),
        })
    }

    fn sync_activities(&self, cfg: &Config) -> Result<Option<Duration>> {
        let (mut rows, open_asks, warnings) = self.with_store(|s| {
            Ok((
                s.apns_tokens()?,
                s.list_asks(None, true)?.len(),
                active_warnings(cfg, &s.apns_warnings()?),
            ))
        })?;
        rows.retain(|r| r.token.kind != TokenKind::Alert);
        let updating = rows.iter().any(|r| r.token.kind == TokenKind::Update);
        let state = if updating || (!rows.is_empty() && open_asks + warnings > 0) {
            self.counters(cfg, open_asks, warnings)?
        } else {
            Counters::default()
        };
        let now = Store::now_ts();
        let mut hold: Option<i64> = None;
        let mut due = Vec::new();
        for row in &rows {
            let covered = rows.iter().any(|r| covers(r, row, now));
            match plan(row, &state, covered, now) {
                Step::Idle => {}
                Step::Reset => drop(self.with_store(|s| s.apns_claim(row, None, row.sent_at))?),
                Step::Hold(secs) => hold = Some(hold.map_or(secs, |h| h.min(secs))),
                Step::Send(event) => due.push((row, event)),
            }
        }
        if !due.is_empty() {
            let mut tally = Tally::default();
            match Relay::open(&cfg.push.apns) {
                Ok(Some(relay)) => self.send_due(&relay, &due, &state, now, &mut tally)?,
                Ok(None) => {}
                Err(e) => tally.errors.push(format!("{e:#}")),
            }
            self.record_activity(&tally)?;
        }
        Ok(hold.and_then(|s| u64::try_from(s).ok()).map(Duration::from_secs))
    }

    fn send_due(
        &self,
        relay: &Relay,
        due: &[(&TokenRow, Event)],
        state: &Counters,
        now: i64,
        tally: &mut Tally,
    ) -> Result<()> {
        let shown = serde_json::to_string(state)?;
        let start = Instant::now();
        for (row, event) in due {
            if start.elapsed() >= BATCH {
                break;
            }
            let mark = if *event == Event::End { ENDED } else { &shown };
            if !self.with_store(|s| s.apns_claim(row, Some(mark), now))? {
                continue;
            }
            if self.deliver(relay, row, &Push::activity(*event, state, now), tally)? {
                match event {
                    Event::Start => tally.started += 1,
                    Event::Update { .. } => {}
                    Event::End => {
                        tally.ended += 1;
                        self.with_store(|s| s.apns_prune(row))?;
                    }
                }
            } else {
                let claimed = TokenRow {
                    sent: Some(mark.to_string()),
                    sent_at: now,
                    ..(*row).clone()
                };
                self.with_store(|s| s.apns_claim(&claimed, None, now))?;
            }
        }
        Ok(())
    }

    fn record_activity(&self, tally: &Tally) -> Result<()> {
        let repeated = {
            let mut queue = self.queue();
            let same = queue.last_errors == tally.errors;
            queue.last_errors.clone_from(&tally.errors);
            same
        };
        if repeated && tally.started + tally.ended + tally.pruned == 0 {
            return Ok(());
        }
        self.with_store(|s| {
            s.append_event(
                "drover",
                None,
                "apns-activity",
                "drover",
                &json!({
                    "started": tally.started,
                    "ended": tally.ended,
                    "pruned": tally.pruned,
                    "errors": tally.errors,
                }),
            )
        })?;
        Ok(())
    }
}

fn active_warnings(cfg: &Config, rows: &[(String, String)]) -> usize {
    let disk = Warning::Disk.as_str();
    let repos = rows
        .iter()
        .filter(|(kind, scope)| kind != disk && cfg.repo.get(scope).is_some_and(|r| !r.paused))
        .count();
    repos + usize::from(rows.iter().any(|(kind, _)| kind == disk))
}

impl DroverService {
    #[cfg(test)]
    pub(crate) fn with_push_disk_for_test(mut self, disk: fn(&Path) -> Option<DiskUsage>) -> Self {
        Arc::get_mut(&mut self.apns).unwrap().disk = disk;
        self
    }

    /// Whether iOS pushes can go out: `[push.apns]` is on and its identity key loads.
    pub fn apns_ready(&self) -> Result<bool> {
        Ok(Relay::open(&self.read_cfg()?.push.apns).is_ok_and(|r| r.is_some()))
    }

    /// Keep an APNs token, replacing the one its device (alert, start) or activity (update) had in the same environment.
    pub fn apns_register(&self, token: ApnsToken, actor: &str) -> Result<()> {
        let token = token.normalized()?;
        self.with_store(|s| {
            if s.apns_register(&token, Store::now_ts())? {
                let detail = json!({ "kind": token.kind, "env": token.env, "pinned": token.pinned });
                s.append_event("drover", None, "apns-registered", actor, &detail)?;
            }
            Ok(())
        })?;
        self.apns_submit(None);
        Ok(())
    }

    /// Forget every APNs token `filter` matches and return how many there were.
    pub fn apns_unregister(&self, filter: TokenFilter, actor: &str) -> Result<usize> {
        let filter = filter.normalized()?;
        let removed = self.with_store(|s| {
            let removed = s.apns_unregister(&filter)?;
            if removed > 0 {
                s.append_event(
                    "drover",
                    None,
                    "apns-unregistered",
                    actor,
                    &json!({ "removed": removed }),
                )?;
            }
            Ok(removed)
        })?;
        if removed > 0 {
            self.apns_submit(None);
        }
        Ok(removed)
    }

    /// Finish the iOS pushes already queued, waiting at most 20 seconds. Call before the process exits.
    pub fn drain_apns(&self) {
        self.apns.drain();
    }

    pub(super) fn notify_ask(&self, ask: &AskRecord) {
        self.push_notify(&ask.repo, PushMessage::for_ask(ask));
        self.apns_refresh();
    }

    pub(crate) fn apns_warn(&self, kind: Warning, scope: &str, active: bool) {
        if !self.read_cfg().is_ok_and(|c| c.push.apns.enabled) {
            return;
        }
        let raised = self.with_store(|s| s.apns_set_warning(kind, scope, active, Store::now_ts()));
        if raised.unwrap_or(false) {
            let repo = if kind == Warning::Disk { "drover" } else { scope };
            self.apns_submit(Some((repo.to_string(), Alert::Warning(kind))));
        }
    }

    pub(super) fn apns_warn_reserve(&self, wait: Option<&str>) {
        if wait.is_none_or(|why| why.starts_with(crate::disk::LOW)) {
            self.apns_warn(Warning::Disk, "reserve", wait.is_some());
        }
    }

    pub(super) fn apns_warn_capacity(&self, used_pct: Option<u8>) {
        if let Some(pct) = used_pct {
            self.apns_warn(Warning::Disk, "capacity", pct > crate::ops::DISK_WARNING_THRESHOLD_PCT);
        }
    }

    pub(super) fn apns_refresh(&self) {
        self.apns_submit(None);
    }

    fn apns_submit(&self, alert: Option<(String, Alert)>) {
        if let Some(cfg) = self.read_cfg().ok().filter(|c| c.push.apns.enabled) {
            self.apns.submit(cfg, alert, self.push_inline);
        }
    }
}
