//! The one plain `git -C <dir>` wrapper for local, unauthenticated, unbounded calls. Remote calls that need auth
//! go through `worktree::git_with_auth`; calls that need a deadline use `process::run_capture`.

use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::Command;

/// `git -C dir args`: its raw stdout bytes, or an error naming the command and git's stderr.
pub(crate) fn bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("git {} in {}", args.join(" "), dir.display()))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// `git -C dir args`: its stdout as is.
pub(crate) fn raw(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&bytes(dir, args)?).into_owned())
}

/// `git -C dir args`: its stdout, trimmed.
pub(crate) fn out(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(raw(dir, args)?.trim().to_string())
}

/// Whether `git -C dir args` ran and exited zero.
pub(crate) fn ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}
