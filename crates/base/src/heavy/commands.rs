use crate::config::{runners::RunnerName, Config};
use crate::lockfile::{lock_within, LockGuard};
use crate::model::{Place, RunsOn};
use anyhow::{anyhow, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, TryLockError};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod holder;
mod launch;
mod shells;
#[cfg(test)]
mod tests;
mod turns;

pub use launch::{run, run_shim, wraps_tools, Call};
pub use turns::{share_turns, TakenBack, Turns, CHECK, TURN_WAIT};

pub const WAIT: &str = "waiting for heavy command capacity";
/// Starts what a wrapper prints when the heavy command did not run or its result is lost.
pub const NO_RESULT: &str = "drover: infrastructure error, not a result of the command";
const PRIORITY_BURST: u8 = 2;

#[derive(Clone, Debug)]
pub struct Pool {
    root: PathBuf,
    limit: usize,
    config: Option<PathBuf>,
    repo: String,
    host: RunsOn,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub repo: String,
    pub issue: Option<u64>,
    pub role: String,
    pub tool: String,
    pub pid: u32,
    pub queued_at: i64,
    pub started_at: Option<i64>,
    pub wait_secs: i64,
    /// The machine the command runs on or waits for.
    #[serde(default)]
    pub runs_on: RunsOn,
    /// Why a command that may run on another machine runs on this host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fell_back: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Queue {
    burst: u8,
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    slot: usize,
    nonce: String,
    command: Command,
}

impl Command {
    fn priority(&self) -> bool {
        matches!(self.role.as_str(), "check" | "fix")
    }

    /// Whether the command holds one of this host's slots. One on another machine never does.
    pub fn holds_slot(&self) -> bool {
        self.started_at.is_some() && self.runs_on.place == Place::Host
    }
}

impl Queue {
    fn next(&self, limit: usize) -> Option<usize> {
        if self.entries.iter().filter(|e| e.command.holds_slot()).count() >= limit {
            return None;
        }
        let mut pending = self.entries.iter().filter(|e| e.command.started_at.is_none());
        let want_priority = self.burst < PRIORITY_BURST;
        pending
            .clone()
            .find(|e| e.command.priority() == want_priority)
            .or_else(|| pending.next())
            .map(|e| e.slot)
    }

    fn admit(&mut self, slot: usize, limit: usize, now: i64) -> bool {
        if self.next(limit) != Some(slot) {
            return false;
        }
        let Some(entry) = self.entries.iter_mut().find(|e| e.slot == slot) else {
            return false;
        };
        entry.command.started_at = Some(now);
        self.burst = if entry.command.priority() {
            self.burst.saturating_add(1).min(PRIORITY_BURST)
        } else {
            0
        };
        true
    }

    fn snapshot(&self, now: i64) -> Vec<Command> {
        self.entries
            .iter()
            .map(|e| {
                let mut command = e.command.clone();
                command.wait_secs = command
                    .started_at
                    .unwrap_or(now)
                    .saturating_sub(command.queued_at)
                    .max(0);
                command
            })
            .collect()
    }
}

pub struct Permit {
    lease: File,
    holder: PathBuf,
    nonce: String,
    slot: usize,
}

