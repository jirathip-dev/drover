use crate::adapter::stays_here;
use crate::config::runners::{validate, RunnerConfig, RunnerName};
use crate::config::{Config, RepoConfig};
use crate::model::{QueueEntry, RunnerSkip, SlotNeed};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

const REMOTE_TIMEOUT_SECS: u64 = 3600;
const HERE_SECS: i64 = 86_400;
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
            .find(|s| !s.here && s.holds(self.runner.name, need.head, now))
            .map(|s| format!("{name}: {}", s.why))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Offers {
    repo: String,
    listed: Vec<Offer>,
    local: Offer,
    held: Option<String>,
}

#[derive(Debug)]
pub enum Pick {
    Run(Runner),
    HeavyFull,
    Busy,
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
            repo: repo.into(),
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

    fn all(&self, finishing: bool) -> &[Offer] {
        if finishing || self.listed.is_empty() {
            std::slice::from_ref(&self.local)
        } else {
            &self.listed
        }
    }

    fn may_stay(&self) -> bool {
        self.listed.iter().any(|o| o.runner.is_local())
    }

    fn keeps_here(&self, skip: &RunnerSkip, head: &str, now: i64) -> bool {
        let asked = |o: &Offer| !matches!(o.state, State::Off(_)) && skip.holds(o.runner.name, head, now);
        skip.here && self.may_stay() && self.listed.iter().any(asked)
    }

    /// Drops each choice for this host that no longer counts, for `head` or else for its own commit, and says if there was one.
    pub fn drop_ended_choices(&self, skips: &mut Vec<RunnerSkip>, head: Option<&str>, now: i64) -> bool {
        let before = skips.len();
        skips.retain(|s| !s.here || self.keeps_here(s, head.unwrap_or(&s.head), now));
        skips.len() != before
    }

    fn order(&self, skips: &[RunnerSkip], need: &Need<'_>, now: i64) -> &[Offer] {
        self.all(need.finishing || skips.iter().any(|s| self.keeps_here(s, need.head, now)))
    }

    fn usable<'a>(&'a self, entry: &'a QueueEntry, need: &'a Need<'_>, now: i64) -> impl Iterator<Item = &'a Offer> {
        let order = self.order(&entry.workflow.runner_skips, need, now).iter();
        order.filter(move |o| o.refusal(entry, need, now).is_none())
    }

    fn first_of_full(&self, entry: &QueueEntry, need: &Need<'_>, now: i64) -> Option<RunnerName> {
        let mut usable = self.usable(entry, need, now);
        let first = usable.next()?;
        let full = first.state == State::Busy && usable.all(|o| o.state == State::Busy);
        full.then_some(first.runner.name)
    }

    pub fn local(&self) -> Runner {
        self.local.runner.clone()
    }

    pub fn local_busy(&self) -> bool {
        self.held.is_some() || self.local.state == State::Busy
    }

    /// Whether the check has to wait for a slot: some runner may take it, and each of those is busy.
    pub fn all_busy(&self, entry: &QueueEntry, need: &Need<'_>, now: i64) -> bool {
        self.held.is_some() || self.first_of_full(entry, need, now).is_some()
    }

    pub fn local_wait(&self) -> String {
        self.held.clone().unwrap_or_else(|| WORKER_WAIT.into())
    }

    pub fn wait_reason(&self, entry: &QueueEntry, need: &Need<'_>, now: i64) -> String {
        let usable = self.usable(entry, need, now);
        let names: Vec<_> = usable.map(|o| o.runner.name.as_str()).collect();
        if self.held.is_some() || names == ["local"] {
            self.local_wait()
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
        self.first_of_full(entry, &need, now)
    }

    /// The first runner in the list that can take this check now. An own runner is asked first if the check in `repo`'s checkout belongs there. If not, only this host may take it.
    pub fn pick(&self, entry: &mut QueueEntry, need: &Need<'_>, repo: (&RepoConfig, &Path), now: i64) -> Pick {
        if self.held.is_some() {
            return Pick::Busy;
        }
        self.drop_ended_choices(&mut entry.workflow.runner_skips, Some(need.head), now);
        let (mut busy, mut heavy, mut why) = (false, false, Vec::new());
        for offer in self.order(&entry.workflow.runner_skips, need, now) {
            let runner = &offer.runner;
            match (offer.refusal(entry, need, now), offer.state) {
                (Some(refusal), _) => why.push(refusal),
                (None, State::Free) if runner.is_local() && need.heavy_full => heavy = true,
                (None, State::Free) => {
                    let Some(why) = self.may_stay().then(|| stays_here(runner, &self.repo, repo)).flatten() else {
                        return Pick::Run(runner.clone());
                    };
                    let skip = RunnerSkip::new(runner.name, need.head, now.saturating_add(HERE_SECS), why);
                    skip.kept_here().note(&mut entry.workflow.runner_skips, now);
                    return self.pick(entry, need, repo, now);
                }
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
    crate::config::lane_names::validate(found.repo.keys())?;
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

#[cfg(test)]
mod tests;
