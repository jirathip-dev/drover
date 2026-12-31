mod auth;

pub use auth::{git_command, is_redirect, refusal};

use crate::config::RepoConfig;
use crate::process::HostFault;
use anyhow::{anyhow, Context, Result};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// Git that reads each commit as a push sends it, not a local replacement (`git replace`) of it.
#[must_use]
pub fn real_git() -> Command {
    let mut git = Command::new("git");
    git.env("GIT_NO_REPLACE_OBJECTS", "1");
    git
}

pub fn bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    finished(dir, args, Command::output)
}

pub fn run_until(dir: &Path, args: &[&str], limit: Duration, stop: &dyn Fn() -> bool) -> Result<()> {
    let run = |cmd: &mut Command| crate::process::run_until(cmd, limit, Stdio::null(), stop);
    finished(dir, args, run).map(drop)
}

fn finished<E>(dir: &Path, args: &[&str], run: impl FnOnce(&mut Command) -> Result<Output, E>) -> Result<Vec<u8>>
where
    Result<Output, E>: Context<Output, E>,
{
    let out = run(real_git().arg("-C").arg(dir).args(args))
        .with_context(|| format!("git {} in {}", args.join(" "), dir.display()))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(HostFault::or_plain(format!(
            "git {} failed: {}",
            args.join(" "),
            said.trim()
        )));
    }
    Ok(out.stdout)
}

pub fn raw(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&bytes(dir, args)?).into_owned())
}

pub fn out(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(raw(dir, args)?.trim().to_string())
}

pub fn ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn git_with_auth(cfg: &RepoConfig, args: &[&str], cwd: Option<&Path>) -> Result<String> {
    git_with_stdin(cfg, args, cwd, Stdio::null())
}

pub fn git_with_stdin(cfg: &RepoConfig, args: &[&str], cwd: Option<&Path>, stdin: Stdio) -> Result<String> {
    authed(cfg, args, cwd, |cmd| Ok(cmd.stdin(stdin).output()?))
}

pub fn git_until(
    cfg: &RepoConfig,
    args: &[&str],
    cwd: &Path,
    limit: impl Into<crate::process::Limit>,
    stop: &dyn Fn() -> bool,
) -> Result<String> {
    let run = |cmd: &mut Command| crate::process::run_until(cmd, limit, Stdio::null(), stop);
    authed(cfg, args, Some(cwd), run)
}

fn authed(
    cfg: &RepoConfig,
    args: &[&str],
    cwd: Option<&Path>,
    run: impl FnOnce(&mut Command) -> Result<Output>,
) -> Result<String> {
    let mut cmd = git_command(cfg, args)?;
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = run(&mut cmd).context("running git")?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            refusal(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn resolve_mirror_branches(repo_cfg: &RepoConfig, mirror_branch: &str) -> Vec<String> {
    if mirror_branch == "*" {
        let mut out = vec![repo_cfg.integration.clone()];
        if repo_cfg.integration != "main" {
            out.push("main".into());
        }
        out
    } else {
        vec![mirror_branch.to_string()]
    }
}

pub fn bare_branch_sha(repo_cfg: &RepoConfig, branch: &str) -> Option<String> {
    let url = repo_cfg.resolved_clone_url();
    let p = Path::new(&url);
    if !p.exists() {
        return None;
    }
    let out = Command::new("git")
        .args([
            "--git-dir",
            &url,
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

pub fn valid_oid(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()) && sha.bytes().any(|b| b != b'0')
}

pub fn commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) && s.bytes().any(|b| b != b'0')
}

pub fn snapshot_git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args([
            "--no-optional-locks",
            "--no-replace-objects",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .args(args)
        .current_dir(root)
        .output()?;
    anyhow::ensure!(out.status.success(), "cannot verify snapshot checkout");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

/// `owner/repo` for a GitHub remote URL (`https://`, `ssh://` or scp-style), else `None`.
#[must_use]
pub fn github_slug(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| {
            let no_scheme = url.split_once("://").map_or(url, |(_, r)| r);
            let host_and_path = no_scheme.rsplit_once('@').map_or(no_scheme, |(_, r)| r);
            host_and_path
                .strip_prefix("github.com/")
                .or_else(|| host_and_path.strip_prefix("www.github.com/"))
        })?
        .trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;

    #[test]
    fn a_plain_git_call_reads_the_commit_itself_and_not_its_local_replacement() -> Result<()> {
        let dir = ScratchDir::new("real-commit")?;
        out(&dir, &["init", "-q", "-b", "staging"])?;
        out(&dir, &["config", "user.name", "alice"])?;
        out(&dir, &["config", "user.email", "alice@example.com"])?;
        out(&dir, &["commit", "-q", "--allow-empty", "-m", "original"])?;
        let tree = out(&dir, &["rev-parse", "HEAD^{tree}"])?;
        let other = out(&dir, &["commit-tree", &tree, "-m", "stand-in"])?;
        out(&dir, &["replace", "HEAD", &other])?;
        assert_eq!(out(&dir, &["log", "-1", "--format=%s"])?, "original");
        Ok(())
    }

    #[test]
    fn git_wrappers_trim_and_report_failures() -> Result<()> {
        let dir = ScratchDir::new("git-wrappers")?;
        assert!(ok(&dir, &["init", "-q"]));
        assert_eq!(out(&dir, &["rev-parse", "--is-inside-work-tree"])?, "true");
        assert_eq!(raw(&dir, &["rev-parse", "--is-inside-work-tree"])?, "true\n");
        let err = out(&dir, &["rev-parse", "--verify", "no-such-ref"]).err();
        assert!(err.is_some_and(|e| e.to_string().starts_with("git rev-parse --verify no-such-ref failed")));
        assert!(!ok(&dir, &["rev-parse", "--verify", "no-such-ref"]));
        Ok(())
    }
}
