#![allow(
    clippy::print_stderr,
    reason = "backup supervisor prints litestream backoff to stderr"
)]

use crate::clean::worktree_hold;
use crate::config::{
    expand_tilde, home_dir, Config, ProviderKind, RepoConfig, ScheduledJobConfig, DEFAULT_STALL_TIMEOUT_SECS,
};
use crate::db::{Store, StoreAccess};
use crate::host::anvil::AnvilHost;
use crate::liveness::{fingerprint, job_lane_stalled, LaneAccounts};
use crate::model::LaneInfo;
use crate::repo_ctx::RepoConventions;
use crate::service::DroverService;
use crate::shed::{close_paused_lane, lane_mcp_servers, paused_candidate, LaneRunner, SpawnSpec};
use crate::worktree::{run_repo_check, run_repo_command_stdout};
use crate::{hotspots, rethink, setup_scan};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorSyncResult {
    pub repo: String,
    pub remote_url: String,
    pub branch: String,
    pub ok: bool,
    pub detail: String,
}

/// An orphaned worktree kept by `housekeep` because it has uncommitted or unpushed work (or unreadable git state).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldWorktree {
    pub target: String,
    pub why: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HousekeepReport {
    pub removed_worktrees: Vec<String>,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub budget_bytes: u64,
    /// Finished scheduled job lanes closed by this pass.
    #[serde(default)]
    pub harvested_job_lanes: Vec<String>,
    /// Stale Xcode `DerivedData` subdirectories removed by this pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_derived_data: Vec<String>,
    /// Orphaned subagent worktrees kept because they have uncommitted or unpushed work (or unreadable git state).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<HeldWorktree>,
    /// Capacity percentage (0..=100) of the filesystem holding `work_dir`, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_used_pct: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRunReport {
    pub repo: String,
    pub job: String,
    pub status: String,
    pub detail: String,
}

pub(crate) fn resolve_mirror_branches(repo_cfg: &RepoConfig, mirror_branch: &str) -> Vec<String> {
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

pub(crate) fn bare_branch_sha(repo_cfg: &RepoConfig, branch: &str) -> Option<String> {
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

fn last_mirrored_sha(svc: &DroverService, repo: &str, remote_url: &str, branch: &str) -> Option<String> {
    svc.with_store_ro(|s| {
        let evs = s.recent_events(Some(repo), 120).unwrap_or_default();
        for ev in evs {
            if ev.kind == "mirror-pushed"
                && ev.data.get("remote_url").and_then(|v| v.as_str()) == Some(remote_url)
                && ev.data.get("branch").and_then(|v| v.as_str()) == Some(branch)
            {
                return ev.data.get("sha").and_then(|v| v.as_str()).map(ToString::to_string);
            }
        }
        None
    })
    .ok()
    .flatten()
}

/// Push configured mirrors for one or all attached Anvil repos (with leak check).
pub fn sync_mirrors(svc: &DroverService, repo: Option<&str>, actor: &str) -> Result<Vec<MirrorSyncResult>> {
    let cfg_all = svc.config_snapshot()?;
    let targets = cfg_all.target_repos(repo)?;
    let mut results = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        if rcfg.mirror.is_empty() || rcfg.provider != ProviderKind::Anvil {
            continue;
        }
        let ah = AnvilHost::from_config(rcfg)?;
        for m in &rcfg.mirror {
            for br in resolve_mirror_branches(rcfg, &m.branch) {
                let Some(head_sha) = bare_branch_sha(rcfg, &br) else {
                    continue;
                };
                if last_mirrored_sha(svc, &name, &m.remote_url, &br).as_deref() == Some(head_sha.as_str()) {
                    continue;
                }
                match ah.trigger_mirror(&m.remote_url, &br, m.leak_check) {
                    Ok(sha) => {
                        drop(svc.append_event(
                            &name,
                            None,
                            "mirror-pushed",
                            actor,
                            &json!({ "remote_url": m.remote_url, "branch": br, "sha": sha }),
                        ));
                        results.push(MirrorSyncResult {
                            repo: name.clone(),
                            remote_url: m.remote_url.clone(),
                            branch: br,
                            ok: true,
                            detail: sha,
                        });
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        drop(svc.append_event(
                            &name,
                            None,
                            "mirror-failed",
                            actor,
                            &json!({ "remote_url": m.remote_url, "branch": br, "error": msg }),
                        ));
                        results.push(MirrorSyncResult {
                            repo: name.clone(),
                            remote_url: m.remote_url.clone(),
                            branch: br,
                            ok: false,
                            detail: msg,
                        });
                    }
                }
            }
        }
    }
    Ok(results)
}

/// Grace window (1 hour) protecting a recently-modified `.claude/worktrees/*` directory while another live lane
/// is running in the same repo.
pub(crate) const CLAUDE_WORKTREE_ACTIVE_GRACE_SECS: u64 = 3600;

/// Minimum age (1 hour) before a `DerivedData` subdirectory may ever be pruned, to avoid colliding with active
/// Xcode builds.
pub(crate) const MIN_DERIVED_DATA_AGE_SECS: u64 = 3600;

/// Emit a `disk-warning` event when the filesystem holding `work_dir` exceeds this capacity percentage.
pub(crate) const DISK_WARNING_THRESHOLD_PCT: u8 = 85;

/// Filesystem capacity reading from `df -Pk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DiskUsage {
    pub used_pct: u8,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total: u64 = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&p) {
                if meta.is_dir() {
                    stack.push(p);
                } else {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

fn mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Whether `path` or any non-symlink descendant was modified within `window_secs` of `now` (or has an mtime
/// newer than `now`). Short-circuits on the first recent entry; returns `None` if `path` or any descendant
/// cannot be read so callers fail closed.
fn has_recent_mtime(path: &Path, now: SystemTime, window_secs: u64) -> Option<bool> {
    let window = Duration::from_secs(window_secs);
    let is_recent = |m: SystemTime| match now.duration_since(m) {
        Ok(age) => age <= window,
        Err(_) => true,
    };
    let root_meta = std::fs::symlink_metadata(path).ok()?;
    if is_recent(root_meta.modified().ok()?) {
        return Some(true);
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = std::fs::read_dir(&dir).ok()?;
        for entry in rd {
            let entry = entry.ok()?;
            let p = entry.path();
            let meta = std::fs::symlink_metadata(&p).ok()?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if is_recent(meta.modified().ok()?) {
                return Some(true);
            }
            if meta.is_dir() {
                stack.push(p);
            }
        }
    }
    Some(false)
}

/// If `wt_path/.git` is a git worktree link file (`gitdir: <path>`), return the resolved gitdir path.
fn worktree_gitdir(wt_path: &Path) -> Option<PathBuf> {
    let dot_git = wt_path.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if !meta.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    let p = PathBuf::from(target);
    Some(if p.is_absolute() { p } else { wt_path.join(p) })
}

pub(crate) fn path_eq_or_inside(candidate: &Path, root: &Path) -> bool {
    if candidate == root || candidate.starts_with(root) {
        return true;
    }
    match (std::fs::canonicalize(candidate), std::fs::canonicalize(root)) {
        (Ok(c), Ok(r)) => c == r || c.starts_with(&r),
        _ => false,
    }
}

pub(crate) fn is_live_cwd(live_cwds: &[PathBuf], wt: &Path) -> bool {
    live_cwds.iter().any(|cwd| path_eq_or_inside(cwd, wt))
}

/// Subagent worktree directories under `<base_clone>/.claude/worktrees/*`, sorted by name.
pub(crate) fn claude_worktrees(base_clone: &Path) -> Vec<(String, PathBuf)> {
    let root = base_clone.join(".claude").join("worktrees");
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_symlink() && t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            Some((name, e.path()))
        })
        .collect();
    out.sort();
    out
}

/// Whether a subagent worktree under `repo.git/.claude/worktrees/*` should be protected from pruning.
///
/// Always protected if a live lane's `cwd` is inside it. Also protected while another live lane is running in the
/// same repo (outside `.claude/worktrees`) and any file in the subagent worktree (or its gitdir) was modified
/// within [`CLAUDE_WORKTREE_ACTIVE_GRACE_SECS`], so an active Claude subagent's worktree is never removed out
/// from under it.
pub(crate) fn claude_worktree_is_live(
    repo_path: &Path,
    base_clone: &Path,
    wt_path: &Path,
    live_cwds: &[PathBuf],
    now: SystemTime,
) -> bool {
    if is_live_cwd(live_cwds, wt_path) {
        return true;
    }
    let claude_root = base_clone.join(".claude").join("worktrees");
    let repo_has_live_parent = live_cwds
        .iter()
        .any(|cwd| path_eq_or_inside(cwd, repo_path) && !path_eq_or_inside(cwd, &claude_root));
    if !repo_has_live_parent {
        return false;
    }
    if has_recent_mtime(wt_path, now, CLAUDE_WORKTREE_ACTIVE_GRACE_SECS) != Some(false) {
        return true;
    }
    if let Some(gitdir) = worktree_gitdir(wt_path) {
        if gitdir.is_dir() && has_recent_mtime(&gitdir, now, CLAUDE_WORKTREE_ACTIVE_GRACE_SECS) != Some(false) {
            return true;
        }
    }
    false
}

pub(crate) fn prune_git_worktrees(base_clone: &Path) {
    if base_clone.exists() {
        drop(
            Command::new("git")
                .args(["-C", &base_clone.to_string_lossy(), "worktree", "prune"])
                .output(),
        );
    }
}

pub(crate) fn remove_worktree_dir(base_clone: &Path, wt: &Path) -> bool {
    if base_clone.exists() {
        drop(
            Command::new("git")
                .args([
                    "-C",
                    &base_clone.to_string_lossy(),
                    "worktree",
                    "remove",
                    "--force",
                    &wt.to_string_lossy(),
                ])
                .output(),
        );
    }
    if wt.exists() {
        drop(std::fs::remove_dir_all(wt));
    }
    let har_dir = crate::har::default_har_dir(wt);
    if crate::har::is_issue_worktree_dir(wt) && crate::har::is_verified_issue_har_dir(&har_dir) {
        drop(std::fs::remove_dir_all(&har_dir));
    }
    prune_git_worktrees(base_clone);
    !wt.exists()
}

fn default_derived_data_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        Some(home_dir().join("Library/Developer/Xcode/DerivedData"))
    } else {
        None
    }
}

