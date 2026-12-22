//! Process execution for `setup_scan`: runs `<tool> setup --json` with a timeout and kills its process group.

use crate::needs::{self, Need};
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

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
        let mut cmd = Command::new(&program);
        cmd.args(["setup", "--json"]).current_dir(cwd);
        let out = crate::process::run_group(&mut cmd, Duration::from_secs(timeout_secs.max(1))).map_err(|e| {
            if crate::process::is_timeout(&e) {
                anyhow!("`{bin} setup --json` timed out after {timeout_secs}s")
            } else {
                e.context(format!(
                    "running `{} setup --json` in {}",
                    program.display(),
                    cwd.display()
                ))
            }
        })?;
        // Strict decoding: mangled structured output must fail, not parse as something else.
        Ok(ToolOutput {
            exit_code: out.status.code(),
            stdout: String::from_utf8(out.stdout)
                .with_context(|| format!("`{bin} setup --json` stdout is not UTF-8"))?,
            stderr: String::from_utf8(out.stderr)
                .with_context(|| format!("`{bin} setup --json` stderr is not UTF-8"))?,
        })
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
    crate::git::out(cwd, &["rev-parse", "--short=7", "HEAD"])
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}
