use super::{expand_tilde, Config};
use crate::model::{Place, RunsOn};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MAX_RUNNING: usize = 16;
const HOST_LABEL: &str = "Host";
const MAX_LABEL: usize = 40;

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
    pub const RUNNABLE: [Self; 2] = [Self::Local, Self::Runners];

    pub fn as_str(self) -> &'static str {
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
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerConfig {
    /// The machine's name in apps and status (default: `Host` for `local`, else the runner's name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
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
    pub fn slots(&self) -> usize {
        self.max_running.unwrap_or(1)
    }

    pub fn bin(&self) -> PathBuf {
        self.bin.as_deref().map_or_else(|| "runners".into(), expand_tilde)
    }
}

impl Config {
    pub fn machine(&self, runner: RunnerName) -> RunsOn {
        let (place, name) = match runner {
            RunnerName::Local => (Place::Host, HOST_LABEL),
            other => (Place::Cloud, other.as_str()),
        };
        let label = self.check_runner.get(&runner).and_then(|r| r.label.as_deref());
        RunsOn {
            place,
            name: label.unwrap_or(name).trim().into(),
        }
    }
}

pub(super) fn valid_label(at: &str, label: &str) -> Result<()> {
    let fits = (1..=MAX_LABEL).contains(&label.trim().chars().count()) && !label.contains(char::is_control);
    ensure!(fits, "{at}: label must be one line of 1 to {MAX_LABEL} characters");
    Ok(())
}

pub fn validate(cfg: &Config) -> Result<()> {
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
        runner
            .label
            .as_deref()
            .map_or(Ok(()), |label| valid_label(&at, label))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{validate, RunnerName};
    use crate::config::Config;
    use crate::model::Place;
    use anyhow::Result;

    #[test]
    fn a_label_names_the_machine_and_a_blank_or_long_one_is_refused() -> Result<()> {
        let labelled = |label: &str| -> Result<Config> {
            Ok(toml::from_str(&format!(
                "[check_runner.runners]\nlabel = {label:?}\n[cloud]\nlabel = {label:?}\n"
            ))?)
        };
        let cfg = labelled(" Nimbus ")?;
        validate(&cfg)?;
        crate::config::cloud::validate(&cfg)?;
        let [host, cloud] = [RunnerName::Local, RunnerName::Runners].map(|n| cfg.machine(n));
        assert_eq!((host.place, host.name.as_str()), (Place::Host, "Host"));
        assert_eq!((cloud.place, cloud.name.as_str()), (Place::Cloud, "Nimbus"));
        for bad in ["", "  ", "two\nlines", &"x".repeat(41)] {
            let cfg = labelled(bad)?;
            assert!(
                validate(&cfg).is_err() && crate::config::cloud::validate(&cfg).is_err(),
                "{bad:?}"
            );
        }
        Ok(())
    }
}