fn resolved_derived_data_dir(cfg: &Config) -> Option<PathBuf> {
    cfg.derived_data_dir.clone().or_else(default_derived_data_dir)
}

/// Remove subdirectories of `dir` with no entry modified within `max_age_hours` (with a hard 1-hour floor so
/// active builds are never touched). Returns the removed subdirectory names, sorted.
pub(crate) fn prune_derived_data(dir: &Path, max_age_hours: u64, now: SystemTime) -> Vec<String> {
    if max_age_hours == 0 || !dir.is_dir() {
        return Vec::new();
    }
    let max_age_secs = max_age_hours.saturating_mul(3600).max(MIN_DERIVED_DATA_AGE_SECS);
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for entry in rd.flatten() {
        if !entry.file_type().is_ok_and(|t| !t.is_symlink() && t.is_dir()) {
            continue;
        }
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if has_recent_mtime(&path, now, max_age_secs) == Some(false) {
            drop(std::fs::remove_dir_all(&path));
            if !path.exists() {
                removed.push(name);
            }
        }
    }
    removed.sort();
    removed
}

/// Parse POSIX `df -Pk <path>` output into [`DiskUsage`]. Handles spaces in filesystem names and mount paths.
pub(crate) fn parse_df_pk(output: &str) -> Option<DiskUsage> {
    let line = output.lines().nth(1)?;
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for w in tokens.windows(4) {
        let [total_s, used_s, avail_s, pct_s] = *w else {
            continue;
        };
        let Some(pct_num) = pct_s.strip_suffix('%') else {
            continue;
        };
        let (Ok(total_kib), Ok(_used_kib), Ok(avail_kib), Ok(used_pct)) = (
            total_s.parse::<u64>(),
            used_s.parse::<u64>(),
            avail_s.parse::<u64>(),
            pct_num.parse::<u8>(),
        ) else {
            continue;
        };
        if used_pct <= 100 {
            return Some(DiskUsage {
                used_pct,
                total_bytes: total_kib.saturating_mul(1024),
                available_bytes: avail_kib.saturating_mul(1024),
            });
        }
    }
    None
}

fn existing_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| p.exists())
}

fn disk_usage(path: &Path) -> Option<DiskUsage> {
    let target = existing_ancestor(path)?;
    let out = Command::new("df").arg("-Pk").arg(target).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_df_pk(&String::from_utf8_lossy(&out.stdout))
}

pub(crate) fn maybe_emit_disk_warning(store: &Store, work_dir: &Path, usage: DiskUsage, actor: &str) -> bool {
    if usage.used_pct <= DISK_WARNING_THRESHOLD_PCT {
        return false;
    }
    drop(store.append_event(
        "drover",
        None,
        "disk-warning",
        actor,
        &json!({
            "work_dir": work_dir.display().to_string(),
            "used_pct": usage.used_pct,
            "threshold_pct": DISK_WARNING_THRESHOLD_PCT,
            "available_bytes": usage.available_bytes,
            "total_bytes": usage.total_bytes,
        }),
    ));
    true
}

