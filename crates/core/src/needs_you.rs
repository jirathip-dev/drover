mod events;

use crate::config::{Config, MirrorConfig, ProviderKind};
use crate::db::Store;
use crate::liveness::{fingerprint, TAIL_LINES};
use crate::model::{AskRecord, LaneInfo, QueueEntry, FLEET_SCOPE};
use crate::ops::resolve_mirror_branches;
use crate::service::DroverService;
use crate::shed::{is_drover_lane_name, provider_of};
use anyhow::Result;
use serde::{Deserialize, Serialize};

pub(crate) const MIRROR_ASK_KIND: &str = "mirror-failing";

const DISK_ID: &str = "stuck-lane:disk";
const FAILED_PUSHES: usize = 3;
const TITLE_CHARS: usize = 200;
const INTAKE_TITLE: &str = "Issues from the GitHub mirror wait for your decision";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NeedKind {
    Ask,
    StuckLane,
    Mirror,
}

impl NeedKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::StuckLane => "stuck-lane",
            Self::Mirror => "mirror",
        }
    }
}

/// One thing that waits for the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedItem {
    /// Stays the same while the problem lasts.
    pub id: String,
    pub kind: NeedKind,
    /// The repo, or [`FLEET_SCOPE`] for a full disk.
    pub repo: String,
    pub issue: Option<u64>,
    pub pr: Option<u64>,
    pub title: String,
    /// When the problem began, in Unix seconds.
    pub since: i64,
    /// The agent that works on it, when there is one.
    pub agent: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NeedSource {
    Asks,
    Queue,
    Lanes,
    Mirrors,
}

/// A source that could not be read, so a problem there would be missing from the items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unreadable {
    pub source: NeedSource,
    pub repo: Option<String>,
    pub detail: String,
}

/// Whether anything needs the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedsYou {
    /// True only when there are no items and every source was read.
    pub ok: bool,
    pub items: Vec<NeedItem>,
    pub unreadable: Vec<Unreadable>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneProgress {
    pub fingerprint: String,
    pub since: i64,
    pub seen_at: i64,
    pub prodded_at: Option<i64>,
}

impl LaneProgress {
    fn moved(&self, fingerprint: &str, now: i64, stall_secs: i64) -> bool {
        let prodded = self.prodded_at.is_some_and(|at| now.saturating_sub(at) < stall_secs);
        self.fingerprint != fingerprint && !prodded
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PushFailure {
    pub at: i64,
    pub error: String,
}

impl PushFailure {
    fn is_leak_refusal(&self) -> bool {
        self.error.contains("mirror push refused") && self.error.contains("leak detected")
    }

    fn is_unconfirmed(&self) -> bool {
        self.error.contains("timed out")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MirrorState {
    Fine,
    Failing { since: i64, leak: bool },
    Unknown { pushes: usize },
}

pub(crate) fn judge_mirror(streak: &[PushFailure]) -> MirrorState {
    let Some(first) = streak.first() else {
        return MirrorState::Fine;
    };
    let leak = streak.iter().any(PushFailure::is_leak_refusal);
    let failed = streak.iter().filter(|f| !f.is_unconfirmed()).count();
    if leak || failed >= FAILED_PUSHES {
        MirrorState::Failing { since: first.at, leak }
    } else if streak.len() >= FAILED_PUSHES {
        MirrorState::Unknown { pushes: streak.len() }
    } else {
        MirrorState::Fine
    }
}

fn public_remote(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let place = format!("{}{path}", host.replacen(':', "/", 1));
    place.strip_suffix(".git").unwrap_or(&place).to_string()
}

fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    match line.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", line.get(..end).unwrap_or_default()),
        None => line.to_string(),
    }
}

fn stall_secs(cfg: &Config, repo: &str) -> i64 {
    cfg.repo
        .get(repo)
        .map_or(0, |r| i64::try_from(r.stall_timeout_secs).unwrap_or(i64::MAX))
}

fn lane_repo(lane: &LaneInfo) -> &str {
    lane.repo.as_deref().unwrap_or("drover")
}

fn watched(lane: &LaneInfo) -> bool {
    lane.is_live() && is_drover_lane_name(&lane.name)
}

fn is_paused(cfg: &Config, repo: &str) -> bool {
    cfg.repo.get(repo).is_some_and(|r| r.paused)
}

fn disk_blocked<'a>(cfg: &Config, queue: &'a [QueueEntry]) -> Vec<&'a QueueEntry> {
    queue
        .iter()
        .filter(|e| !is_paused(cfg, &e.repo) && e.waiting.as_deref().is_some_and(crate::disk::holds_lane))
        .collect()
}

