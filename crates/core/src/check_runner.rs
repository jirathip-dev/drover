use crate::config::{expand_tilde, Config, RepoConfig};
use crate::drive::checks::Reservation;
use crate::model::QueueEntry;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const MAX_RUNNING: usize = 16;
const REMOTE_TIMEOUT_SECS: u64 = 3600;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunnerName {
    #[default]
    Local,
    Runners,
    Github,
    Azure,
}

impl RunnerName {
    pub(crate) const RUNNABLE: [Self; 2] = [Self::Local, Self::Runners];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Runners => "runners",
            Self::Github => "github",
            Self::Azure => "azure",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MachineTag {
    #[default]
    Linux,
    Macos,
}

impl MachineTag {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerConfig {
    /// Turns a remote runner on (default off). `local` is always on.
    #[serde(default)]
    pub enabled: bool,
    /// Repos whose code the owner lets this remote runner see. Every other repo skips it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<String>,
    /// Checks this runner may run at once, 1 to 16 (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_running: Option<usize>,
    /// Seconds one check may take before its next runner gets it (default: no limit for `local`, else 3600).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// The machine label `runners` picks a machine by: `linux` (default) or `macos`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<MachineTag>,
    /// The `runners` command (default: `runners` on `PATH`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<PathBuf>,
}

impl RunnerConfig {
    pub(crate) fn slots(&self) -> usize {
        self.max_running.unwrap_or(1)
    }

    pub(crate) fn bin(&self) -> PathBuf {
        self.bin.as_deref().map_or_else(|| "runners".into(), expand_tilde)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Runner {
    pub(crate) name: RunnerName,
    pub(crate) settings: RunnerConfig,
}

impl Runner {
    pub(crate) fn is_local(&self) -> bool {
        self.name == RunnerName::Local
    }

    pub(crate) fn limit(&self) -> Option<Duration> {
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

#[derive(Debug, Clone, Default)]
pub(crate) struct Offers {
    listed: Vec<Offer>,
    local: Offer,
    held: Option<String>,
}

#[derive(Debug)]
pub(crate) enum Pick {
    Run(Runner),
    Busy,
    HeavyFull,
    Nowhere(String),
}

pub(crate) struct Need<'a> {
    pub(crate) head: &'a str,
    pub(crate) plain_gate: bool,
    pub(crate) finishing: bool,
    pub(crate) heavy_full: bool,
}

impl Offers {
    pub(crate) fn new(cfg: &Config, repo: &str, rcfg: &RepoConfig, active: &[Reservation]) -> Self {
        let offer = |name: RunnerName| {
            let settings = cfg.check_runner.get(&name).cloned().unwrap_or_default();
            let running = active.iter().filter(|c| c.runner == name).count();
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

    pub(crate) fn held(mut self, reason: Option<String>) -> Self {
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

    pub(crate) fn local(&self) -> Runner {
        self.local.runner.clone()
    }

    pub(crate) fn local_busy(&self) -> bool {
        self.held.is_some() || self.local.state == State::Busy
    }

    pub(crate) fn all_busy(&self, finishing: bool) -> bool {
        self.held.is_some() || self.order(finishing).iter().all(|o| o.state == State::Busy)
    }

    pub(crate) fn wait_reason(&self, finishing: bool) -> String {
        if let Some(reason) = &self.held {
            return reason.clone();
        }
        let names: Vec<_> = self.order(finishing).iter().map(|o| o.runner.name.as_str()).collect();
        if names == ["local"] {
            crate::drive::checks::WORKER_WAIT.into()
        } else {
            format!("waiting for a free check runner ({})", names.join(", "))
        }
    }

    pub(crate) fn pick(&self, entry: &QueueEntry, need: &Need<'_>, now: i64) -> Pick {
        if self.held.is_some() {
            return Pick::Busy;
        }
        let (mut busy, mut heavy, mut why) = (false, false, Vec::new());
        for Offer { runner, state } in self.order(need.finishing) {
            let skipped = entry
                .workflow
                .runner_skips
                .iter()
                .find(|s| s.runner == runner.name && s.head == need.head && s.until > now);
            let name = runner.name.as_str();
            match state {
                State::Off(reason) => why.push(format!("{name} is {reason}")),
                _ if !need.plain_gate && !runner.is_local() => {
                    why.push(format!(
                        "{name} needs the plain `{}` command",
                        crate::needs::gatekeeper_check_cmd()
                    ));
                }
                _ if skipped.is_some() => why.push(format!("{name}: {}", skipped.map_or("", |s| s.why.as_str()))),
                State::Busy => busy = true,
                State::Free if runner.is_local() && need.heavy_full => heavy = true,
                State::Free => return Pick::Run(runner.clone()),
            }
        }
        match (heavy, busy) {
            (true, _) => Pick::HeavyFull,
            (_, true) => Pick::Busy,
            _ => Pick::Nowhere(format!("no check runner can take this PR: {}", why.join("; "))),
        }
    }
}

pub(crate) fn validate(cfg: &Config) -> Result<()> {
    let listed = cfg.repo.iter().flat_map(|(repo, r)| {
        r.check_runners
            .iter()
            .map(move |n| (format!("repo.{repo}.check_runners"), *n))
    });
    let named = cfg.check_runner.keys().map(|n| ("check_runner".to_string(), *n));
    for (at, name) in listed.chain(named) {
        ensure!(
            RunnerName::RUNNABLE.contains(&name),
            "{at}: `{}` cannot run PR checks yet, use `local` or `runners`",
            name.as_str()
        );
    }
    for (repo, r) in &cfg.repo {
        let mut seen = r.check_runners.clone();
        seen.sort_unstable();
        seen.dedup();
        ensure!(
            seen.len() == r.check_runners.len(),
            "repo.{repo}.check_runners names a runner twice"
        );
    }
    for (name, runner) in &cfg.check_runner {
        let at = format!("check_runner.{}", name.as_str());
        ensure!(
            (1..=MAX_RUNNING).contains(&runner.slots()),
            "{at}: max_running must be 1 to {MAX_RUNNING}"
        );
        ensure!(
            runner.timeout_secs != Some(0),
            "{at}: timeout_secs must be greater than 0"
        );
    }
    Ok(())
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
pub(crate) struct Adopted {
    pub(crate) config: Config,
    pub(crate) runners: Vec<String>,
    pub(crate) paused: Vec<String>,
}

pub(crate) fn adopt(cfg: &Config, path: &Path) -> Result<Option<Adopted>> {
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
