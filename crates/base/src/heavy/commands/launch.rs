use super::{shells, Permit, Pool, NO_RESULT, WAIT};
use crate::config::{runners::RunnerName, Config, RepoConfig};
use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::{
    fs::{symlink, PermissionsExt},
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(super) const TOOLS: &[&str] = &[
    "cargo",
    "cargo-nextest",
    "cargo-clippy",
    "rustc",
    "swift",
    "xcodebuild",
    "gatekeeper",
    "xcrun",
    "pnpm",
    "npm",
    "yarn",
    "bun",
    "vitest",
    "tsc",
];
const CONFIG: &str = "DROVER_HEAVY_CONFIG";
pub(super) const REPO: &str = "DROVER_HEAVY_REPO";
const ROLE: &str = "DROVER_HEAVY_ROLE";
const ISSUE: &str = "DROVER_HEAVY_ISSUE";
pub(super) const LEASE: &str = "DROVER_HEAVY_LEASE";
pub(super) const BIN: &str = "DROVER_HEAVY_BIN";
const HAND_BACK: &str = "DROVER_HEAVY_HAND_BACK";
const HANDED_BACK: i32 = 75;

pub(super) type Env = BTreeMap<String, String>;

pub(super) fn text(path: &Path) -> Result<String> {
    Ok(path.to_str().context("heavy command path is not UTF-8")?.to_owned())
}

fn install(pool: &Pool, exe: &Path) -> Result<PathBuf> {
    let bin = pool.root.join("bin");
    fs::create_dir_all(&bin)?;
    ensure!(bin.canonicalize()? == bin, "unexpected heavy shim directory");
    for tool in TOOLS {
        let dst = bin.join(tool);
        match symlink(exe, &dst) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                ensure!(
                    fs::read_link(&dst)? == exe,
                    "unexpected heavy command wrapper for {tool}"
                );
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bin)
}

impl RepoConfig {
    pub fn agent_env(&self, role: &str, issue: Option<u64>) -> Result<Env> {
        let mut values = self.lane_env()?;
        let Some(pool) = &self.command_pool else {
            return Ok(values);
        };
        let config = pool
            .config
            .as_ref()
            .context("heavy command lanes require a config file")?;
        let bin = install(pool, &env::current_exe()?.canonicalize()?)?;
        let original = values
            .get("PATH")
            .cloned()
            .or_else(|| env::var("PATH").ok())
            .context("missing lane PATH")?;
        let path =
            env::join_paths(std::iter::once(bin.clone()).chain(env::split_paths(&original).filter(|p| p != &bin)))?;
        values.insert("PATH".into(), text(Path::new(&path))?);
        values.insert("CARGO".into(), text(&bin.join("cargo"))?);
        values.insert(BIN.into(), text(&bin)?);
        values.insert(CONFIG.into(), text(config)?);
        values.insert(REPO.into(), pool.repo.clone());
        values.insert(ROLE.into(), role.to_owned());
        values.insert(ISSUE.into(), issue.map_or_default(|i| i.to_string()));
        shells::hook(pool, &mut values)?;
        Ok(values)
    }
}

/// Whether this process runs in a lane whose `PATH` starts with the heavy command wrappers. A command it starts must keep that `PATH`.
pub fn wraps_tools() -> bool {
    env::var_os(BIN).is_some()
}

impl Permit {
    pub fn lease(&self) -> &std::fs::File {
        &self.lease
    }

    pub fn mark(&self, env: &mut Env) {
        env.insert(LEASE.into(), self.nonce.clone());
    }

    fn share(&self) -> Result<()> {
        let file = &self.lease;
        let flags = rustix::io::fcntl_getfd(file)?;
        Ok(rustix::io::fcntl_setfd(file, flags - rustix::io::FdFlags::CLOEXEC)?)
    }
}

/// A command of a lane that its repo lets run on another machine. It starts in the current folder.
pub struct Call<'a> {
    pub cfg: &'a Config,
    pub repo: &'a str,
    pub tool: &'a str,
    pub args: &'a [OsString],
    bin: PathBuf,
}

impl Call<'_> {
    fn path(&self, first: Option<&PathBuf>) -> Result<OsString> {
        let path = env::var_os("PATH").context("missing PATH")?;
        let others = env::split_paths(&path).filter(|dir| *dir != self.bin);
        Ok(env::join_paths(first.cloned().into_iter().chain(others))?)
    }

    /// Lets `cmd` find the real tools, so that a quick question about the command takes no slot.
    pub fn unwrapped(&self, cmd: &mut Command) -> Result<()> {
        cmd.env("PATH", self.path(None)?);
        Ok(())
    }

    /// Lets `cmd` give the command back when it would run the tool on this host: the wrapper it finds there ends at once, without a slot and without the tool.
    pub fn hand_back(&self, cmd: &mut Command) -> Result<()> {
        cmd.env("PATH", self.path(Some(&self.bin))?).env(HAND_BACK, self.tool);
        Ok(())
    }
}