enum LaneState {
    Fine,
    Stuck(i64),
    Unknown(String),
}

struct Answer<'a> {
    svc: &'a DroverService,
    cfg: &'a Config,
    now: i64,
    items: Vec<NeedItem>,
    unreadable: Vec<Unreadable>,
}

impl Answer<'_> {
    fn read<T: Default>(&mut self, source: NeedSource, repo: Option<&str>, result: Result<T>) -> T {
        result.unwrap_or_else(|err| {
            self.missing(source, repo, format!("{err:#}"));
            T::default()
        })
    }

    fn missing(&mut self, source: NeedSource, repo: Option<&str>, detail: String) {
        let entry = Unreadable {
            source,
            repo: repo.map(ToOwned::to_owned),
            detail,
        };
        if !self.unreadable.contains(&entry) {
            self.unreadable.push(entry);
        }
    }

    fn list(&mut self, item: NeedItem) {
        match self.items.iter_mut().find(|i| i.id == item.id) {
            Some(listed) if item.since < listed.since => *listed = item,
            Some(_) => {}
            None => self.items.push(item),
        }
    }

    fn agent(&self, repo: &str, lane: Option<&LaneInfo>) -> Option<String> {
        lane.and_then(|l| l.acp.as_deref())
            .or_else(|| self.cfg.repo.get(repo).map(|r| r.agent.as_str()))
            .map(provider_of)
    }

    fn asks(&mut self, lanes: &[LaneInfo]) -> Vec<AskRecord> {
        let read = self.svc.with_read_store(|s| {
            s.list_asks(None, true)?
                .into_iter()
                .map(|ask| {
                    let entry = match ask.issue {
                        Some(n) => s.queue_get(&ask.repo, n)?,
                        None => None,
                    };
                    Ok((ask, entry))
                })
                .collect::<Result<Vec<_>>>()
        });
        let mut mirror_asks = Vec::new();
        for (ask, entry) in self.read(NeedSource::Asks, None, read) {
            if ask.kind == MIRROR_ASK_KIND {
                mirror_asks.push(ask);
            } else if !is_paused(self.cfg, &ask.repo) {
                let lane = entry.as_ref().and_then(|e| e.lane.as_deref());
                let lane = lane.and_then(|name| lanes.iter().find(|l| l.name == name));
                let agent = ask.issue.and_then(|_| self.agent(&ask.repo, lane));
                self.list(ask_item(ask, entry.and_then(|e| e.pr_number), agent));
            }
        }
        mirror_asks
    }

    fn lanes(&mut self, lanes: &[LaneInfo], queue: &[QueueEntry]) {
        let progress = self.svc.with_read_store(Store::lane_progress);
        let failed = progress.is_err();
        let progress = self.read(NeedSource::Lanes, None, progress);
        if failed {
            return;
        }
        for lane in lanes.iter().filter(|l| watched(l) && !l.background) {
            let repo = lane_repo(lane);
            let Some(limit) = self.cfg.stuck_lane_limit(repo) else {
                continue;
            };
            match self.lane_state(lane, progress.get(&lane.name), limit) {
                LaneState::Fine => {}
                LaneState::Unknown(detail) => self.missing(NeedSource::Lanes, Some(repo), detail),
                LaneState::Stuck(since) => {
                    let entry = queue.iter().find(|e| e.lane.as_ref() == Some(&lane.name));
                    self.list(NeedItem {
                        id: format!("stuck-lane:{}", lane.name),
                        kind: NeedKind::StuckLane,
                        repo: repo.to_string(),
                        issue: lane.issue.filter(|n| *n > 0),
                        pr: entry.and_then(|e| e.pr_number).or(lane.pr_number),
                        title: entry
                            .and_then(|e| e.title.as_deref())
                            .map_or_else(|| lane.name.clone(), first_line),
                        since,
                        agent: self.agent(repo, Some(lane)),
                    });
                }
            }
        }
    }

    fn lane_state(&self, lane: &LaneInfo, seen: Option<&LaneProgress>, limit: i64) -> LaneState {
        let recent = |at: i64| self.now.saturating_sub(at) < limit;
        let Some(seen) = seen else {
            return if lane.since.is_some_and(recent) {
                LaneState::Fine
            } else {
                LaneState::Unknown(format!("no drive has looked at lane {} yet", lane.name))
            };
        };
        if recent(seen.since) {
            return LaneState::Fine;
        }
        let tail = match self.svc.lane_runner().read_lane(&lane.name, TAIL_LINES) {
            Ok(tail) => tail,
            Err(err) => return LaneState::Unknown(format!("cannot read lane {}: {err:#}", lane.name)),
        };
        let stall = stall_secs(self.cfg, lane_repo(lane));
        if !seen.moved(&fingerprint("", &tail), self.now, stall) {
            LaneState::Stuck(seen.since)
        } else if recent(seen.seen_at) {
            LaneState::Fine
        } else {
            LaneState::Unknown(format!("no drive has looked at lane {} for too long", lane.name))
        }
    }

    fn disk(&mut self, queue: &[QueueEntry]) {
        let blocked = disk_blocked(self.cfg, queue);
        let Some(first) = blocked.iter().map(|e| e.updated_at).min() else {
            return;
        };
        let wait = blocked.iter().find_map(|e| e.waiting.clone());
        if crate::disk::settle(self.cfg, wait, || crate::ops::disk_usage(&self.cfg.work_dir)).is_none() {
            return;
        }
        let since = self.svc.with_read_store(Store::disk_block_since);
        let since = self.read(NeedSource::Queue, None, since).unwrap_or(first);
        self.list(NeedItem {
            id: DISK_ID.into(),
            kind: NeedKind::StuckLane,
            repo: FLEET_SCOPE.into(),
            issue: None,
            pr: None,
            title: "The disk is too full to start lanes".into(),
            since,
            agent: None,
        });
    }

    fn mirrors(&mut self) {
        let cfg = self.cfg;
        for (repo, rcfg) in cfg.repo.iter().filter(|(_, r)| r.provider == ProviderKind::Anvil) {
            for mirror in &rcfg.mirror {
                for branch in resolve_mirror_branches(rcfg, &mirror.branch) {
                    self.mirror(repo, mirror, &branch);
                }
            }
        }
    }

    fn mirror(&mut self, repo: &str, mirror: &MirrorConfig, branch: &str) {
        let streak = self
            .svc
            .with_read_store(|s| s.mirror_failures(repo, &mirror.remote_url, branch));
        let streak = self.read(NeedSource::Mirrors, Some(repo), streak);
        let place = public_remote(&mirror.remote_url);
        let host = place.split('/').next().unwrap_or_default();
        match judge_mirror(&streak) {
            MirrorState::Fine => {}
            MirrorState::Unknown { pushes } => self.missing(
                NeedSource::Mirrors,
                Some(repo),
                format!("{pushes} pushes of `{branch}` to {host} in a row did not succeed, and some may have landed after a timeout"),
            ),
            MirrorState::Failing { since, leak } => {
                let why = if leak { "is refused by the leak scan" } else { "keeps failing" };
                self.list(NeedItem {
                    id: format!("mirror:{repo}:{branch}:{place}"),
                    kind: NeedKind::Mirror,
                    repo: repo.to_string(),
                    issue: None,
                    pr: None,
                    title: format!("Mirror of `{branch}` to {host} {why}"),
                    since,
                    agent: None,
                });
            }
        }
    }

    fn unmatched_mirror_asks(&mut self, asks: Vec<AskRecord>) {
        for ask in asks {
            let listed = |i: &NeedItem| i.kind == NeedKind::Mirror && i.repo == ask.repo;
            if !self.items.iter().any(listed) && !is_paused(self.cfg, &ask.repo) {
                self.list(ask_item(ask, None, None));
            }
        }
    }
}