fn prune_claude_worktrees(
    repo_name: &str,
    repo_path: &Path,
    base_clone: &Path,
    live_cwds: &[PathBuf],
    now: SystemTime,
    rep: &mut HousekeepReport,
) {
    for (name, wt_path) in claude_worktrees(base_clone) {
        if claude_worktree_is_live(repo_path, base_clone, &wt_path, live_cwds, now) {
            continue;
        }
        let target = format!("{repo_name}/repo.git/.claude/worktrees/{name}");
        if let Some(why) = worktree_hold(&wt_path, None) {
            rep.held.push(HeldWorktree { target, why });
            continue;
        }
        if remove_worktree_dir(base_clone, &wt_path) {
            rep.removed_worktrees.push(target);
        }
    }
    if base_clone.exists()
        && (base_clone.join("worktrees").exists() || base_clone.join(".claude").join("worktrees").exists())
    {
        prune_git_worktrees(base_clone);
    }
}

fn prune_orphan_har_dir(
    repo_name: &str,
    name: &str,
    har_path: &Path,
    active_keys: &HashSet<(String, u64)>,
    live_cwds: Option<&[PathBuf]>,
    rep: &mut HousekeepReport,
) -> bool {
    let Some(issue_num) = crate::har::issue_har_owner_number(name) else {
        return false;
    };
    if !crate::har::is_verified_issue_har_dir(har_path) {
        return false;
    }
    let owner_path = har_path.with_file_name(format!("issue-{issue_num}"));
    if live_cwds.is_some_and(|cwds| is_live_cwd(cwds, &owner_path)) {
        return true;
    }
    let issue_inactive = !active_keys.contains(&(repo_name.to_string(), issue_num));
    if issue_inactive || !owner_path.exists() {
        drop(std::fs::remove_dir_all(har_path));
        if !har_path.exists() {
            rep.removed_worktrees.push(format!("{repo_name}/{name}"));
        }
    }
    true
}

fn prune_repo_worktrees(
    repo_name: &str,
    repo_path: &Path,
    active_keys: &HashSet<(String, u64)>,
    live_cwds: Option<&[PathBuf]>,
    now: SystemTime,
    idle_candidates: &mut Vec<(u64, PathBuf, PathBuf)>,
    rep: &mut HousekeepReport,
) {
    let base_clone = repo_path.join("repo.git");
    if let Ok(wts) = std::fs::read_dir(repo_path) {
        for wt_entry in wts.flatten() {
            let wt_path = wt_entry.path();
            if !wt_path.is_dir() {
                continue;
            }
            let Some(name) = wt_entry.file_name().into_string().ok() else {
                continue;
            };
            if name == "repo.git"
                || !(name.starts_with("issue-") || name.starts_with("job-"))
                || live_cwds.is_some_and(|cwds| is_live_cwd(cwds, &wt_path))
            {
                continue;
            }
            if prune_orphan_har_dir(repo_name, &name, &wt_path, active_keys, live_cwds, rep) {
                continue;
            }
            if let Some(issue_num) = name.strip_prefix("issue-").and_then(|s| s.parse::<u64>().ok()) {
                if !active_keys.contains(&(repo_name.to_string(), issue_num)) {
                    if remove_worktree_dir(&base_clone, &wt_path) {
                        rep.removed_worktrees.push(format!("{repo_name}/{name}"));
                    }
                    continue;
                }
            }
            if live_cwds.is_some() {
                idle_candidates.push((mtime_secs(&wt_path), base_clone.clone(), wt_path));
            }
        }
    }

    // Only prune subagent worktrees when shed could list live lanes; without a live-lane list we cannot distinguish
    // an active subagent's worktree from an orphan.
    if let Some(cwds) = live_cwds {
        prune_claude_worktrees(repo_name, repo_path, &base_clone, cwds, now, rep);
    }
}

fn housekeep_work_dir(
    cfg: &Config,
    store: StoreAccess<'_>,
    live_cwds: Option<&[PathBuf]>,
    now: SystemTime,
    budget_bytes: u64,
    rep: &mut HousekeepReport,
) -> Result<()> {
    rep.bytes_before = dir_size_bytes(&cfg.work_dir);
    let active_entries = store.with(|s| s.queue_list(None, false))?;
    let active_keys: HashSet<(String, u64)> = active_entries.iter().map(|e| (e.repo.clone(), e.issue)).collect();

    let mut idle_candidates: Vec<(u64, PathBuf, PathBuf)> = Vec::new();
    if let Ok(repo_dirs) = std::fs::read_dir(&cfg.work_dir) {
        for rdir in repo_dirs.flatten() {
            let repo_path = rdir.path();
            if !repo_path.is_dir() {
                continue;
            }
            let Some(repo_name) = rdir.file_name().into_string().ok() else {
                continue;
            };
            prune_repo_worktrees(
                &repo_name,
                &repo_path,
                &active_keys,
                live_cwds,
                now,
                &mut idle_candidates,
                rep,
            );
        }
    }

    rep.bytes_after = dir_size_bytes(&cfg.work_dir);
    trim_worktrees_to_budget(&cfg.work_dir, budget_bytes, &mut idle_candidates, rep);
    Ok(())
}

/// Remove completed/orphaned issue worktrees, clean orphaned `repo.git/.claude/worktrees/*` subagent worktrees
/// (holding any with uncommitted or unpushed work in `held`), stale Xcode `DerivedData`, enforce
/// `worktree_budget_gb`, and emit a `disk-warning` event if `work_dir`'s filesystem exceeds 85% capacity.
///
/// `live_cwds` are the working directories of live lanes: they are never removed. Scheduled job worktrees
/// (`job-<name>`) are reused run to run, so only the budget removes them.
pub fn housekeep(cfg: &Config, store: &Store, live_cwds: &[PathBuf], actor: &str) -> Result<HousekeepReport> {
    housekeep_at(cfg, store, Some(live_cwds), actor, SystemTime::now())
}

pub(crate) fn housekeep_with_access(
    cfg: &Config,
    store: StoreAccess<'_>,
    live_cwds: Option<&[PathBuf]>,
    actor: &str,
) -> Result<HousekeepReport> {
    housekeep_at_with_access(cfg, store, live_cwds, actor, SystemTime::now())
}

pub(crate) fn housekeep_at(
    cfg: &Config,
    store: &Store,
    live_cwds: Option<&[PathBuf]>,
    actor: &str,
    now: SystemTime,
) -> Result<HousekeepReport> {
    housekeep_at_with_access(cfg, StoreAccess::Direct(store), live_cwds, actor, now)
}

