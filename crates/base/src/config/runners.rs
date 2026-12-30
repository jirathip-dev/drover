use super::{expand_tilde, Config};
use crate::model::{Place, RunsOn};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const MAX_RUNNING: usize = 16;
const HOST_LABEL: &str = "Host";
const MAX_LABEL: usize = 40;
const MAX_NAME: usize = 24;

/// Where a PR check runs: this host, a machine of the `runners` tool, or the adapter of a `[check_runner.<name>]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum RunnerName {
    #[default]
    Local,
    Runners,
    Named(Name),
}

/// The name an owner gave to a check runner, padded with zeros.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Name([u8; MAX_NAME]);

impl RunnerName {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Local => "local",
            Self::Runners => "runners",
            Self::Named(Name(text)) => {
                let name = text.split(|b| *b == 0).next().unwrap_or_default();
                std::str::from_utf8(name).unwrap_or_default()
            }
        }
    }

    pub fn is_named(&self) -> bool {
        matches!(self, Self::Named(_))
    }
}

impl TryFrom<String> for RunnerName {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        let mut text = [0; MAX_NAME];
        match name.as_str() {
            "local" => return Ok(Self::Local),
            "runners" => return Ok(Self::Runners),
            other => {
                let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
                let fits = other.len() <= MAX_NAME && other.starts_with(|c: char| c.is_ascii_lowercase());
                if !fits || !other.bytes().all(plain) {
                    return Err(format!(
                        "`{other}` cannot name a check runner: use up to {MAX_NAME} of a-z, 0-9 and -, a letter first"
                    ));
                }
                text.iter_mut().zip(other.bytes()).for_each(|(to, b)| *to = b);
            }
        }
        Ok(Self::Named(Name(text)))
    }
}

impl From<RunnerName> for String {
    fn from(name: RunnerName) -> Self {
        name.as_str().into()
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
    /// The full path of a named runner's adapter program, or the `runners` command (default: `runners` on `PATH`).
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

    fn is_fixed(&self, named: bool) -> bool {
        let bin = self.bin();
        bin.is_absolute() || !(named || bin.to_string_lossy().contains('/'))
    }
}

impl Config {
    pub fn machine(&self, runner: RunnerName) -> RunsOn {
        let (place, name) = match &runner {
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

fn blank(path: &Path) -> bool {
    path.to_string_lossy().trim().is_empty()
}

#[derive(Deserialize)]
struct Slots {
    #[serde(default)]
    check_runner: BTreeMap<RunnerName, RunnerConfig>,
}

pub(crate) fn slots_here(path: &Path) -> Result<usize> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))?;
    let found: Slots = super::parse_without_values(&raw).context("parsing the check runner settings")?;
    let slots = found
        .check_runner
        .get(&RunnerName::Local)
        .map_or(1, RunnerConfig::slots);
    ensure!(
        (1..=MAX_RUNNING).contains(&slots),
        "max_running must be 1 to {MAX_RUNNING}"
    );
    Ok(slots)
}

pub fn validate(cfg: &Config) -> Result<()> {
    for (repo, r) in &cfg.repo {
        for name in r.check_runners.iter().filter(|n| n.is_named()) {
            ensure!(
                cfg.check_runner.contains_key(name),
                "repo.{repo}.check_runners: there is no [check_runner.{}]",
                name.as_str()
            );
        }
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
            !runner.bin.as_deref().is_some_and(blank),
            "{at}: bin must be the path of a program, not blank"
        );
        ensure!(
            !name.is_named() || (runner.bin.is_some() && runner.tag.is_none()),
            "{at}: a runner of your own needs `bin`, the program that runs a check there, and takes no `tag`"
        );
        ensure!(
            runner.is_fixed(name.is_named()),
            "{at}: bin must be a full path or start with `~/`, because a check runs in another folder"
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
