use crate::config::runners::{validate, RunnerConfig, RunnerName};
use crate::config::{Config, RepoConfig};
use crate::model::{QueueEntry, SlotNeed};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

const REMOTE_TIMEOUT_SECS: u64 = 3600;
pub const WORKER_WAIT: &str = "waiting for local check worker";
pub const RUNNER_WAIT: &str = "waiting for a free check runner";
pub const FELL_BACK: &str = "check runner `";
pub const REST_HERE: &str = "remote gates passed, the rest runs on this host";

#[derive(Debug, Clone, Default)]
pub struct Runner {
    pub name: RunnerName,
    pub settings: RunnerConfig,
}

impl Runner {
    pub fn is_local(&self) -> bool {
        self.name == RunnerName::Local
    }

    pub fn limit(&self) -> Option<Duration> {
        let default = (!self.is_local()).then_some(REMOTE_TIMEOUT_SECS);
        self.settings.timeout_secs.or(default).map(Duration::from_secs)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Free,
    Busy,
    Off(&'static str),
}

#[derive(Debug, Clone, Default)]
struct Offer {
    runner: Runner,
    state: State,
}

impl Offer {
    fn refusal(&self, entry: &QueueEntry, need: &Need<'_>, now: i64) -> Option<String> {
        let name = self.runner.name.as_str();
        if let State::Off(reason) = self.state {
            return Some(format!("{name} is {reason}"));
        }
        if !need.plain_gate && !self.runner.is_local() {
            let gate = crate::needs::gatekeeper_check_cmd();
            return Some(format!("{name} needs the plain `{gate}` command"));
        }
        let skips = &entry.workflow.runner_skips;
        skips
            .iter()
            .find(|s| s.runner == self.runner.name && s.head == need.head && s.until > now)
            .map(|s| format!("{name}: {}", s.why))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Offers {
    listed: Vec<Offer>,
    local: Offer,
    held: Option<String>,
}

#[derive(Debug)]
pub enum Pick {
    Run(Runner),
    Busy,
    HeavyFull,
    Nowhere(String),
}

pub struct Need<'a> {
    pub head: &'a str,
    pub plain_gate: bool,
    pub finishing: bool,
    pub heavy_full: bool,
}

impl Offers {
    pub fn new(cfg: &Config, repo: &str, rcfg: &RepoConfig, running: &[RunnerName]) -> Self {
        let offer = |name: RunnerName| {
            let settings = cfg.check_runner.get(&name).cloned().unwrap_or_default();
            let running = running.iter().filter(|r| **r == name).count();
            let state = if name != RunnerName::Local && !settings.enabled {
                State::Off("turned off")
            } else if name != RunnerName::Local && !settings.repos.iter().any(|r| r == repo) {
                State::Off("not allowed for this repo")
            } else if running >= settings.slots() {
                State::Busy
            } else {
                State::Free
            };
            Offer {
                runner: Runner { name, settings },
                state,
            }
        };
        Self {
            listed: rcfg.check_runners.iter().copied().map(offer).collect(),
            local: offer(RunnerName::Local),
            held: None,
        }
    }

    #[must_use]
    pub fn held(mut self, reason: Option<String>) -> Self {
        self.held = reason;
        self
    }

    fn order(&self, finishing: bool) -> &[Offer] {
        if finishing || self.listed.is_empty() {
            std::slice::from_ref(&self.local)
        } else {
            &self.listed
        }
    }

    pub fn local(&self) -> Runner {
        self.local.runner.clone()
    }

    pub fn local_busy(&self) -> bool {
        self.held.is_some() || self.local.state == State::Busy
    }

    pub fn all_busy(&self, finishing: bool) -> bool {
        self.held.is_some() || self.order(finishing).iter().all(|o| o.state == State::Busy)
    }

    pub fn wait_reason(&self, finishing: bool) -> String {
        if let Some(reason) = &self.held {
            return reason.clone();
        }
        let names: Vec<_> = self.order(finishing).iter().map(|o| o.runner.name.as_str()).collect();
        if names == ["local"] {
            WORKER_WAIT.into()
        } else {
            format!("{RUNNER_WAIT} ({})", names.join(", "))
        }
    }

    pub fn slot_need(&self, need: &Need<'_>) -> Option<SlotNeed> {
        self.held.is_none().then(|| SlotNeed {
            head: need.head.into(),
            plain_gate: need.plain_gate,
            finishing: need.finishing,
        })
    }

    pub fn waits_at(&self, entry: &QueueEntry, slot: &SlotNeed, now: i64) -> Option<RunnerName> {
        let need = Need {
            head: &slot.head,
            plain_gate: slot.plain_gate,
            finishing: slot.finishing,
            heavy_full: false,
        };
        let order = self.order(slot.finishing).iter();
        let mut usable = order.filter(|o| o.refusal(entry, &need, now).is_none());
        let first = usable.next()?;
        let full = first.state == State::Busy && usable.all(|o| o.state == State::Busy);
        full.then_some(first.runner.name)
    }

    pub fn pick(&self, entry: &QueueEntry, need: &Need<'_>, now: i64) -> Pick {
        if self.held.is_some() {
            return Pick::Busy;
        }
        let (mut busy, mut heavy, mut why) = (false, false, Vec::new());
        for offer in self.order(need.finishing) {
            let runner = &offer.runner;
            match (offer.refusal(entry, need, now), offer.state) {
                (Some(refusal), _) => why.push(refusal),
                (None, State::Free) if runner.is_local() && need.heavy_full => heavy = true,
                (None, State::Free) => return Pick::Run(runner.clone()),
                (None, _) => busy = true,
            }
        }
        match (heavy, busy) {
            (true, _) => Pick::HeavyFull,
            (_, true) => Pick::Busy,
            _ => Pick::Nowhere(format!("no check runner can take this PR: {}", why.join("; "))),
        }
    }
}

#[derive(Deserialize)]
struct Choices {
    #[serde(default)]
    check_runner: BTreeMap<RunnerName, RunnerConfig>,
    #[serde(default)]
    repo: BTreeMap<String, Choice>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    check_runners: Vec<RunnerName>,
    #[serde(default)]
    paused: bool,
}

#[derive(Debug)]
pub struct Adopted {
    pub config: Config,
    pub runners: Vec<String>,
    pub paused: Vec<String>,
}

pub fn adopt(cfg: &Config, path: &Path) -> Result<Option<Adopted>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))?;
    let found: Choices =
        crate::config::parse_without_values(&raw).context("parsing the pause and check runner settings")?;
    let shared = found.check_runner != cfg.check_runner;
    let choice = |name: &str| found.repo.get(name).map_or_else(Vec::new, |c| c.check_runners.clone());
    let named = |changed: &dyn Fn(&str, &RepoConfig) -> bool| -> Vec<String> {
        let repos = cfg.repo.iter().filter(|(name, r)| changed(name, r));
        repos.map(|(name, _)| name.clone()).collect()
    };
    let runners = named(&|name, r| {
        let new = choice(name);
        new != r.check_runners || (shared && !new.is_empty())
    });
    let paused = named(&|name, r| found.repo.get(name).is_some_and(|c| c.paused != r.paused));
    if !shared && runners.is_empty() && paused.is_empty() {
        return Ok(None);
    }
    let mut config = cfg.clone();
    for (name, r) in &mut config.repo {
        r.check_runners = choice(name);
        r.paused = found.repo.get(name).map_or(r.paused, |c| c.paused);
    }
    config.check_runner = found.check_runner;
    validate(&config)?;
    Ok(Some(Adopted {
        config,
        runners,
        paused,
    }))
}

pub fn digest(body: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(body.trim().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
