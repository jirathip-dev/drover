use super::{parse_builtin_scanner, run_builtin_scanner};
use crate::config::RepoConfig;
use crate::process::running::{Running, RECORD};
use crate::process::{is_timeout, last_words, login_shell, Ends, Stop, LOGIN};
use crate::ratchet::bugs::{format_fixed_bugs_list, FIXED_BUGS_ENV};
use crate::ratchet::measure::Runner;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

const KEPT_STDERR: usize = 64 * 1024;
const SAID: Ends = Ends {
    lines: 45,
    chars: 3_500,
};
const PLAIN_VALUE: usize = 4;

/// Runs a measure command the way the repo's check runs: in a login shell, with the check's `PATH` and the repo's environment.
#[derive(Default)]
pub struct ShellRunner {
    cfg: RepoConfig,
    fixed_bugs: Option<BTreeSet<u64>>,
    lease: Option<std::fs::File>,
    pub(in crate::ratchet) stop: Option<Stop>,
}

impl ShellRunner {
    #[must_use]
    pub fn for_repo(mut self, cfg: &RepoConfig) -> Self {
        self.cfg.clone_from(cfg);
        self
    }

    pub(crate) fn with_fixed_bugs(mut self, fixed_bugs: BTreeSet<u64>) -> Self {
        self.fixed_bugs = Some(fixed_bugs);
        self
    }

    pub(super) fn fixed_bugs(&self) -> Option<&BTreeSet<u64>> {
        self.fixed_bugs.as_ref()
    }

    #[must_use]
    pub fn leased(mut self, lease: Option<std::fs::File>) -> Self {
        self.lease = lease;
        self
    }

    pub(super) fn hold(&mut self, lease: std::fs::File) {
        self.lease = Some(lease);
    }

    pub fn exec_within(&self, cwd: &Path, cmd: &str, budget: Duration) -> Result<String> {
        crate::process::go_on(self.stop.as_deref())?;
        let env = self.cfg.lane_env()?;
        let shown = self.mask(cmd);
        if let Some(scanner) = parse_builtin_scanner(cwd, cmd) {
            let bugs = self.fixed_bugs.clone();
            let scan = move || run_builtin_scanner(scanner, bugs.as_ref());
            let ran = crate::process::call_until(budget, self.stop.as_deref(), scan);
            return ran.map_err(|e| past_budget(e, &shown, budget));
        }
        let outer = format!("{RECORD}{LOGIN}");
        let (stdin, outer) = crate::heavy::commands::leased_shell(&outer, self.lease.as_ref())?;
        let running = Running::begin(cwd)?;
        let mut command = login_shell(&outer, cmd, &env);
        command.current_dir(cwd).envs(running.record());
        if let Some(bugs) = &self.fixed_bugs {
            command.env(FIXED_BUGS_ENV, format_fixed_bugs_list(bugs));
        }
        let stop = self.stop.as_deref();
        let ran = crate::process::run_group_stdout_until(&mut command, budget, stdin, KEPT_STDERR, stop);
        let out = ran.map_err(|e| {
            if is_timeout(&e) {
                past_budget(e, &shown, budget)
            } else {
                e.context(format!("running measure `{shown}` in {}", cwd.display()))
            }
        })?;
        running.started(&out)?;
        if !out.status.success() {
            let said = last_words(&out, SAID, |text| self.mask(text));
            let said = if said.is_empty() { said } else { format!(":\n{said}") };
            bail!("measure `{shown}` failed ({}){said}", out.status);
        }
        String::from_utf8(out.stdout).with_context(|| format!("measure `{shown}`: its output is not UTF-8"))
    }
}

fn past_budget(e: anyhow::Error, cmd: &str, budget: Duration) -> anyhow::Error {
    if is_timeout(&e) {
        anyhow!("measure `{cmd}` ran past its budget of {}s", budget.as_secs())
    } else {
        e
    }
}

impl Runner for ShellRunner {
    fn run(&self, cwd: &Path, cmd: &str, budget_secs: u64) -> Result<String> {
        self.exec_within(cwd, cmd, Duration::from_secs(budget_secs.max(1)))
    }

    fn mask(&self, text: &str) -> String {
        let Ok(env) = self.cfg.lane_env() else {
            return self.cfg.scrub(text);
        };
        let mut words = Vec::new();
        for (name, value) in env.iter().filter(|(_, value)| !value.trim().is_empty()) {
            let lines = value.lines().chain([value.as_str()]).map(|line| line.trim().to_owned());
            let (long, short): (Vec<_>, Vec<_>) = lines.partition(|line| line.chars().count() >= PLAIN_VALUE);
            words.extend(long);
            words.extend((!short.is_empty()).then(|| format!("{name}={value}")));
        }
        self.cfg.scrub_with(text, &words)
    }
}

#[cfg(test)]
mod tests;
