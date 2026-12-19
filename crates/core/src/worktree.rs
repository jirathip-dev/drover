use crate::config::{ProviderKind, RepoConfig};
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct WorktreePaths {
    pub bare: PathBuf,
    pub worktree: PathBuf,
}

fn git_with_auth(cfg: &RepoConfig, args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let mut cmd = Command::new("git");
    if cfg.provider == ProviderKind::Forgejo {
        if let Some(tok) = cfg.load_token()? {
            cmd.arg("-c")
                .arg(format!("http.extraHeader=Authorization: token {tok}"));
        }
    }
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().context("running git")?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn ensure_bare(work_dir: &Path, repo_name: &str, cfg: &RepoConfig) -> Result<PathBuf> {
    let bare = work_dir.join(repo_name).join("repo.git");
    if !bare.exists() {
        if let Some(parent) = bare.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let url = cfg.resolved_clone_url();
        let bare_s = bare.to_string_lossy().into_owned();
        git_with_auth(cfg, &["clone", "--bare", &url, &bare_s], None)?;
    }
    // Always refresh refs/remotes/origin/* so `origin/<integration>` and pushed PR branches exist.
    drop(git_with_auth(
        cfg,
        &["fetch", "--prune", "origin", "+refs/heads/*:refs/remotes/origin/*"],
        Some(&bare),
    ));
    Ok(bare)
}

pub fn ensure_issue_worktree(
    work_dir: &Path,
    repo_name: &str,
    cfg: &RepoConfig,
    issue: u64,
    branch: &str,
) -> Result<WorktreePaths> {
    let bare = ensure_bare(work_dir, repo_name, cfg)?;
    let wt = work_dir.join(repo_name).join(format!("issue-{issue}"));
    let remote_branch = if branch.starts_with("origin/") {
        branch.to_string()
    } else {
        format!("origin/{branch}")
    };
    let local_branch = branch.strip_prefix("origin/").unwrap_or(branch);
    let base_ref = format!("origin/{}", cfg.integration);

    if wt.exists() {
        // If worktree is clean and origin/<branch> exists, advance it to the exact pushed head.
        let clean = git_with_auth(cfg, &["status", "--porcelain"], Some(&wt)).is_ok_and(|s| s.trim().is_empty());
        if clean && git_with_auth(cfg, &["rev-parse", "--verify", &remote_branch], Some(&wt)).is_ok() {
            drop(git_with_auth(
                cfg,
                &["checkout", "-B", local_branch, &remote_branch],
                Some(&wt),
            ));
        }
    } else {
        let wt_s = wt.to_string_lossy().into_owned();
        let start = if git_with_auth(cfg, &["rev-parse", "--verify", &remote_branch], Some(&bare)).is_ok() {
            remote_branch.clone()
        } else if git_with_auth(cfg, &["rev-parse", "--verify", &base_ref], Some(&bare)).is_ok() {
            base_ref
        } else {
            cfg.integration.clone()
        };
        let add = git_with_auth(
            cfg,
            &["worktree", "add", "-B", local_branch, &wt_s, &start],
            Some(&bare),
        );
        if add.is_err() {
            git_with_auth(cfg, &["worktree", "add", "--detach", &wt_s, "HEAD"], Some(&bare))?;
        }
    }
    Ok(WorktreePaths { bare, worktree: wt })
}

pub fn run_check_command(cwd: &Path, check_cmd: &str) -> Result<(bool, String)> {
    let out = Command::new("sh")
        .args(["-lc", check_cmd])
        .current_dir(cwd)
        .output()
        .with_context(|| format!("running check_cmd `{check_cmd}` in {}", cwd.display()))?;
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.is_empty() {
        combined.push('\n');
        combined.push_str(&err);
    }
    let tail = combined
        .lines()
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    Ok((out.status.success(), tail))
}