fn open_lock(path: &Path) -> Result<File> {
    Ok(File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

fn nonce() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(u128::from_ne_bytes(bytes).to_string())
}

impl Pool {
    fn slot(&self, n: usize) -> PathBuf {
        self.root.join(format!("lease-{n}.lock"))
    }

    fn live(&self, entry: &Entry) -> Result<bool> {
        let file = File::open(self.slot(entry.slot)).context("checking heavy lease")?;
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => Ok(true),
            Ok(()) => {
                drop(LockGuard::new(file));
                Ok(self.leader(&entry.nonce).map_or(true, |leader| leader.is_some()))
            }
            Err(TryLockError::Error(err)) => Err(err.into()),
        }
    }

    fn read_queue(&self) -> Result<Queue> {
        let file = self.root.join("queue.json");
        if !file.try_exists()? {
            return Ok(Queue::default());
        }
        let mut q: Queue = serde_json::from_reader(File::open(file)?)?;
        let entries = std::mem::take(&mut q.entries);
        for entry in entries {
            if self.live(&entry)? {
                q.entries.push(entry);
            } else {
                self.forget(&entry);
            }
        }
        if q.entries.is_empty() {
            q.burst = 0;
        }
        Ok(q)
    }

    fn try_locked<T>(&self, update: impl FnOnce(&mut Queue) -> Result<(T, bool)>) -> Result<Option<T>> {
        fs::create_dir_all(&self.root)?;
        let lock = open_lock(&self.root.join("admission.lock"))?;
        if !lock_within(&lock, Duration::from_millis(500))? {
            return Ok(None);
        }
        let _guard = LockGuard::new(lock);
        let mut queue = self.read_queue()?;
        let (result, changed) = update(&mut queue)?;
        if changed {
            let tmp = self.root.join("queue.next");
            fs::write(&tmp, serde_json::to_vec(&queue)?)?;
            fs::rename(tmp, self.root.join("queue.json"))?;
        }
        Ok(Some(result))
    }

    fn locked<T>(&self, update: impl FnOnce(&mut Queue) -> Result<(T, bool)>) -> Result<T> {
        self.try_locked(update)?.context("heavy admission lock busy")
    }

    fn permit(&self, slot: usize, nonce: String) -> Result<Permit> {
        let lease = open_lock(&self.slot(slot))?;
        lease.try_lock().map_err(|e| anyhow!("reserving heavy command: {e}"))?;
        Ok(Permit {
            lease,
            holder: self.holder(&nonce),
            nonce,
            slot,
        })
    }

    fn enter(&self, q: &mut Queue, command: Command) -> Result<Permit> {
        let slot = (0..=q.entries.len())
            .find(|n| q.entries.iter().all(|e| e.slot != *n))
            .context("no heavy lease identifier")?;
        let permit = self.permit(slot, nonce()?)?;
        q.entries.push(Entry {
            slot,
            nonce: permit.nonce.clone(),
            command,
        });
        Ok(permit)
    }

    fn register(&self, command: Command) -> Result<Permit> {
        self.locked(|q| Ok((self.enter(q, command)?, true)))
    }

    fn command(&self, role: &str, issue: Option<u64>, tool: &str) -> Command {
        Command {
            repo: self.repo.clone(),
            issue,
            role: role.to_owned(),
            tool: tool.to_owned(),
            pid: std::process::id(),
            queued_at: crate::schedule::now_ts(),
            started_at: None,
            wait_secs: 0,
            runs_on: self.host.clone(),
            fell_back: None,
        }
    }

    fn current_limit(&self) -> Result<usize> {
        let Some(path) = &self.config else {
            return Ok(self.limit);
        };
        let cfg = Config::load(path)?;
        ensure!(
            cfg.heavy_commands && cfg.state_db.with_extension("heavy") == self.root,
            "heavy command configuration changed, restart the lane"
        );
        let repo = cfg.repo(&self.repo)?;
        ensure!(repo.heavy && !repo.paused, "heavy repository paused or reconfigured");
        Ok(cfg.heavy_cap())
    }

    fn acquire(&self, command: Command, timeout: Duration) -> Result<Option<Permit>> {
        self.acquire_while(command, timeout, &|| self.current_limit())
    }

    fn acquire_while(
        &self,
        command: Command,
        timeout: Duration,
        limit: &dyn Fn() -> Result<usize>,
    ) -> Result<Option<Permit>> {
        let permit = self.register(command)?;
        let ready = crate::lockfile::wait_within(timeout, || -> Result<Option<bool>> {
            let limit = limit()?;
            if limit == 0 {
                return Ok(Some(false));
            }
            let admitted = self.try_locked(|q| {
                let ready = q.admit(permit.slot, limit, crate::schedule::now_ts());
                Ok((ready.then_some(true), ready))
            })?;
            Ok(admitted.flatten())
        })?;
        Ok((ready == Some(true)).then_some(permit))
    }

    pub fn check(&self, issue: u64, timeout: Duration) -> Result<Option<Permit>> {
        self.acquire(self.command("check", Some(issue), "checks"), timeout)
    }

    pub fn rebuild(&self) -> Result<Option<Permit>> {
        self.acquire(self.command("check", None, "resolve_cmd"), Duration::ZERO)
    }

    pub fn job(&self, label: &str) -> Result<Permit> {
        self.acquire(self.command("job", None, label), Duration::from_secs(30))?
            .context(WAIT)
    }

    fn snapshot(&self) -> Result<Vec<Command>> {
        self.locked(|queue| Ok((queue.snapshot(crate::schedule::now_ts()), false)))
    }
}

pub const LEASE_FD: u8 = 8;

pub fn leased_shell(script: &str, lease: Option<&File>) -> Result<(std::process::Stdio, String)> {
    Ok(match lease {
        Some(file) => (
            file.try_clone().context("sharing heavy command lease")?.into(),
            format!("exec {LEASE_FD}<&0 0</dev/null\n{script}"),
        ),
        None => (std::process::Stdio::null(), script.to_owned()),
    })
}

fn apply(cfg: &mut Config, check: fn(&Config) -> Vec<String>) {
    if cfg.command_mode() {
        cfg.heavy_bypass = check(cfg);
        configure(cfg, None);
    }
}

/// Check now that every lane shell finds the wrappers, and fall back to lane limits when one does not.
pub fn enforce(cfg: &mut Config) {
    apply(cfg, shells::bypasses);
}

pub fn enforce_recent(cfg: &mut Config) {
    apply(cfg, shells::recent_bypasses);
}

pub use shells::{bypasses, remember_report, reported};

pub fn configure(cfg: &mut Config, path: Option<&Path>) {
    let limit = cfg.heavy_cap();
    let command_mode = cfg.command_mode();
    let host = cfg.machine(RunnerName::Local);
    for (name, repo) in &mut cfg.repo {
        repo.command_pool = (command_mode && repo.heavy).then(|| Pool {
            root: cfg.state_db.with_extension("heavy"),
            config: path
                .map(Path::to_path_buf)
                .or_else(|| repo.command_pool.as_ref()?.config.clone()),
            repo: name.clone(),
            host: host.clone(),
            limit,
        });
    }
}

pub fn status(cfg: &Config) -> Result<Vec<Command>> {
    match cfg.repo.values().find_map(|r| r.command_pool.as_ref()) {
        Some(pool) => pool.snapshot(),
        None => Ok(Vec::new()),
    }
}