impl Pool {
    fn nested(&self) -> Result<bool> {
        let Some(token) = env::var_os(LEASE) else {
            return Ok(false);
        };
        self.locked(|q| {
            let found = q.entries.iter().any(|e| {
                e.command.started_at.is_some() && e.command.repo == self.repo && OsStr::new(&e.nonce) == token
            });
            Ok((found, false))
        })
    }
}

fn executable(tool: &str, bin: &Path) -> Result<PathBuf> {
    let exe = env::current_exe()?.canonicalize()?;
    for dir in env::split_paths(&env::var_os("PATH").context("missing PATH")?) {
        if dir == bin || !dir.is_absolute() {
            continue;
        }
        let file = dir.join(tool);
        if file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            && file.canonicalize()? != exe
        {
            return Ok(file);
        }
    }
    bail!("no real {tool} executable in PATH")
}

fn cheap(tool: &str, args: &[OsString]) -> bool {
    if let [one] = args {
        if matches!(one.to_str(), Some("--version" | "-V" | "--help" | "-h")) {
            return true;
        }
    }
    if tool == "xcrun" {
        return args
            .first()
            .is_some_and(|a| matches!(a.to_str(), Some("--show-sdk-path" | "--find" | "-f")));
    }
    false
}

fn launch(
    pool: &Pool,
    mut cmd: Command,
    mut entry: super::Command,
    timeout: Duration,
    leave: impl FnOnce(&super::Command) -> Result<Option<String>>,
) -> Result<()> {
    if pool.nested()? {
        return Err(cmd.exec().into());
    }
    entry.fell_back = leave(&entry)?;
    let permit = pool.acquire(entry, timeout)?.context(WAIT)?;
    permit.share()?;
    cmd.env(LEASE, &permit.nonce);
    Err(cmd.exec().into())
}

/// Runs the tool this process is named after, once it holds a slot. A command that `heavy_remote` lists goes to `send` first, without a slot: its exit code ends this process, and its error is the reason to run here.
pub fn run_shim(send: fn(&Call<'_>) -> Result<i32>) -> Result<()> {
    shim(send).context(NO_RESULT)
}

fn shim(send: fn(&Call<'_>) -> Result<i32>) -> Result<()> {
    let mut args = env::args_os();
    let Some(name) = args.next() else { return Ok(()) };
    let Some(tool) = Path::new(&name)
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|s| TOOLS.contains(s))
    else {
        return Ok(());
    };
    if env::var_os(HAND_BACK).is_some_and(|sent| sent == tool) {
        std::process::exit(HANDED_BACK);
    }
    let cfg = Config::load(Path::new(&env::var_os(CONFIG).context("missing heavy wrapper config")?))?;
    let repo = cfg.repo(&env::var(REPO)?)?;
    let pool = repo
        .command_pool
        .as_ref()
        .context("heavy wrappers disabled, restart the lane")?;
    let bin = pool.root.join("bin");
    let tool_path = executable(tool, &bin)?;
    let args = args.collect::<Vec<_>>();
    let mut cmd = Command::new(&tool_path);
    cmd.args(&args);
    if tool == "cargo" {
        cmd.env("CARGO", &tool_path);
    }
    if cheap(tool, &args) {
        return Err(cmd.exec().into());
    }
    let issue = env::var(ISSUE)
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.parse())
        .transpose()?;
    let entry = pool.command(&env::var(ROLE)?, issue, tool);
    launch(pool, cmd, entry, Duration::from_mins(30), |entry| {
        if !repo.may_leave(tool, &args) {
            return Ok(None);
        }
        pool.current_limit()?;
        let shown = pool.register(super::Command {
            started_at: Some(entry.queued_at),
            runs_on: cfg.machine(RunnerName::Runners),
            ..entry.clone()
        })?;
        shown.share()?;
        let call = Call {
            cfg: &cfg,
            repo: &pool.repo,
            tool,
            args: &args,
            bin,
        };
        match send(&call) {
            Ok(code) => std::process::exit(code),
            Err(why) => Ok(Some(repo.scrub(&format!("{why:#}")))),
        }
    })
}

pub fn run(cfg: &Config, repo: &str, args: &[OsString], timeout: Duration) -> Result<()> {
    let pool = cfg
        .repo(repo)?
        .command_pool
        .as_ref()
        .context("heavy command mode required for this repo")?;
    let (name, args) = args.split_first().context("command required after --")?;
    let mut cmd = Command::new(name);
    cmd.args(args);
    launch(pool, cmd, pool.command("manual", None, "manual"), timeout, |_| Ok(None))
}