fn housekeep_at_with_access(
    cfg: &Config,
    store: StoreAccess<'_>,
    live_cwds: Option<&[PathBuf]>,
    actor: &str,
    now: SystemTime,
) -> Result<HousekeepReport> {
    let budget_bytes = cfg.worktree_budget_gb.saturating_mul(1024 * 1024 * 1024);
    let mut rep = HousekeepReport {
        removed_worktrees: Vec::new(),
        bytes_before: 0,
        bytes_after: 0,
        budget_bytes,
        harvested_job_lanes: Vec::new(),
        removed_derived_data: Vec::new(),
        held: Vec::new(),
        disk_used_pct: None,
    };

    if cfg.work_dir.exists() {
        housekeep_work_dir(cfg, store, live_cwds, now, budget_bytes, &mut rep)?;
    }

    if cfg.derived_data_max_age_hours > 0 {
        if let Some(dd_dir) = resolved_derived_data_dir(cfg) {
            rep.removed_derived_data = prune_derived_data(&dd_dir, cfg.derived_data_max_age_hours, now);
        }
    }

    if !rep.removed_worktrees.is_empty() || !rep.removed_derived_data.is_empty() {
        drop(store.with(|s| {
            s.append_event(
                "drover",
                None,
                "housekeep",
                actor,
                &json!({
                    "removed": rep.removed_worktrees.len(),
                    "removed_derived_data": rep.removed_derived_data.len(),
                    "held": rep.held.len(),
                    "bytes_before": rep.bytes_before,
                    "bytes_after": rep.bytes_after,
                }),
            )
        }));
    }

    if let Some(usage) = disk_usage(&cfg.work_dir) {
        rep.disk_used_pct = Some(usage.used_pct);
        if usage.used_pct > DISK_WARNING_THRESHOLD_PCT {
            drop(store.with(|s| Ok(maybe_emit_disk_warning(s, &cfg.work_dir, usage, actor))));
        }
    }

    Ok(rep)
}

fn trim_worktrees_to_budget(
    work_dir: &Path,
    budget_bytes: u64,
    idle_candidates: &mut [(u64, PathBuf, PathBuf)],
    rep: &mut HousekeepReport,
) {
    if budget_bytes == 0 || rep.bytes_after <= budget_bytes {
        return;
    }
    idle_candidates.sort_by_key(|(ts, _, _)| *ts);
    for (_, base_clone, wt_path) in idle_candidates.iter() {
        if rep.bytes_after <= budget_bytes {
            break;
        }
        if remove_worktree_dir(base_clone, wt_path) {
            rep.removed_worktrees.push(wt_path.display().to_string());
            rep.bytes_after = dir_size_bytes(work_dir);
        }
    }
}

/// One job of a repo as `drover jobs ls` shows it: built-ins (`nightly`, `rethink`, `hotspots`) and configured ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub repo: String,
    pub job: String,
    pub kind: String,
    pub interval_secs: u64,
    pub enabled: bool,
    pub builtin: bool,
    /// A ratchet job: `drover ratchet ls` shows its skip line or held values.
    #[serde(default)]
    pub ratchet: bool,
}

/// Every job of one or all repos, with built-in jobs' overrides applied.
pub fn list_jobs(cfg: &Config, repo: Option<&str>) -> Result<Vec<JobInfo>> {
    let targets: Vec<String> = match repo {
        Some(r) => vec![r.to_string()],
        None => cfg.repo.keys().cloned().collect(),
    };
    let mut out = Vec::new();
    for name in &targets {
        let rcfg = cfg.repo(name)?;
        out.push(JobInfo {
            repo: name.clone(),
            job: "nightly".into(),
            kind: "nightly".into(),
            interval_secs: 86_400,
            enabled: rcfg.local_nightly,
            builtin: true,
            ratchet: false,
        });
        for (job, builtin) in [
            (rethink::JOB_NAME, rethink::job_config(rcfg)),
            (hotspots::JOB_NAME, hotspots::job_config(rcfg)),
            (setup_scan::JOB_NAME, setup_scan::job_config(rcfg)),
        ] {
            out.push(JobInfo {
                repo: name.clone(),
                job: job.into(),
                interval_secs: builtin.interval(),
                kind: builtin.kind,
                enabled: builtin.enabled,
                builtin: true,
                ratchet: false,
            });
        }
        for spec in crate::ratchet::job::BUILTIN_JOBS {
            let builtin = crate::ratchet::job::builtin_config(rcfg, spec);
            out.push(JobInfo {
                repo: name.clone(),
                job: spec.name.into(),
                interval_secs: builtin.interval(),
                kind: builtin.kind,
                enabled: builtin.enabled,
                builtin: true,
                ratchet: true,
            });
        }
        for (jname, jcfg) in rcfg.job.iter().filter(|(j, _)| !is_builtin_job(j)) {
            out.push(JobInfo {
                repo: name.clone(),
                job: jname.clone(),
                kind: jcfg.kind.clone(),
                interval_secs: jcfg.interval(),
                enabled: jcfg.enabled,
                builtin: false,
                ratchet: jcfg.ratchet,
            });
        }
    }
    Ok(out)
}

/// Whether `[repo.<r>.job.<name>]` overrides a built-in job rather than configuring an agent or command job.
fn is_builtin_job(name: &str) -> bool {
    name == rethink::JOB_NAME
        || name == hotspots::JOB_NAME
        || name == setup_scan::JOB_NAME
        || crate::ratchet::job::is_builtin(name)
}

/// Run one ratchet job (`speed-app`, `speed-build`, `shrink`, `bug-tests`, `invariants`, or configured
/// `ratchet = true`) and record its `job-<name>` event.
fn run_ratchet_job(
    svc: &DroverService,
    repo: &str,
    rcfg: &RepoConfig,
    jname: &str,
    jcfg: &ScheduledJobConfig,
    actor: &str,
) -> JobRunReport {
    let (status, detail) = crate::ratchet::job::run(svc, repo, rcfg, jname, jcfg, actor)
        .unwrap_or_else(|e| ("error".into(), format!("{e:#}")));
    drop(svc.append_event(
        repo,
        None,
        &format!("job-{jname}"),
        actor,
        &json!({ "kind": jcfg.kind, "status": status, "detail": detail, "ratchet": true }),
    ));
    JobRunReport {
        repo: repo.to_string(),
        job: jname.to_string(),
        status,
        detail,
    }
}