fn ask_item(ask: AskRecord, pr: Option<u64>, agent: Option<String>) -> NeedItem {
    let title = if ask.kind == crate::mirror_watch::intake::ASK_KIND {
        INTAKE_TITLE.to_string()
    } else {
        first_line(&ask.question)
    };
    NeedItem {
        id: format!("ask:{}", ask.id),
        kind: NeedKind::Ask,
        repo: ask.repo,
        issue: ask.issue,
        pr,
        title,
        since: ask.created_at,
        agent,
    }
}

impl DroverService {
    /// Everything that needs the owner: open asks, stuck lanes and failing mirrors.
    pub fn needs_you(&self) -> Result<NeedsYou> {
        self.needs_you_at(Store::now_ts())
    }

    pub(crate) fn needs_you_at(&self, now: i64) -> Result<NeedsYou> {
        let cfg = self.read_cfg()?;
        let mut answer = Answer {
            svc: self,
            cfg: &cfg,
            now,
            items: Vec::new(),
            unreadable: Vec::new(),
        };
        let lanes = answer.read(NeedSource::Lanes, None, self.list_raw_lanes(None));
        let queue = self.with_read_store(|s| s.queue_list(None, false));
        let queue = answer.read(NeedSource::Queue, None, queue);
        let mirror_asks = answer.asks(&lanes);
        answer.lanes(&lanes, &queue);
        answer.disk(&queue);
        answer.mirrors();
        answer.unmatched_mirror_asks(mirror_asks);
        let Answer { items, unreadable, .. } = answer;
        Ok(NeedsYou {
            ok: items.is_empty() && unreadable.is_empty(),
            items,
            unreadable,
        })
    }

