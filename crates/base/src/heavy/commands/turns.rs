use super::{Command, Permit, Pool};
use crate::config::runners::{slots_here, RunnerConfig, RunnerName};
use crate::config::Config;
use crate::process::running::{leader, RECORD};
use crate::process::{go_on, run_attached, Stopped};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::IsTerminal;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const TURN_WAIT: &str = "waiting until another full check on this host ends";
pub const CHECK: &str = "check";
const TOOL: &str = "full check";
const BY_SIGNAL: i32 = 128;
const ENDED_BY_TERM: i32 = 143;

/// The turns of the full checks on this host. The lanes and official checks of every repo share them.
#[derive(Clone, Debug)]
pub struct Turns {
    pool: Pool,
    config: PathBuf,
    limit: Arc<AtomicUsize>,
}

/// The turn of a check that an earlier Drover started. `within` is false if it runs beyond the limit, and then nothing more may start in it.
pub struct TakenBack {
    pub permit: Permit,
    pub within: bool,
}

struct InTurn {
    command: Command,
    group: Option<i32>,
}

/// Gives each repo of `cfg` the turns of this host: as many at once as `[check_runner.local]` runs checks. A relative `state_db` names no one place, so it gives none.
pub fn share_turns(cfg: &mut Config, config: &Path) {
    if !cfg.state_db.is_absolute() {
        return;
    }
    let host = cfg.machine(RunnerName::Local);
    let slots = cfg.check_runner.get(&RunnerName::Local).map_or(1, RunnerConfig::slots);
    let limit = Arc::new(AtomicUsize::new(slots));
    for (name, repo) in &mut cfg.repo {
        repo.rounds.turns = Some(Turns {
            pool: Pool {
                root: cfg.state_db.with_extension("full-checks"),
                limit: slots,
                config: None,
                repo: name.clone(),
                host: host.clone(),
            },
            config: config.to_path_buf(),
            limit: Arc::clone(&limit),
        });
    }
}

fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/');
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn who(InTurn { command, group }: &InTurn) -> String {
    let issue = command.issue.map_or_default(|n| format!("#{n}"));
    let official = command.role == CHECK;
    let lane = if official { "" } else { " lane" };
    let (role, repo, pid) = (&command.role, &command.repo, command.pid);
    let process = match group {
        Some(group) => format!("process group {group}"),
        None if official => "between two steps of Drover".into(),
        None => format!("process {pid}"),
    };
    format!("{role}{lane} of {repo}{issue}, {process}")
}

fn told(running: &[InTurn]) -> String {
    let names: Vec<_> = running.iter().map(who).collect();
    format!("{TURN_WAIT} ({})", names.join("; "))
}

impl Turns {
    /// Waits for a turn, in order. The turn ends when the permit is dropped. `None` when `timeout` passed first, and an error of `go_on` ends the wait.
    pub fn wait(
        &self,
        role: &str,
        issue: Option<u64>,
        timeout: Duration,
        go_on: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Permit>> {
        let command = self.pool.command(role, issue, TOOL);
        self.pool.acquire_while(command, timeout, &|| {
            go_on()?;
            Ok(self.limit())
        })
    }

    fn limit(&self) -> usize {
        if let Ok(slots) = slots_here(&self.config) {
            self.limit.store(slots, Ordering::Relaxed);
        }
        self.limit.load(Ordering::Relaxed)
    }

    /// Gives a check of `issue` that goes on since an earlier Drover its turn back. `record` names its first process. A check without a turn gets one at once, also beyond the limit, because it runs already. `None` if it has ended.
    pub fn take_back(&self, issue: u64, record: &str) -> Result<Option<TakenBack>> {
        if leader(record)?.is_none() {
            return Ok(None);
        }
        let limit = self.limit();
        let command = self.pool.command(CHECK, Some(issue), TOOL);
        self.pool.locked(|q| {
            let holds = |nonce: &str| {
                self.pool
                    .record(nonce)
                    .is_ok_and(|found| found.as_deref() == Some(record))
            };
            if let Some(entry) = q.entries.iter_mut().find(|e| holds(&e.nonce)) {
                let permit = self.pool.permit(entry.slot, entry.nonce.clone())?;
                entry.command.pid = command.pid;
                return Ok((Some(TakenBack { permit, within: true }), true));
            }
            let within = q.entries.iter().filter(|e| e.command.holds_slot()).count() < limit;
            let started_at = Some(command.queued_at);
            let permit = self.pool.enter(q, Command { started_at, ..command })?;
            std::fs::write(&permit.holder, record)?;
            Ok((Some(TakenBack { permit, within }), true))
        })
    }

    fn split(&self) -> Result<(Vec<InTurn>, Vec<InTurn>)> {
        let all = self.pool.locked(|q| Ok((std::mem::take(&mut q.entries), false)))?;
        let all = all.into_iter().map(|e| InTurn {
            group: self.pool.leader(&e.nonce).unwrap_or_default(),
            command: e.command,
        });
        Ok(all.partition(|t| t.command.started_at.is_some()))
    }

    /// What the official check of `issue` waits for, if it waits for its turn.
    pub fn holds_up(&self, issue: u64) -> Option<String> {
        let (running, waiting) = self.split().ok()?;
        let mine =
            |InTurn { command: c, .. }: &InTurn| c.role == CHECK && c.repo == self.pool.repo && c.issue == Some(issue);
        waiting.iter().any(mine).then(|| told(&running))
    }

    /// What a lane writes before a full check, so that it waits for its turn.
    pub fn lane_prefix(&self, role: &str, issue: u64) -> String {
        let config = if self.config == Config::default_path() {
            String::new()
        } else {
            format!(" --config {}", quoted(&self.config.to_string_lossy()))
        };
        let repo = quoted(&self.pool.repo);
        format!("drover{config} full-check --repo {repo} --issue {issue} --role {role} --")
    }

    /// Runs `command` in its turn and returns its exit code. What `command` leaves in its process group ends with it, and then the turn ends. `say` gets what to tell whoever waits for it.
    pub fn run(
        &self,
        role: &str,
        issue: Option<u64>,
        command: &[OsString],
        stopped: &dyn Fn() -> bool,
        say: &dyn Fn(&str),
    ) -> Result<i32> {
        ensure!(!command.is_empty(), "command required after --");
        let (running, _) = self.split()?;
        if running.len() >= self.limit() {
            say(&format!("{}. The command starts by itself after that.", told(&running)));
        }
        let turn = match self.wait(role, issue, Duration::MAX, &|| go_on(Some(stopped))) {
            Err(err) if err.is::<Stopped>() => return Ok(ENDED_BY_TERM),
            turn => turn?.context(TURN_WAIT)?,
        };
        say("It is this command's turn: the full check starts.");
        let mut env = BTreeMap::new();
        turn.mark_turn(&mut env);
        let mut sh = std::process::Command::new("sh");
        sh.args(["-c", &format!("{RECORD}exec \"$@\""), "sh"])
            .args(command)
            .envs(env);
        if std::io::stdin().is_terminal() {
            sh.stdin(Stdio::null());
        }
        let ended = match run_attached(&mut sh, stopped) {
            Err(err) if err.is::<Stopped>() => return Ok(ENDED_BY_TERM),
            ended => ended.context("running the full check")?,
        };
        drop(turn);
        let signal = ended.signal().map(|n| BY_SIGNAL.saturating_add(n));
        Ok(ended.code().or(signal).unwrap_or(1))
    }
}

#[cfg(test)]
mod tests;