/// Log and report one built-in job run: a run with failed steps is `error`, so it is retried rather than waiting.
fn builtin_report(
    svc: &DroverService,
    repo: &str,
    job: &str,
    actor: &str,
    outcome: Result<(bool, String)>,
) -> JobRunReport {
    let (status, detail) = match outcome {
        Ok((true, summary)) => ("pass".to_string(), summary),
        Ok((false, summary)) => ("error".to_string(), summary),
        Err(e) => ("error".to_string(), e.to_string()),
    };
    drop(svc.append_event(
        repo,
        None,
        &format!("job-{job}"),
        actor,
        &json!({ "kind": job, "status": status, "detail": detail }),
    ));
    JobRunReport {
        repo: repo.to_string(),
        job: job.into(),
        status,
        detail,
    }
}

fn job_is_due(store: &Store, repo: &str, job_name: &str, interval_secs: u64, force: bool) -> bool {
    if force {
        return true;
    }
    let kind = format!("job-{job_name}");
    let now = Store::now_ts();
    match store.last_job_run_ts(repo, &kind) {
        Ok(Some(ts)) => now.saturating_sub(ts) >= i64::try_from(interval_secs).unwrap_or(86_400),
        Ok(None) | Err(_) => true,
    }
}

/// Initial backoff before automatically retrying a failed ratchet job (1 hour).
pub(crate) const RATCHET_ERROR_BACKOFF_SECS: i64 = 3_600;
/// Maximum automatic retry backoff across consecutive failed ratchet runs (1 day).
pub(crate) const RATCHET_ERROR_BACKOFF_MAX_SECS: i64 = 86_400;

/// Whether ratchet job `job_name` is due: completed runs wait out `interval_secs`; failed attempts back off
/// starting at 1 hour (doubling on consecutive errors up to 1 day, capped at `interval_secs`) so broken builds
/// do not hammer every 15-minute tick yet transient failures retry without waiting a full week.
fn ratchet_job_is_due(store: &Store, repo: &str, job_name: &str, interval_secs: u64, force: bool) -> bool {
    ratchet_job_is_due_at(store, repo, job_name, interval_secs, force, Store::now_ts())
}

pub(crate) fn ratchet_job_is_due_at(
    store: &Store,
    repo: &str,
    job_name: &str,
    interval_secs: u64,
    force: bool,
    now: i64,
) -> bool {
    if force {
        return true;
    }
    let kind = format!("job-{job_name}");
    let interval = i64::try_from(interval_secs).unwrap_or(86_400);
    let Ok(hist) = store.job_history(repo, &kind) else {
        return true;
    };
    if let Some(ok_ts) = hist.last_completed_ts {
        if now.saturating_sub(ok_ts) < interval {
            return false;
        }
    }
    if let Some(err_ts) = hist.last_error_ts {
        let shift = hist.consecutive_errors.saturating_sub(1).min(5);
        let backoff = RATCHET_ERROR_BACKOFF_SECS
            .saturating_mul(1_i64 << shift)
            .min(RATCHET_ERROR_BACKOFF_MAX_SECS)
            .min(interval);
        return now.saturating_sub(err_ts) >= backoff;
    }
    true
}

/// Whether `lane` is a scheduled job lane: drover spawns those with issue `0`.
fn is_job_lane(lane: &LaneInfo) -> bool {
    lane.issue == Some(0)
}

/// Scrub and trim the end of a job lane's output for its `lane-ended` event.
fn format_job_tail(cfg: Option<&RepoConfig>, raw_tail: &str) -> String {
    let scrubbed = cfg.map_or_else(|| raw_tail.to_string(), |r| r.scrub(raw_tail));
    let trimmed = scrubbed.trim();
    let skip = trimmed.chars().count().saturating_sub(1200);
    trimmed.chars().skip(skip).collect()
}

/// Reap `lane` if it has been silent past its empty-log startup timeout or `stall_timeout_secs`, returning `true`
/// when it was closed and logged.
fn reap_stalled_job_lane(
    cfg: &Config,
    lanes: &dyn LaneRunner,
    store: StoreAccess<'_>,
    lane: &LaneInfo,
    now: i64,
    actor: &str,
) -> Result<bool> {
    let repo = lane.repo.as_deref().unwrap_or("drover");
    let stall_timeout_secs = cfg
        .repo
        .get(repo)
        .map_or(DEFAULT_STALL_TIMEOUT_SECS, |r| r.stall_timeout_secs);
    if stall_timeout_secs == 0 {
        return Ok(false);
    }
    // Output that can't be read this tick says nothing about progress.
    let Ok(raw_tail) = lanes.read_lane(&lane.name, 120) else {
        return Ok(false);
    };
    let empty_log = raw_tail.trim().is_empty();
    let fp = fingerprint(&lane.state, &raw_tail);
    let watch = store.with(|s| s.lane_watch_observe_job(&lane.name, &fp, now))?;
    let Some(silent_secs) = job_lane_stalled(&watch, now, stall_timeout_secs, empty_log) else {
        return Ok(false);
    };
    if lanes.close_lane(&lane.name).is_err() {
        return Ok(false);
    }
    let tail = format_job_tail(cfg.repo.get(repo), &raw_tail);
    store.with(|s| {
        s.lane_watch_forget(&lane.name)?;
        s.append_event(
            repo,
            None,
            "lane-ended",
            actor,
            &json!({
                "lane": lane.name,
                "job": lane.role,
                "state": lane.state,
                "exit": lane.exit,
                "reason": "stalled",
                "silent_secs": silent_secs,
                "empty_log": empty_log,
                "tail": tail,
            }),
        )
    })?;
    Ok(true)
}

/// Keep the scrubbed job result even when pausing the repo closes the lane.
pub(crate) fn finish_job_lane(
    cfg: Option<&RepoConfig>,
    lanes: &dyn LaneRunner,
    store: StoreAccess<'_>,
    lane: &LaneInfo,
    actor: &str,
) -> Result<bool> {
    let repo = lane.repo.as_deref().unwrap_or("drover");
    let raw = lanes.read_lane(&lane.name, 120).unwrap_or_default();
    if cfg.is_some_and(|r| r.paused) {
        if !close_paused_lane(lanes, repo, lane).unwrap_or(false) {
            return Ok(false);
        }
    } else if lanes.close_lane(&lane.name).is_err() {
        return Ok(false);
    }
    let tail = format_job_tail(cfg, &raw);
    store.with(|s| {
        s.append_event(
            repo,
            None,
            "lane-ended",
            actor,
            &json!({
                "lane": lane.name,
                "job": lane.role,
                "state": lane.state,
                "exit": lane.exit,
                "tail": tail,
            }),
        )
    })?;
    Ok(true)
}