    pub(crate) fn note_progress(&self, cfg: &Config, lanes: Option<&[LaneInfo]>) -> Result<()> {
        self.note_progress_at(cfg, lanes, Store::now_ts())
    }

    pub(crate) fn note_progress_at(&self, cfg: &Config, lanes: Option<&[LaneInfo]>, now: i64) -> Result<()> {
        let queue = self.with_read_store(|s| s.queue_list(None, false))?;
        let blocked = !disk_blocked(cfg, &queue).is_empty();
        self.with_store(|s| s.disk_block_note(blocked, now))?;
        let Some(lanes) = lanes else { return Ok(()) };
        let live: Vec<&LaneInfo> = lanes.iter().filter(|l| watched(l)).collect();
        let tails: Vec<(&LaneInfo, String)> = live
            .iter()
            .filter(|l| cfg.stuck_lane_limit(lane_repo(l)).is_some())
            .filter_map(|l| {
                let tail = self.lane_runner().read_lane(&l.name, TAIL_LINES).ok()?;
                Some((*l, fingerprint("", &tail)))
            })
            .collect();
        let names: Vec<&str> = live.iter().map(|l| l.name.as_str()).collect();
        self.with_store(|s| {
            s.lane_progress_prune(&names)?;
            let seen = s.lane_progress()?;
            for (lane, fp) in &tails {
                let stall = stall_secs(cfg, lane_repo(lane));
                let since = seen
                    .get(&lane.name)
                    .filter(|p| !lane.background && !p.moved(fp, now, stall))
                    .map_or(now, |p| p.since);
                s.lane_progress_save(&lane.name, fp, since, now)?;
            }
            Ok(())
        })
    }
}
