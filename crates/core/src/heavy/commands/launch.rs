use super::{Permit, Pool, WAIT};
use crate::config::{Config, RepoConfig};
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

const TOOLS: &[&str] = &[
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
const REPO: &str = "DROVER_HEAVY_REPO";
const ROLE: &str = "DROVER_HEAVY_ROLE";
const ISSUE: &str = "DROVER_HEAVY_ISSUE";
const LEASE: &str = "DROVER_HEAVY_LEASE";
const SHELL: &str = r#"if [ -n "${DROVER_PREVIOUS_BASH_ENV:-}" ] && [ -r "$DROVER_PREVIOUS_BASH_ENV" ]; then
    . "$DROVER_PREVIOUS_BASH_ENV"
fi
if [ -n "${DROVER_HEAVY_BIN:-}" ]; then
    export PATH="$DROVER_HEAVY_BIN:$PATH"
fi
"#;

type Env = BTreeMap<String, String>;

fn text(path: &Path) -> Result<String> {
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

fn shell_config(pool: &Pool, values: &mut Env) -> Result<()> {
    use std::io::Write;
    let file = pool.root.join("path.bash");
    match fs::OpenOptions::new().write(true).create_new(true).open(&file) {
        Ok(mut f) => f.write_all(SHELL.as_bytes())?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                !file.is_symlink() && fs::read_to_string(&file)? == SHELL,
                "unexpected heavy shell setup"
            );
        }
        Err(e) => return Err(e.into()),
    }
    if let Some(previous) = values.get("BASH_ENV").cloned().or_else(|| env::var("BASH_ENV").ok()) {
        if Path::new(&previous) != file {
            values.insert("DROVER_PREVIOUS_BASH_ENV".into(), previous);
        }
    }
    values.insert("BASH_ENV".into(), text(&file)?);
    Ok(())
}

impl RepoConfig {
    pub(crate) fn agent_env(&self, role: &str, issue: Option<u64>) -> Result<Env> {
        let mut values = self.lane_env();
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
        values.insert("DROVER_HEAVY_BIN".into(), text(&bin)?);
        values.insert(CONFIG.into(), text(config)?);
        values.insert(REPO.into(), pool.repo.clone());
        values.insert(ROLE.into(), role.to_owned());
        values.insert(ISSUE.into(), issue.map_or_default(|i| i.to_string()));
        shell_config(pool, &mut values)?;
        Ok(values)
    }
}

impl Permit {
    /// The locked lease file. A command handed a duplicate (see [`crate::worktree::run_check_command_leased`])
    /// shares the lock, so the reservation lasts until that command and its children exit, even if drover dies.
    pub(crate) fn lease(&self) -> &std::fs::File {
        &self.lease
    }

    pub(crate) fn mark(&self, env: &mut Env) {
        env.insert(LEASE.into(), self.nonce.clone());
    }

    fn inherit(&self, cmd: &mut Command) -> Result<()> {
        let file = &self.lease;
        let flags = rustix::io::fcntl_getfd(file)?;
        rustix::io::fcntl_setfd(file, flags - rustix::io::FdFlags::CLOEXEC)?;
        cmd.env(LEASE, &self.nonce);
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

fn launch(pool: &Pool, mut cmd: Command, tag: &str, role: &str, issue: Option<u64>, timeout: Duration) -> Result<()> {
    if pool.nested()? {
        return Err(cmd.exec().into());
    }
    let permit = pool.acquire(pool.command(role, issue, tag), timeout)?.context(WAIT)?;
    permit.inherit(&mut cmd)?;
    Err(cmd.exec().into())
}

pub fn run_shim() -> Result<()> {
    let mut args = env::args_os();
    let Some(name) = args.next() else { return Ok(()) };
    let Some(tool) = Path::new(&name)
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|s| TOOLS.contains(s))
    else {
        return Ok(());
    };
    let cfg = Config::load(Path::new(&env::var_os(CONFIG).context("missing heavy wrapper config")?))?;
    let pool = cfg
        .repo(&env::var(REPO)?)?
        .command_pool
        .as_ref()
        .context("heavy wrappers disabled, restart the lane")?;
    let tool_path = executable(tool, &pool.root.join("bin"))?;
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
    launch(pool, cmd, tool, &env::var(ROLE)?, issue, Duration::from_mins(30))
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
    launch(pool, cmd, "manual", "manual", None, timeout)
}