/// Close every finished or stalled scheduled job lane (`issue == 0`) in `listed`, logging a `lane-ended` event
/// with the end of its output (scrubbed of the repo's private names).
///
/// Live job lanes are fingerprinted on every pass: a lane with an empty log past the startup timeout or unchanged
/// output past `stall_timeout_secs` is closed and logged with `reason: "stalled"`. `stall_timeout_secs = 0` turns
/// stall reaping off for that repo. Returns the closed lanes' names. A lane that fails to close is left for the
/// next pass, without an event.
pub(crate) fn harvest_job_lanes(
    cfg: &Config,
    lanes: &dyn LaneRunner,
    store: StoreAccess<'_>,
    listed: &[LaneInfo],
    actor: &str,
) -> Result<Vec<String>> {
    let now = Store::now_ts();
    let live_job_names: Vec<&str> = listed
        .iter()
        .filter(|l| is_job_lane(l) && l.is_live())
        .map(|l| l.name.as_str())
        .collect();
    store.with(|s| s.lane_watch_prune_jobs(&live_job_names))?;

    let mut closed = Vec::new();
    for lane in listed.iter().filter(|l| is_job_lane(l)) {
        let repo = lane.repo.as_deref().unwrap_or("drover");
        let rcfg = cfg.repo.get(repo);
        if rcfg.is_some_and(|r| r.paused) && !paused_candidate(lane, repo) {
            continue;
        }
        if lane.is_live() {
            if reap_stalled_job_lane(cfg, lanes, store, lane, now, actor)? {
                closed.push(lane.name.clone());
            }
            continue;
        }
        if finish_job_lane(rcfg, lanes, store, lane, actor)? {
            closed.push(lane.name.clone());
        }
    }
    Ok(closed)
}

/// Run a configured `cmd` job; when `close_gone = true`, reconcile `{item, report, fleet?}` JSONL lines on stdout.
fn run_cmd_job(
    svc: &DroverService,
    name: &str,
    rcfg: &RepoConfig,
    jname: &str,
    cmd: &str,
    close_gone: bool,
    actor: &str,
) -> (String, String) {
    let worktrees = svc.worktrees();
    let cwd = match worktrees.prepare_job(name, rcfg, jname) {
        Ok(dir) => dir,
        Err(e) => return ("error".into(), e.to_string()),
    };
    if !close_gone {
        return match run_repo_check(rcfg, &cwd, cmd) {
            Ok((true, tail)) => ("pass".into(), tail),
            Ok((false, tail)) => ("fail".into(), tail),
            Err(e) => ("error".into(), e.to_string()),
        };
    }
    match run_repo_command_stdout(rcfg, &cwd, cmd) {
        Ok((true, stdout, _tail)) => {
            let items = match setup_scan::parse_items_jsonl_checked(&stdout) {
                Ok(items) => items,
                Err(e) => return ("error".into(), e.to_string()),
            };
            let sha7 = crate::setup_runner::head_sha7(&cwd);
            match setup_scan::reconcile_items(svc, name, jname, &items, true, &sha7, actor) {
                Ok(rep) if rep.errors.is_empty() => ("pass".into(), rep.summary()),
                Ok(rep) => ("error".into(), rep.summary()),
                Err(e) => ("error".into(), e.to_string()),
            }
        }
        Ok((false, _stdout, tail)) => ("fail".into(), tail),
        Err(e) => ("error".into(), e.to_string()),
    }
}

/// List `(repo, job)` pairs for every enabled ratchet job currently due on unpaused repos.
pub(crate) fn list_due_ratchet_jobs(
    svc: &DroverService,
    force: bool,
    repo: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let cfg_all = svc.config_snapshot()?;
    let targets = cfg_all.target_repos(repo)?;
    let mut due = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        if rcfg.paused && !force {
            continue;
        }
        for (jname, jcfg) in crate::ratchet::job::all_ratchet_jobs(rcfg) {
            if jcfg.enabled && svc.with_store_ro(|s| ratchet_job_is_due(s, &name, &jname, jcfg.interval(), force))? {
                due.push((name.clone(), jname));
            }
        }
    }
    Ok(due)
}

/// Run all due built-in and configured ratchet jobs on unpaused repos.
///
/// Kept separate from [`run_due_non_ratchet_jobs`] so long build/test benchmarks never delay `nightly`, `setup`,
/// `rethink`, `hotspots`, or agent jobs on other repos.
pub(crate) fn run_due_ratchet_jobs(
    svc: &DroverService,
    force: bool,
    repo: Option<&str>,
    actor: &str,
) -> Result<Vec<JobRunReport>> {
    let cfg_all = svc.config_snapshot()?;
    let targets = cfg_all.target_repos(repo)?;
    let mut reports = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        if rcfg.paused && !force {
            continue;
        }
        for (jname, jcfg) in crate::ratchet::job::all_ratchet_jobs(rcfg) {
            if jcfg.enabled && svc.with_store_ro(|s| ratchet_job_is_due(s, &name, &jname, jcfg.interval(), force))? {
                reports.push(run_ratchet_job(svc, &name, rcfg, &jname, &jcfg, actor));
            }
        }
    }
    Ok(reports)
}

/// Run any due non-ratchet jobs (`local_nightly`, `rethink`, `hotspots`, `setup`, and custom non-ratchet jobs)
/// on unpaused repos.
///
/// Finished and stalled job lanes are harvested first. Agent jobs (a `prompt`, no `cmd`) then spawn at most
/// `max_job_lanes` live job lanes per repo: a due job past the cap reports `deferred` and stays due, so the next
/// tick starts it once a slot frees up.
pub(crate) fn run_due_non_ratchet_jobs(
    svc: &DroverService,
    force: bool,
    repo: Option<&str>,
    actor: &str,
) -> Result<Vec<JobRunReport>> {
    let cfg_all = svc.config_snapshot()?;
    let targets = cfg_all.target_repos(repo)?;
    let worktrees = svc.worktrees();

    // `None` when shed can't list lanes: then no agent job spawns, as drover can't tell how many already run.
    let listed = svc.list_lanes(None).ok();
    let harvested: HashSet<String> = match &listed {
        Some(all) => svc
            .harvest_listed_job_lanes(all, actor)
            .unwrap_or_default()
            .into_iter()
            .collect(),
        None => HashSet::new(),
    };
    let live_job_lanes: Option<Vec<LaneInfo>> = listed.map(|all| {
        all.into_iter()
            .filter(|l| is_job_lane(l) && l.is_live() && !harvested.contains(&l.name))
            .collect()
    });

    let mut reports = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        if rcfg.paused && !force {
            continue;
        }
        let repo_job_lanes: Option<Vec<String>> = live_job_lanes.as_ref().map(|all| {
            all.iter()
                .filter(|l| l.repo.as_deref() == Some(name.as_str()))
                .map(|l| l.name.clone())
                .collect()
        });
        let ctx = JobRunCtx {
            svc,
            cfg_all: &cfg_all,
            worktrees,
            name: &name,
            rcfg,
            actor,
        };
        run_repo_non_ratchet_jobs(&ctx, repo_job_lanes, force, &mut reports)?;
    }
    Ok(reports)
}

