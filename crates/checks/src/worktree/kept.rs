use super::Bounds;
use crate::process::running::{Running, KEEP, KEPT_LOGIN, RECORD};
use crate::process::{login_shell, run_kept, Left};
use anyhow::{Context, Result};
use drover_lanes::check_env::{self, CheckDirs};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::time::Duration;

/// Keeps a check on disk, so that its result does not need this Drover. `held` gets its place, and the result is gone when that is dropped. The check goes on alone once `leave` is true.
pub struct Keep<'a> {
    pub note: &'a str,
    pub leave: &'a dyn Fn() -> bool,
    pub held: &'a RefCell<Option<Running>>,
}

impl Keep<'_> {
    pub(super) fn run(
        &self,
        cwd: &Path,
        cmd: &str,
        env: &BTreeMap<String, String>,
        lease: Option<&File>,
        bounds: &Bounds<'_>,
    ) -> Result<(Option<i32>, String)> {
        let mut env = env.clone();
        let scratch = check_env::prepare(&mut env, cwd)?;
        let (stdin, script) = crate::heavy::commands::leased_shell(&format!("{KEEP}{RECORD}{KEPT_LOGIN}"), lease)?;
        let running = Running::begin(cwd)?;
        let paths = scratch.as_ref().map_or_default(CheckDirs::paths);
        let files = running.keep(self.note, &paths)?;
        let mut sh = login_shell(&script, cmd, &env);
        sh.envs(running.envs()).current_dir(cwd);
        let limit = bounds.limit.unwrap_or(Duration::MAX.into());
        let ran = run_kept(
            &mut sh,
            limit,
            stdin,
            files,
            bounds.stop.unwrap_or(&|| false),
            self.leave,
        );
        if ran.as_ref().is_err_and(anyhow::Error::is::<Left>) {
            running.leave();
            if let Some(dirs) = scratch {
                dirs.keep();
            }
            return Err(Left.into());
        }
        let status = ran.with_context(|| format!("running check_cmd `{cmd}` in {}", cwd.display()))?;
        let out = running.output(status)?;
        running.started(&out)?;
        self.held.replace(Some(running));
        Ok((out.status.code(), output_tail(&out)))
    }
}

pub fn output_tail(out: &std::process::Output) -> String {
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.is_empty() {
        combined.push('\n');
        combined.push_str(&err);
    }
    combined
        .lines()
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}
