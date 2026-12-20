//! Process execution for `setup_scan`: runs `<tool> setup --json` with a timeout and kills its process group.
//!
//! No `#[cfg(test)]` in this file: gatekeeper's test-sleeps gate reads everything after one as test code.

use crate::needs::{self, Need};
use anyhow::{anyhow, bail, Context, Result};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Raw result of invoking `<tool> setup --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutput {
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Process boundary for probing tool availability and running `<tool> setup --json`.
pub(crate) trait ToolRunner: Send + Sync {
    fn has_tool(&self, cwd: &Path, bin: &str) -> bool;
    fn run_setup_json(&self, cwd: &Path, bin: &str, timeout_secs: u64) -> Result<ToolOutput>;
}

/// Real OS runner: prefers pinned `./.gatekeeper/run` for `gatekeeper`, else searches `PATH`.
pub(crate) struct SystemToolRunner;

impl SystemToolRunner {
    fn resolve_program(cwd: &Path, bin: &str) -> PathBuf {
        if bin == "gatekeeper" {
            let pinned = cwd.join(needs::path(Need::GatekeeperRun));
            if pinned.is_file() {
                return pinned;
            }
        }
        if bin.contains('/') {
            let direct = PathBuf::from(bin);
            if direct.is_file() {
                return direct;
            }
            return cwd.join(bin);
        }
        PathBuf::from(bin)
    }
}

impl ToolRunner for SystemToolRunner {
    fn has_tool(&self, cwd: &Path, bin: &str) -> bool {
        if bin == "gatekeeper" && cwd.join(needs::path(Need::GatekeeperRun)).is_file() {
            return true;
        }
        if bin.contains('/') {
            return Path::new(bin).is_file() || cwd.join(bin).is_file();
        }
        bin_on_path(bin)
    }

    fn run_setup_json(&self, cwd: &Path, bin: &str, timeout_secs: u64) -> Result<ToolOutput> {
        let program = Self::resolve_program(cwd, bin);
        let mut child = Command::new(&program)
            .args(["setup", "--json"])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .with_context(|| format!("spawning `{} setup --json` in {}", program.display(), cwd.display()))?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("`{bin} setup --json`: missing stdout pipe"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("`{bin} setup --json`: missing stderr pipe"))?;

        let out_reader = std::thread::spawn(move || {
            let mut s = String::new();
            stdout.read_to_string(&mut s).map(|_| s)
        });
        let err_reader = std::thread::spawn(move || {
            let mut s = String::new();
            stderr.read_to_string(&mut s).map(|_| s)
        });

        let status = wait_with_timeout(&mut child, bin, timeout_secs)?;
        let out_str = out_reader
            .join()
            .map_err(|_| anyhow!("`{bin} setup --json`: stdout reader panicked"))?
            .with_context(|| format!("reading `{bin} setup --json` stdout"))?;
        let err_str = err_reader
            .join()
            .map_err(|_| anyhow!("`{bin} setup --json`: stderr reader panicked"))?
            .with_context(|| format!("reading `{bin} setup --json` stderr"))?;

        Ok(ToolOutput {
            exit_code: status.code(),
            stdout: out_str,
            stderr: err_str,
        })
    }
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    bin: &str,
    timeout_secs: u64,
) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let kill_group = |pid: u32| {
        drop(
            Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        );
    };
    loop {
        if let Some(status) = child.try_wait()? {
            kill_group(child.id());
            return Ok(status);
        }
        if Instant::now() >= deadline {
            kill_group(child.id());
            drop(child.kill());
            drop(child.wait());
            bail!("`{bin} setup --json` timed out after {timeout_secs}s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn bin_on_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.join(bin).is_file() {
            return true;
        }
    }
    false
}

/// Short 7-char HEAD sha in `cwd`, or `unknown` if not a git checkout.
pub(crate) fn head_sha7(cwd: &Path) -> String {
    let out = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .current_dir(cwd)
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                "unknown".into()
            } else {
                s
            }
        }
        _ => "unknown".into(),
    }
}