struct JobRunCtx<'a> {
    svc: &'a DroverService,
    cfg_all: &'a crate::config::Config,
    worktrees: &'a dyn crate::drive::WorktreeManager,
    name: &'a str,
    rcfg: &'a RepoConfig,
    actor: &'a str,
}

impl JobRunCtx<'_> {
    fn is_due(&self, job: &str, interval: u64, force: bool) -> Result<bool> {
        self.svc
            .with_store_ro(|s| job_is_due(s, self.name, job, interval, force))
    }

    fn record_builtin(&self, job: &str, outcome: Result<(bool, String)>, reports: &mut Vec<JobRunReport>) {
        reports.push(builtin_report(self.svc, self.name, job, self.actor, outcome));
    }
}

fn run_repo_non_ratchet_jobs(
    ctx: &JobRunCtx<'_>,
    mut repo_job_lanes: Option<Vec<String>>,
    force: bool,
    reports: &mut Vec<JobRunReport>,
) -> Result<()> {
    if ctx.rcfg.local_nightly && ctx.is_due("nightly", 86_400, force)? {
        reports.push(run_local_nightly_job(ctx));
    }
    let rethink_job = crate::rethink::job_config(ctx.rcfg);
    if rethink_job.enabled && ctx.is_due(rethink::JOB_NAME, rethink_job.interval(), force)? {
        let out = ctx
            .svc
            .run_rethink(ctx.name, ctx.actor)
            .map(|r| (r.errors.is_empty(), r.summary()));
        ctx.record_builtin(rethink::JOB_NAME, out, reports);
    }
    let hotspots_job = hotspots::job_config(ctx.rcfg);
    if hotspots_job.enabled && ctx.is_due(hotspots::JOB_NAME, hotspots_job.interval(), force)? {
        let out = ctx
            .svc
            .run_hotspots(ctx.name)
            .map(|r| (r.errors.is_empty(), r.summary()));
        ctx.record_builtin(hotspots::JOB_NAME, out, reports);
    }
    let setup_job = setup_scan::job_config(ctx.rcfg);
    if setup_job.enabled && ctx.is_due(setup_scan::JOB_NAME, setup_job.interval(), force)? {
        let out = ctx
            .svc
            .run_setup(ctx.name, setup_job.close_gone(), ctx.actor)
            .map(|r| (r.errors.is_empty(), r.summary()));
        ctx.record_builtin(setup_scan::JOB_NAME, out, reports);
    }
    for (jname, jcfg) in &ctx.rcfg.job {
        if jcfg.enabled && !is_builtin_job(jname) && !jcfg.ratchet && ctx.is_due(jname, jcfg.interval(), force)? {
            reports.push(run_custom_non_ratchet_job(ctx, jname, jcfg, &mut repo_job_lanes));
        }
    }
    Ok(())
}

fn run_local_nightly_job(ctx: &JobRunCtx<'_>) -> JobRunReport {
    let res = (|| -> Result<(bool, String)> {
        let cwd = ctx.worktrees.prepare_job(ctx.name, ctx.rcfg, "nightly")?;
        let conv = RepoConventions::load(&cwd);
        let cmd = ctx
            .rcfg
            .nightly_cmd
            .clone()
            .or_else(|| {
                conv.resolve_check_cmd(ctx.rcfg.check_cmd.as_deref(), &cwd).map(|c| {
                    let gk_cmd = crate::needs::gatekeeper_check_cmd();
                    if c == gk_cmd {
                        format!("{gk_cmd} --all")
                    } else {
                        c
                    }
                })
            })
            .unwrap_or_else(|| "true".into());
        run_repo_check(ctx.rcfg, &cwd, &cmd)
    })();
    let (status, detail, payload) = match res {
        Ok((true, tail)) => (
            "pass",
            "nightly checks green".into(),
            json!({ "ok": true, "tail": tail }),
        ),
        Ok((false, tail)) => {
            drop(ctx.svc.create_issue(
                ctx.name,
                &format!("nightly: {} checks failed", ctx.name),
                &format!(
                    "Automated `local_nightly` check failed on `{}`:\n\n```\n{tail}\n```",
                    ctx.rcfg.integration
                ),
                &["nightly".into(), "bug".into()],
                false,
                ctx.actor,
            ));
            let payload = json!({ "ok": false, "tail": tail });
            ("fail", tail, payload)
        }
        Err(e) => {
            let msg = e.to_string();
            let payload = json!({ "ok": false, "error": msg });
            ("error", msg, payload)
        }
    };
    drop(ctx.svc.append_event(ctx.name, None, "job-nightly", ctx.actor, &payload));
    JobRunReport {
        repo: ctx.name.to_string(),
        job: "nightly".into(),
        status: status.into(),
        detail,
    }
}

fn run_custom_non_ratchet_job(
    ctx: &JobRunCtx<'_>,
    jname: &str,
    jcfg: &ScheduledJobConfig,
    repo_job_lanes: &mut Option<Vec<String>>,
) -> JobRunReport {
    let (status, detail) = if let Some(cmd) = &jcfg.cmd {
        run_cmd_job(ctx.svc, ctx.name, ctx.rcfg, jname, cmd, jcfg.close_gone(), ctx.actor)
    } else {
        let lane_name = format!("drv-{}-job-{jname}", ctx.name);
        if let Some(wait) = job_lane_wait(repo_job_lanes.as_deref(), &lane_name, ctx.rcfg.max_job_lanes) {
            return JobRunReport {
                repo: ctx.name.to_string(),
                job: jname.to_string(),
                status: "deferred".into(),
                detail: wait,
            };
        }
        spawn_custom_agent_job(ctx, jname, jcfg, &lane_name, repo_job_lanes)
    };
    drop(ctx.svc.append_event(
        ctx.name,
        None,
        &format!("job-{jname}"),
        ctx.actor,
        &json!({ "kind": jcfg.kind, "status": status, "detail": detail }),
    ));
    JobRunReport {
        repo: ctx.name.to_string(),
        job: jname.to_string(),
        status,
        detail,
    }
}

fn spawn_custom_agent_job(
    ctx: &JobRunCtx<'_>,
    jname: &str,
    jcfg: &ScheduledJobConfig,
    lane_name: &str,
    repo_job_lanes: &mut Option<Vec<String>>,
) -> (String, String) {
    let prompt = jcfg.prompt.clone().unwrap_or_else(|| {
        format!(
            "Run scheduled `{}` job (`{}`) for repository `{}` on `{}`. File clear, actionable Anvil issues for real findings and exit cleanly.",
            jname, jcfg.kind, ctx.name, ctx.rcfg.integration
        )
    });
    let (agent, model, effort) = resolve_job_agent(ctx.rcfg, jcfg);
    let accounts = LaneAccounts {
        default: ctx.cfg_all.default_account.as_deref(),
        rotation: &ctx.cfg_all.accounts,
    };
    let spawn_res = ctx.worktrees.prepare_job(ctx.name, ctx.rcfg, jname).and_then(|cwd| {
        let mcp_servers = lane_mcp_servers(&cwd, &ctx.rcfg.mcp)?;
        let account = ctx
            .svc
            .with_store(|s| accounts.for_spawn(StoreAccess::Direct(s), &agent, ctx.rcfg.account.as_deref()))?;
        ctx.svc.spawn_job_lane(&SpawnSpec {
            name: lane_name.to_string(),
            repo: ctx.name.to_string(),
            issue: 0,
            role: jname.to_string(),
            cwd,
            agent,
            model,
            effort,
            account,
            prompt,
            env: ctx.rcfg.lane_env(),
            mcp_servers,
        })
    });
    match spawn_res {
        Ok(lane) => {
            let now = Store::now_ts();
            let fp = fingerprint(&lane.state, "");
            drop(ctx.svc.with_store(|s| {
                s.lane_watch_forget(&lane.name)?;
                let _ = s.lane_watch_observe_job(&lane.name, &fp, now)?;
                Ok(())
            }));
            if let Some(running) = repo_job_lanes.as_mut() {
                running.push(lane.name.clone());
            }
            ("spawned".into(), lane.name)
        }
        Err(e) => ("error".into(), format!("{e:#}")),
    }
}

/// Agent, model and effort for a scheduled job lane: uses the repo's configured `agent` / `model` / `effort`
/// unless the job explicitly overrides them. When a job overrides `agent` to a different agent without setting
/// `model`, the repo's `model` is not carried over so an incompatible model is never passed to the override agent.
fn resolve_job_agent(rcfg: &RepoConfig, jcfg: &ScheduledJobConfig) -> (String, Option<String>, Option<String>) {
    let job_agent = jcfg.agent.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let (agent, model) = match job_agent {
        Some(a) if a != rcfg.agent => (a.to_string(), jcfg.model.clone()),
        Some(a) => (a.to_string(), jcfg.model.clone().or_else(|| rcfg.model.clone())),
        None => (rcfg.agent.clone(), jcfg.model.clone().or_else(|| rcfg.model.clone())),
    };
    let effort = jcfg.effort.clone().or_else(|| rcfg.effort.clone());
    (agent, model, effort)
}

/// Why agent job lane `lane_name` must wait, or `None` when it may spawn now. `running` lists the repo's live job
/// lanes (`None`: unknown, as when shed can't list them). A job whose previous lane is still live always waits:
/// spawning it again would replace that lane mid-run.
fn job_lane_wait(running: Option<&[String]>, lane_name: &str, max_job_lanes: usize) -> Option<String> {
    let Some(running) = running else {
        return Some("shed lane listing failed; not spawning job lanes blind".into());
    };
    if running.iter().any(|l| l == lane_name) {
        return Some(format!("previous lane {lane_name} is still running"));
    }
    if running.len() >= max_job_lanes {
        return Some(format!(
            "{} of {max_job_lanes} job lane(s) running ({}); starting next tick",
            running.len(),
            running.join(", ")
        ));
    }
    None
}

/// Generate `~/.config/drover/backup/litestream.yml` replicating `drover.db` + `extra_dbs` (e.g. `anvil.db`) to R2.
pub fn write_litestream_config(cfg: &Config) -> Result<PathBuf> {
    let b = cfg
        .backup
        .as_ref()
        .ok_or_else(|| anyhow!("no [backup] section configured in drover.toml"))?;
    let out_path = home_dir().join(".config/drover/backup/litestream.yml");
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut dbs: Vec<(PathBuf, String)> = vec![(cfg.state_db.clone(), "drover-stream".into())];
    for extra in &b.extra_dbs {
        let p = expand_tilde(extra);
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("extra").to_string();
        dbs.push((p, format!("{stem}-stream")));
    }

    let mut yml = String::from(
        "# Generated by `drover backup install`; `drover backup stream` injects R2 + SSE-C keys via env only.\ndbs:\n",
    );
    for (db_path, prefix) in dbs {
        yml.push_str(&format!(
            "  - path: \"{}\"\n    truncate-page-n: 25450\n    replica:\n      type: s3\n      bucket: \"{}\"\n      path: {}\n      endpoint: \"{}\"\n      region: auto\n      force-path-style: true\n      sync-interval: {}\n      sse-customer-algorithm: AES256\n      sse-customer-key: ${{DROVER_BACKUP_SSE_C_KEY}}\n",
            db_path.display(),
            b.bucket,
            prefix,
            b.endpoint,
            b.sync_interval,
        ));
    }
    std::fs::write(&out_path, yml)?;
    Ok(out_path)
}

/// Run `litestream replicate` with R2 and SSE-C secrets injected only in the child environment.
pub fn run_backup_stream(cfg: &Config) -> Result<()> {
    let b = cfg
        .backup
        .as_ref()
        .ok_or_else(|| anyhow!("no [backup] section configured in drover.toml"))?;
    let cfg_file = write_litestream_config(cfg)?;
    let read_secret = |p: &Path| -> Result<String> {
        let expanded = expand_tilde(p);
        let s = std::fs::read_to_string(&expanded)
            .with_context(|| format!("reading backup secret {}", expanded.display()))?;
        let t = s.trim().to_string();
        if t.is_empty() {
            return Err(anyhow!("backup secret {} is empty", expanded.display()));
        }
        Ok(t)
    };
    let access_key = read_secret(&b.access_key_file)?;
    let secret_key = read_secret(&b.secret_key_file)?;
    let ssec_key = read_secret(&b.ssec_key_file)?;

    let mut backoff = Duration::from_secs(2);
    loop {
        let status = Command::new("litestream")
            .args(["replicate", "-config", &cfg_file.to_string_lossy()])
            .env("LITESTREAM_ACCESS_KEY_ID", &access_key)
            .env("LITESTREAM_SECRET_ACCESS_KEY", &secret_key)
            .env("DROVER_BACKUP_SSE_C_KEY", &ssec_key)
            .status()
            .context("spawning litestream replicate")?;
        if status.success() {
            return Ok(());
        }
        eprintln!("litestream exited ({status}); restarting in {}s", backoff.as_secs());
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}
