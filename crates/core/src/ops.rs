#![allow(
    clippy::print_stderr,
    reason = "backup supervisor prints litestream backoff to stderr"
)]

use crate::clean::worktree_hold;
use crate::config::{
    expand_tilde, home_dir, Config, MirrorConfig, ProviderKind, RepoConfig, ScheduledJobConfig,
    DEFAULT_STALL_TIMEOUT_SECS,
};
use crate::db::{JobHistory, Store, StoreAccess};
use crate::disk::{issue_number, real_dir, Inventory};
use crate::host::anvil::AnvilHost;
use crate::liveness::{fingerprint, job_lane_stalled, LaneAccounts};
use crate::model::{EventRecord, LaneInfo};
use crate::ratchet::recipe::Better;
use crate::repo_ctx::RepoConventions;
use crate::service::DroverService;
use crate::shed::{close_paused_lane, lane_mcp_servers, paused_candidate, LaneRunner, SpawnSpec};
use crate::worktree::{run_repo_check, run_repo_command_stdout};
use crate::{hotspots, rethink, setup_scan};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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
    /// Relative paths to ignored Cargo scratch removed to restore the free-space reserve.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_caches: Vec<String>,
    /// A remaining block on heavy starts, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_wait: Option<String>,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub budget_bytes: u64,
    /// Finished scheduled job lanes closed by this pass.
    #[serde(default)]
    pub harvested_job_lanes: Vec<String>,
    /// Stale Xcode `DerivedData` subdirectories removed by this pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_derived_data: Vec<String>,
    /// Worktrees kept because they have uncommitted or unpushed work (or unreadable git state).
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

/// Whether the configured clone path is a readable bare repository (not missing, not a working tree).
fn is_bare_repo(repo_cfg: &RepoConfig) -> bool {
    Command::new("git")
        .args([
            "--git-dir",
            &repo_cfg.resolved_clone_url(),
            "rev-parse",
            "--is-bare-repository",
        ])
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"true")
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

/// Push configured mirrors for one or all attached Anvil repos (with leak check).
pub fn sync_mirrors(svc: &DroverService, repo: Option<&str>, actor: &str) -> Result<Vec<MirrorSyncResult>> {
    let (cfg_all, schedule) = svc.scheduling_snapshot()?;
    let targets = schedule.mirror_sync.targets(&cfg_all, repo, |rcfg| {
        !rcfg.mirror.is_empty() && rcfg.provider == ProviderKind::Anvil
    })?;
    let mut results = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        let ah = AnvilHost::from_config(rcfg)?;
        // Batched mirrors have no inline push to fall back on, so an unreadable source must surface as a failure.
        let unreadable = rcfg.batch_mirrors && !is_bare_repo(rcfg);
        for m in &rcfg.mirror {
            for br in resolve_mirror_branches(rcfg, &m.branch) {
                let Some(pushed) = push_branch(svc, &name, rcfg, &ah, m, &br, unreadable)? else {
                    continue;
                };
                let (kind, ok, detail) = match pushed {
                    Ok(sha) => ("mirror-pushed", true, sha),
                    Err(error) => ("mirror-failed", false, error.to_string()),
                };
                let event = if ok {
                    json!({"remote_url":m.remote_url,"branch":br,"sha":detail,"leak_check":m.leak_check})
                } else {
                    json!({"remote_url":m.remote_url,"branch":br,"error":detail})
                };
                drop(svc.append_event(&name, None, kind, actor, &event));
                results.push(MirrorSyncResult {
                    repo: name.clone(),
                    remote_url: m.remote_url.clone(),
                    branch: br,
                    ok,
                    detail,
                });
            }
        }
    }
    Ok(results)
}

/// Push one mirror branch, or `None` when there is nothing to push (no local ref yet, or a current receipt).
fn push_branch(
    svc: &DroverService,
    name: &str,
    rcfg: &RepoConfig,
    ah: &AnvilHost,
    m: &MirrorConfig,
    br: &str,
    unreadable: bool,
) -> Result<Option<Result<String>>> {
    if unreadable {
        let url = rcfg.resolved_clone_url();
        return Ok(Some(Err(anyhow!(
            "batched mirror source {url} is not a readable bare repository"
        ))));
    }
    let Some(head_sha) = bare_branch_sha(rcfg, br) else {
        return Ok(None);
    };
    let tip = crate::db::outbound::MirrorTip {
        repo: name,
        remote: &m.remote_url,
        branch: br,
        require_scan: rcfg.outbound_ci.as_ref().is_some_and(|r| r.enabled) && m.leak_check,
    };
    if svc
        .with_read_store(|s| s.last_mirror_tip(&tip, Store::now_ts()))?
        .as_deref()
        == Some(head_sha.as_str())
    {
        return Ok(None);
    }
    Ok(Some(ah.trigger_mirror(&m.remote_url, br, m.leak_check).and_then(
        |sha| {
            if rcfg.batch_mirrors {
                crate::outbound::confirm_tip(&head_sha, &sha)?;
            }
            Ok(sha)
        },
    )))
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

pub(crate) fn dir_size_bytes(path: &Path) -> u64 {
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
pub(crate) fn worktree_gitdir(wt_path: &Path) -> Option<PathBuf> {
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
    let parent = base_clone.join(".claude");
    let root = parent.join("worktrees");
    if !real_dir(&parent) || !real_dir(&root) {
        return Vec::new();
    }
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
        crate::git::ok(base_clone, &["worktree", "prune"]);
    }
}

pub(crate) fn remove_worktree_dir(base_clone: &Path, wt: &Path) -> bool {
    if base_clone.exists() {
        crate::git::ok(base_clone, &["worktree", "remove", "--force", &wt.to_string_lossy()]);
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

pub(crate) fn disk_usage(path: &Path) -> Option<DiskUsage> {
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

#[derive(Clone, Copy)]
pub(crate) enum Eviction {
    Budget,
    Orphan(u64),
    Har(u64),
    Subagent,
}

impl Eviction {
    pub(crate) fn remove(self, base: &Path, path: &Path) -> bool {
        match self {
            Self::Har(_) => crate::har::is_verified_issue_har_dir(path) && std::fs::remove_dir_all(path).is_ok(),
            Self::Subagent | Self::Budget | Self::Orphan(_) => evict_idle_worktree(base, path),
        }
    }
}

type Evict<'a> = dyn FnMut(&Path, &Path, Eviction) -> bool + 'a;

fn prune_claude_worktrees(
    repo_name: &str,
    repo_path: &Path,
    base_clone: &Path,
    live_cwds: &[PathBuf],
    now: SystemTime,
    evict: &mut Evict<'_>,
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
        if evict(base_clone, &wt_path, Eviction::Subagent) {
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
    repo: &str,
    name: &str,
    har_path: &Path,
    inventory: &Inventory,
    evict: &mut Evict<'_>,
    rep: &mut HousekeepReport,
) {
    let Some(issue_num) = crate::har::issue_har_owner_number(name) else {
        return;
    };
    let owner = format!("issue-{issue_num}");
    let path = har_path.with_file_name(&owner);
    // An existing owner's captures are removed with it, never while that worktree is held.
    if matches!(path.try_exists(), Ok(false))
        && !inventory.in_use(&path, &owner)
        && evict(&path.with_file_name("repo.git"), har_path, Eviction::Har(issue_num))
    {
        rep.removed_worktrees.push(format!("{repo}/{name}"));
    }
}

/// Unlike an explicitly requested clean, automatic eviction must also respect Git's last-minute refusal.
pub(crate) fn evict_idle_worktree(bare: &Path, wt: &Path) -> bool {
    let Some(_locks) = crate::disk::checkout_locks(wt) else {
        return false;
    };
    let removed = crate::git::ok(bare, &["worktree", "remove", &wt.to_string_lossy()]);
    if removed && crate::har::is_issue_worktree_dir(wt) {
        let har = crate::har::default_har_dir(wt);
        if crate::har::is_verified_issue_har_dir(&har) {
            drop(std::fs::remove_dir_all(har));
        }
    }
    removed
}

fn prune_repo_worktrees(
    repo_path: &Path,
    inventory: &Inventory,
    now: SystemTime,
    idle_candidates: &mut Vec<(u64, PathBuf, PathBuf)>,
    evict: &mut Evict<'_>,
    rep: &mut HousekeepReport,
) {
    let Some(repo_name) = repo_path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let base_clone = repo_path.join("repo.git");
    let Ok(wts) = std::fs::read_dir(repo_path) else { return };
    for wt_entry in wts.flatten() {
        let wt_path = wt_entry.path();
        let Ok(name) = wt_entry.file_name().into_string() else {
            continue;
        };
        if !wt_entry.file_type().is_ok_and(|ty| ty.is_dir()) || inventory.in_use(&wt_path, &name) {
            continue;
        }
        if let Some(issue) = issue_number(&name) {
            if !inventory.active.contains(&(repo_name.to_string(), issue)) {
                let target = format!("{repo_name}/{name}");
                if let Some(why) = inventory.hold(&base_clone, &wt_path) {
                    rep.held.push(HeldWorktree { target, why });
                } else if evict(&base_clone, &wt_path, Eviction::Orphan(issue)) {
                    rep.removed_worktrees.push(target);
                }
                continue;
            }
        } else if !name.starts_with("job-") {
            prune_orphan_har_dir(repo_name, &name, &wt_path, inventory, evict, rep);
            continue;
        }
        idle_candidates.push((mtime_secs(&wt_path), base_clone.clone(), wt_path));
    }
    if real_dir(&base_clone) {
        prune_claude_worktrees(repo_name, repo_path, &base_clone, &inventory.protected, now, evict, rep);
    }
}

fn housekeep_work_dir(
    cfg: &Config,
    store: StoreAccess<'_>,
    live_cwds: Option<&[PathBuf]>,
    now: SystemTime,
    budget_bytes: u64,
    evict: &mut Evict<'_>,
    rep: &mut HousekeepReport,
) -> Result<()> {
    rep.bytes_before = dir_size_bytes(&cfg.work_dir);
    let Some(paths) = live_cwds else {
        rep.bytes_after = rep.bytes_before;
        return Ok(());
    };
    let inventory = Inventory::load(cfg, store, paths.to_vec())?;

    let mut idle_candidates: Vec<(u64, PathBuf, PathBuf)> = Vec::new();
    if let Ok(repo_dirs) = std::fs::read_dir(&cfg.work_dir) {
        for rdir in repo_dirs.flatten() {
            let repo_path = rdir.path();
            if !real_dir(&repo_path) {
                continue;
            }
            let Some(repo_name) = rdir.file_name().into_string().ok() else {
                continue;
            };
            if repo_name.starts_with('.') {
                continue;
            }
            prune_repo_worktrees(&repo_path, &inventory, now, &mut idle_candidates, evict, rep);
        }
    }

    rep.bytes_after = dir_size_bytes(&cfg.work_dir);
    trim_worktrees_to_budget(
        &cfg.work_dir,
        budget_bytes,
        &mut idle_candidates,
        &inventory,
        evict,
        rep,
    );
    Ok(())
}

/// Remove completed/orphaned issue worktrees, clean orphaned `repo.git/.claude/worktrees/*` subagent worktrees
/// (holding any with uncommitted or unpushed work in `held`), stale Xcode `DerivedData`, enforce
/// `worktree_budget_gb`, and emit a `disk-warning` event if `work_dir`'s filesystem exceeds 85% capacity.
///
/// `live_cwds` are the working directories of live lanes and active in-process jobs: they are never removed.
/// Scheduled job worktrees (`job-<name>`) are reused run to run, so only the budget removes them.
pub fn housekeep(cfg: &Config, store: &Store, live_cwds: &[PathBuf], actor: &str) -> Result<HousekeepReport> {
    housekeep_at(cfg, store, Some(live_cwds), actor, SystemTime::now())
}

pub(crate) fn housekeep_with_access(
    cfg: &Config,
    store: StoreAccess<'_>,
    live_cwds: Option<&[PathBuf]>,
    budget_bytes_override: Option<u64>,
    evict: &mut Evict<'_>,
    actor: &str,
) -> Result<HousekeepReport> {
    housekeep_at_with_access(
        cfg,
        store,
        live_cwds,
        budget_bytes_override,
        evict,
        actor,
        SystemTime::now(),
    )
}

pub(crate) fn housekeep_at(
    cfg: &Config,
    store: &Store,
    live_cwds: Option<&[PathBuf]>,
    actor: &str,
    now: SystemTime,
) -> Result<HousekeepReport> {
    housekeep_probed(cfg, store, live_cwds, actor, now, &mut || disk_usage(&cfg.work_dir))
}

pub(crate) fn housekeep_probed(
    cfg: &Config,
    store: &Store,
    live_cwds: Option<&[PathBuf]>,
    actor: &str,
    now: SystemTime,
    probe: &mut dyn FnMut() -> Option<DiskUsage>,
) -> Result<HousekeepReport> {
    let mut evict = |base: &Path, wt: &Path, kind: Eviction| kind.remove(base, wt);
    let access = StoreAccess::Direct(store);
    let pressure = crate::disk::maintain_with(cfg, access, actor, || live_cwds.map(<[PathBuf]>::to_vec), &mut *probe);
    let mut report = housekeep_at_with_access(cfg, access, live_cwds, None, &mut evict, actor, now)?;
    report.removed_caches = pressure.removed;
    report.disk_wait = crate::disk::settle(cfg, pressure.wait, probe);
    record_housekeep(access, actor, &report, false, live_cwds.is_some())?;
    Ok(report)
}

fn housekeep_at_with_access(
    cfg: &Config,
    store: StoreAccess<'_>,
    live_cwds: Option<&[PathBuf]>,
    budget_bytes_override: Option<u64>,
    evict: &mut Evict<'_>,
    actor: &str,
    now: SystemTime,
) -> Result<HousekeepReport> {
    let budget_bytes =
        budget_bytes_override.unwrap_or_else(|| cfg.worktree_budget_gb.saturating_mul(1024 * 1024 * 1024));
    let mut rep = HousekeepReport {
        removed_worktrees: Vec::new(),
        removed_caches: Vec::new(),
        disk_wait: None,
        bytes_before: 0,
        bytes_after: 0,
        budget_bytes,
        harvested_job_lanes: Vec::new(),
        removed_derived_data: Vec::new(),
        held: Vec::new(),
        disk_used_pct: None,
    };

    if real_dir(&cfg.work_dir) {
        housekeep_work_dir(cfg, store, live_cwds, now, budget_bytes, evict, &mut rep)?;
    }

    if cfg.derived_data_max_age_hours > 0 {
        if let Some(dd_dir) = resolved_derived_data_dir(cfg) {
            rep.removed_derived_data = prune_derived_data(&dd_dir, cfg.derived_data_max_age_hours, now);
        }
    }

    if let Some(usage) = disk_usage(&cfg.work_dir) {
        rep.disk_used_pct = Some(usage.used_pct);
        if usage.used_pct > DISK_WARNING_THRESHOLD_PCT {
            drop(store.with(|s| Ok(maybe_emit_disk_warning(s, &cfg.work_dir, usage, actor))));
        }
    }

    Ok(rep)
}

/// The last recorded pass survives a service restart. A deferred pass has a shorter cooldown.
pub(crate) fn housekeep_due(store: &Store, now: i64) -> Result<bool> {
    let events = store.list_events(Some("drover"), None, &["housekeep".into()], 1)?;
    let Some(last) = events.first() else {
        return Ok(true);
    };
    let interval = match last.data.get("outcome").and_then(serde_json::Value::as_str) {
        Some("busy" | "inventory-unavailable") => 300,
        _ => 3600,
    };
    Ok(last.ts > now || now.saturating_sub(last.ts) >= interval)
}

/// One summary per periodic pass, never one event per held checkout. Coalesce repeated empty
/// passes (including retries from separate clients) while always recording actual removals and
/// any pass whose disk pressure became unresolved or resolved since the last summary.
pub(crate) fn record_housekeep(
    store: StoreAccess<'_>,
    actor: &str,
    rep: &HousekeepReport,
    busy: bool,
    listed: bool,
) -> Result<()> {
    let changed =
        !rep.removed_worktrees.is_empty() || !rep.removed_derived_data.is_empty() || !rep.removed_caches.is_empty();
    let outcome = if busy {
        "busy"
    } else if !listed {
        "inventory-unavailable"
    } else if !rep.held.is_empty() || (rep.budget_bytes > 0 && rep.bytes_after > rep.budget_bytes) {
        "held"
    } else if rep.disk_wait.is_some() {
        "low-disk"
    } else if changed {
        "reclaimed"
    } else {
        "no-op"
    };
    store.with(|s| {
        if !changed
            && s.list_events(Some("drover"), None, &["housekeep".into()], 1)?
                .first()
                .is_some_and(|last| {
                    last.data.get("outcome").and_then(serde_json::Value::as_str) == Some(outcome)
                        && last.data.get("disk_wait").is_some_and(|w| !w.is_null()) == rep.disk_wait.is_some()
                        && (0..300).contains(&Store::now_ts().saturating_sub(last.ts))
                })
        {
            return Ok(());
        }
        s.append_event(
            "drover",
            None,
            "housekeep",
            actor,
            &json!({
                "outcome": outcome,
                "removed": rep.removed_worktrees.len(),
                "removed_caches": rep.removed_caches.len(),
                "removed_derived_data": rep.removed_derived_data.len(),
                "held": rep.held.len(),
                "disk_wait": rep.disk_wait,
                "budget_bytes": rep.budget_bytes,
                "bytes_before": rep.bytes_before,
                "bytes_after": rep.bytes_after,
            }),
        )?;
        Ok(())
    })
}

fn trim_worktrees_to_budget(
    work_dir: &Path,
    budget_bytes: u64,
    idle_candidates: &mut [(u64, PathBuf, PathBuf)],
    inventory: &Inventory,
    evict: &mut Evict<'_>,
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
        let target = wt_path.strip_prefix(work_dir).unwrap_or(wt_path).display().to_string();
        if let Some(why) = inventory.hold(base_clone, wt_path) {
            rep.held.push(HeldWorktree { target, why });
            continue;
        }
        // Eviction also drops sibling HAR captures and Git admin files, so measure what is actually left.
        if evict(base_clone, wt_path, Eviction::Budget) {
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
            job: NIGHTLY_JOB_NAME.into(),
            kind: NIGHTLY_JOB_NAME.into(),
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

/// Reserved built-in name for the repo-level `local_nightly` check job.
pub(crate) const NIGHTLY_JOB_NAME: &str = "nightly";

/// Job names reserved because `job-<name>` is an internal drover event kind rather than a per-job run log.
pub(crate) const RESERVED_EVENT_JOB_NAMES: &[&str] = &["skipped", "ratchet", "harvest-failed"];

/// Whether `name` is reserved for an internal `job-<name>` drover event kind.
#[must_use]
pub(crate) fn is_reserved_event_job_name(name: &str) -> bool {
    RESERVED_EVENT_JOB_NAMES.contains(&name)
}

/// Whether `name` is one of the built-in non-ratchet jobs (`nightly`, `rethink`, `hotspots`, `setup`).
pub(crate) fn is_builtin_non_ratchet_job(name: &str) -> bool {
    name == NIGHTLY_JOB_NAME || name == rethink::JOB_NAME || name == hotspots::JOB_NAME || name == setup_scan::JOB_NAME
}

/// Whether `name` is any reserved built-in job name (non-ratchet or ratchet).
pub(crate) fn is_builtin_job(name: &str) -> bool {
    is_builtin_non_ratchet_job(name) || crate::ratchet::job::is_builtin(name)
}

/// All built-in job names present on every repo (non-ratchet and ratchet).
pub(crate) fn builtin_job_names() -> Vec<&'static str> {
    let mut names = vec![
        NIGHTLY_JOB_NAME,
        rethink::JOB_NAME,
        hotspots::JOB_NAME,
        setup_scan::JOB_NAME,
    ];
    names.extend(crate::ratchet::job::BUILTIN_JOBS.iter().map(|b| b.name));
    names
}

/// Whether an event is a ratchet quiet-skip record (`job-skipped` with `{"job": ..., "why": ...}`) rather than
/// a completed run event of a job named `skipped`.
#[must_use]
pub(crate) fn is_ratchet_job_skipped_event(kind: &str, data: &Value) -> bool {
    kind == crate::ratchet::store::JOB_SKIPPED
        && data.get("status").is_none()
        && data.get("ok").is_none()
        && data.get("error").is_none()
        && data.get("job").and_then(Value::as_str).is_some()
}

/// One held ratchet metric reported in [`JobStatus::metrics`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RatchetMetricStatus {
    pub name: String,
    pub value: f64,
    pub prev_value: Option<f64>,
    pub unit: String,
    pub better: Better,
    pub slipped: bool,
}

/// Read-only status of one scheduled or ratchet job returned by `GET /api/v1/jobs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobStatus {
    pub repo: String,
    pub job: String,
    pub kind: String,
    pub builtin: bool,
    pub ratchet: bool,
    pub enabled: bool,
    pub repo_paused: bool,
    pub interval_secs: u64,
    pub last_run_at: Option<i64>,
    pub next_run_at: i64,
    pub due: bool,
    /// One of `"running"`, `"ok"`, `"error"`, `"skipped"`, or `"never"`.
    pub status: String,
    pub last_summary: Option<String>,
    pub skip_reason: Option<String>,
    pub active_lane: Option<String>,
    pub open_issue: Option<u64>,
    pub metrics: Vec<RatchetMetricStatus>,
}

/// Concrete dispatch target for a single named `(repo, job)`.
#[derive(Debug, Clone)]
pub(crate) enum ResolvedJob {
    Nightly,
    Rethink(ScheduledJobConfig),
    Hotspots(ScheduledJobConfig),
    Setup(ScheduledJobConfig),
    Ratchet(ScheduledJobConfig),
    Custom(ScheduledJobConfig),
}

impl ResolvedJob {
    pub(crate) fn is_ratchet(&self) -> bool {
        matches!(self, Self::Ratchet(_))
    }

    pub(crate) fn is_agent_job(&self) -> bool {
        matches!(self, Self::Custom(jcfg) if jcfg.cmd.is_none())
    }
}

/// Resolve one named job on `rcfg` (matching [`list_jobs`] 1-to-1).
pub(crate) fn resolve_job(rcfg: &RepoConfig, job: &str) -> Option<ResolvedJob> {
    if job == NIGHTLY_JOB_NAME {
        return Some(ResolvedJob::Nightly);
    }
    if job == rethink::JOB_NAME {
        return Some(ResolvedJob::Rethink(rethink::job_config(rcfg)));
    }
    if job == hotspots::JOB_NAME {
        return Some(ResolvedJob::Hotspots(hotspots::job_config(rcfg)));
    }
    if job == setup_scan::JOB_NAME {
        return Some(ResolvedJob::Setup(setup_scan::job_config(rcfg)));
    }
    if let Some(spec) = crate::ratchet::job::BUILTIN_JOBS.iter().find(|b| b.name == job) {
        return Some(ResolvedJob::Ratchet(crate::ratchet::job::builtin_config(rcfg, spec)));
    }
    let jcfg = rcfg.job.get(job)?;
    if jcfg.ratchet {
        Some(ResolvedJob::Ratchet(jcfg.clone()))
    } else {
        Some(ResolvedJob::Custom(jcfg.clone()))
    }
}

/// Shed lane name for scheduled job `(repo, job)`.
#[must_use]
pub(crate) fn job_lane_name(repo: &str, job: &str) -> String {
    format!("drv-{repo}-job-{job}")
}

pub(crate) fn lane_matches_job(lane: &LaneInfo, expected: &str, repo: &str, job: &str) -> bool {
    if lane.issue.is_some_and(|n| n != 0) {
        return false;
    }
    if lane.repo.as_deref().is_some_and(|r| r != repo) {
        return false;
    }
    if is_job_lane(lane) && lane.role.as_deref().is_some_and(|r| r != job) {
        return false;
    }
    lane.name == expected
        || (is_job_lane(lane) && lane.repo.as_deref() == Some(repo) && lane.role.as_deref() == Some(job))
}

fn matching_job_lane<'a>(lanes: &'a [LaneInfo], repo: &str, job: &str) -> Option<&'a LaneInfo> {
    let expected = job_lane_name(repo, job);
    lanes
        .iter()
        .find(|l| l.is_live() && lane_matches_job(l, &expected, repo, job))
        .or_else(|| lanes.iter().find(|l| lane_matches_job(l, &expected, repo, job)))
}

/// Name of the currently live Shed job lane for `(repo, job)` (or one sharing its sanitized job worktree
/// directory in an unvalidated in-memory config), if any.
pub(crate) fn matching_live_job_lane(lanes: &[LaneInfo], repo: &str, job: &str) -> Option<String> {
    if let Some(exact) = matching_job_lane(lanes, repo, job)
        .filter(|l| l.is_live())
        .map(|l| l.name.clone())
    {
        return Some(exact);
    }
    let dir = crate::worktree::job_worktree_dir(job);
    lanes
        .iter()
        .find(|l| {
            l.is_live()
                && is_job_lane(l)
                && l.repo.as_deref() == Some(repo)
                && (l
                    .role
                    .as_deref()
                    .is_some_and(|r| crate::worktree::job_worktree_dir(r).eq_ignore_ascii_case(&dir))
                    || Path::new(&l.cwd)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(&dir)))
        })
        .map(|l| l.name.clone())
}

/// Pure schedule calculation: returns `(schedule_due, next_run_at)` for a job at `now`.
///
/// When the job is due (never completed, past `interval_secs`, and past ratchet error backoff), `next_run_at` is `now`.
/// When both a completion deadline and a ratchet error backoff deadline are in the future, returns the later deadline.
pub(crate) fn next_job_run(ratchet: bool, interval_secs: u64, hist: &JobHistory, now: i64) -> (bool, i64) {
    let interval = i64::try_from(interval_secs).unwrap_or(86_400);
    let mut next_at: Option<i64> = None;
    if let Some(ok_ts) = hist.last_completed_ts {
        let deadline = ok_ts.saturating_add(interval);
        if now < deadline {
            next_at = Some(deadline);
        }
    }
    if ratchet {
        if let Some(err_ts) = hist.last_error_ts {
            let shift = hist.consecutive_errors.saturating_sub(1).min(5);
            let backoff = RATCHET_ERROR_BACKOFF_SECS
                .saturating_mul(1_i64 << shift)
                .min(RATCHET_ERROR_BACKOFF_MAX_SECS)
                .min(interval);
            let deadline = err_ts.saturating_add(backoff);
            if now < deadline {
                next_at = Some(next_at.map_or(deadline, |cur| cur.max(deadline)));
            }
        }
    }
    match next_at {
        Some(ts) => (false, ts),
        None => (true, now),
    }
}

#[derive(Debug, Clone)]
struct LatestJobRun {
    status: &'static str,
    summary: Option<String>,
    skip_reason: Option<String>,
    /// True when the latest `job-<name>` event is a `spawned` agent lane with no correlated `lane-ended` yet.
    awaiting_lane_end: bool,
}

fn is_failed_lane_state(state: &str) -> bool {
    matches!(state, "failed" | "error" | "killed" | "gone")
}

pub(crate) fn job_name_for_lane_ended(repo: &str, ev: &EventRecord) -> Option<String> {
    if ev.issue.is_some_and(|n| n != 0) {
        return None;
    }
    let prefix = format!("drv-{repo}-job-");
    if let Some(jname) = non_empty_str(&ev.data, "lane")
        .as_deref()
        .and_then(|l| l.strip_prefix(&prefix))
        .filter(|s| !s.is_empty())
    {
        return Some(jname.to_string());
    }
    non_empty_str(&ev.data, "job").map(|j| j.strip_prefix(&prefix).map_or(j.clone(), str::to_string))
}

fn latest_lane_ended_after<'a>(
    spawn_ev: &EventRecord,
    spawn_lane: Option<&str>,
    ended_events: &[&'a EventRecord],
) -> Option<&'a EventRecord> {
    ended_events
        .iter()
        .copied()
        .filter(|end| {
            (end.ts, end.seq) > (spawn_ev.ts, spawn_ev.seq)
                && match (spawn_lane, non_empty_str(&end.data, "lane")) {
                    (Some(expected), Some(actual)) => actual == expected,
                    _ => true,
                }
        })
        .max_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.seq.cmp(&b.seq)))
}

fn classify_lane_ended(data: &Value, fallback_summary: Option<String>) -> LatestJobRun {
    let reason = non_empty_str(data, "reason");
    let exit = data.get("exit").and_then(Value::as_i64);
    let state = non_empty_str(data, "state");
    let tail = non_empty_str(data, "tail");

    if reason.as_deref() == Some("stalled") {
        let silent_secs = data.get("silent_secs").and_then(Value::as_i64);
        let empty_log = data.get("empty_log").and_then(Value::as_bool);
        let prefix = match (silent_secs, empty_log) {
            (Some(s), Some(true)) => format!("stalled after {s}s (empty log)"),
            (Some(s), _) => format!("stalled after {s}s"),
            (None, _) => "stalled".to_string(),
        };
        let summary = match tail {
            Some(t) => Some(format!("{prefix}: {t}")),
            None => Some(prefix),
        };
        return LatestJobRun {
            status: "error",
            summary,
            skip_reason: None,
            awaiting_lane_end: false,
        };
    }

    if let Some(code) = exit.filter(|c| *c != 0) {
        let summary = match tail {
            Some(t) => Some(format!("exit {code}: {t}")),
            None => Some(format!("exited with code {code}")),
        };
        return LatestJobRun {
            status: "error",
            summary,
            skip_reason: None,
            awaiting_lane_end: false,
        };
    }

    if reason.is_some() || state.as_deref().is_some_and(is_failed_lane_state) {
        let summary = tail
            .or(reason)
            .or_else(|| state.map(|s| format!("lane ended ({s})")))
            .or(fallback_summary);
        return LatestJobRun {
            status: "error",
            summary,
            skip_reason: None,
            awaiting_lane_end: false,
        };
    }

    LatestJobRun {
        status: "ok",
        summary: tail.or(fallback_summary),
        skip_reason: None,
        awaiting_lane_end: false,
    }
}

fn classify_finished_lane(lane: &LaneInfo, fallback_summary: Option<String>) -> LatestJobRun {
    if let Some(code) = lane.exit.filter(|c| *c != 0) {
        return LatestJobRun {
            status: "error",
            summary: Some(format!("exited with code {code}")),
            skip_reason: None,
            awaiting_lane_end: false,
        };
    }
    if is_failed_lane_state(&lane.state) {
        return LatestJobRun {
            status: "error",
            summary: Some(format!("lane ended ({})", lane.state)),
            skip_reason: None,
            awaiting_lane_end: false,
        };
    }
    LatestJobRun {
        status: "ok",
        summary: fallback_summary,
        skip_reason: None,
        awaiting_lane_end: false,
    }
}

fn summarize_job_events(events: &[&EventRecord], ended_events: &[&EventRecord]) -> (JobHistory, Option<LatestJobRun>) {
    let mut ordered: Vec<&EventRecord> = events.to_vec();
    ordered.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.seq.cmp(&a.seq)));

    let mut latest: Option<LatestJobRun> = None;
    let mut last_error_ts = None;
    let mut consecutive_errors = 0u32;
    let mut last_completed_ts = None;
    let mut history_done = false;

    for ev in ordered {
        let raw_status = ev.data.get("status").and_then(Value::as_str);
        if raw_status == Some("deferred") {
            continue;
        }
        if latest.is_none() {
            if raw_status == Some("spawned") {
                let spawn_lane = non_empty_str(&ev.data, "detail");
                latest = Some(match latest_lane_ended_after(ev, spawn_lane.as_deref(), ended_events) {
                    Some(ended) => classify_lane_ended(&ended.data, spawn_lane),
                    None => LatestJobRun {
                        status: "error",
                        summary: spawn_lane,
                        skip_reason: None,
                        awaiting_lane_end: true,
                    },
                });
            } else {
                latest = Some(classify_job_event(&ev.data, raw_status));
            }
        }
        if !history_done {
            let errored = raw_status == Some("error") || ev.data.get("error").is_some();
            if errored {
                if last_error_ts.is_none() {
                    last_error_ts = Some(ev.ts);
                }
                consecutive_errors = consecutive_errors.saturating_add(1);
            } else {
                last_completed_ts = Some(ev.ts);
                history_done = true;
            }
        }
        if latest.is_some() && history_done {
            break;
        }
    }

    (
        JobHistory {
            last_completed_ts,
            last_error_ts,
            consecutive_errors,
        },
        latest,
    )
}

fn classify_job_event(data: &Value, raw_status: Option<&str>) -> LatestJobRun {
    let has_error_key = data.get("error").is_some();
    let ok_flag = data.get("ok").and_then(Value::as_bool);
    let detail = data
        .get("detail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let error_msg = data
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tail = data
        .get("tail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let summary = detail
        .map(String::from)
        .or_else(|| error_msg.map(String::from))
        .or_else(|| match ok_flag {
            Some(true) => Some("nightly checks green".to_string()),
            Some(false) | None => tail.map(String::from),
        });

    if raw_status == Some("error") || raw_status == Some("fail") || has_error_key || ok_flag == Some(false) {
        return LatestJobRun {
            status: "error",
            summary,
            skip_reason: None,
            awaiting_lane_end: false,
        };
    }
    if raw_status == Some("skipped") {
        let reason = detail.map(|d| {
            d.strip_prefix("skip: ")
                .or_else(|| d.strip_prefix("skipped: "))
                .unwrap_or(d)
                .to_string()
        });
        return LatestJobRun {
            status: "skipped",
            summary,
            skip_reason: reason,
            awaiting_lane_end: false,
        };
    }
    if let Some(why) = detail.and_then(|d| d.strip_prefix("skipped: ")) {
        return LatestJobRun {
            status: "skipped",
            summary,
            skip_reason: Some(why.to_string()),
            awaiting_lane_end: false,
        };
    }
    LatestJobRun {
        status: "ok",
        summary,
        skip_reason: None,
        awaiting_lane_end: false,
    }
}

#[derive(Debug, Default)]
struct HeldMetricAcc {
    value: f64,
    prev_value: Option<f64>,
    unit: Option<String>,
    better: Option<Better>,
    slipped: bool,
}

#[derive(Debug, Default)]
struct RatchetJobState {
    metric_order: Vec<String>,
    metrics: HashMap<String, HeldMetricAcc>,
    last_issue: Option<u64>,
    skip_reason: Option<String>,
}

fn non_empty_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn parse_better(v: &Value, key: &str) -> Option<Better> {
    match v.get(key).and_then(Value::as_str) {
        Some("lower") => Some(Better::Lower),
        Some("higher") => Some(Better::Higher),
        _ => None,
    }
}

fn apply_ratchet_event(state: &mut RatchetJobState, ev: &EventRecord) {
    use crate::ratchet::store as rs;

    match ev.kind.as_str() {
        rs::SEEDED => {
            let (Some(metric), Some(value)) = (
                non_empty_str(&ev.data, "metric"),
                ev.data.get("value").and_then(Value::as_f64),
            ) else {
                return;
            };
            record_held_metric(state, metric, value, None, &ev.data, false);
        }
        rs::MOVED => {
            let (Some(metric), Some(value)) = (
                non_empty_str(&ev.data, "metric"),
                ev.data.get("to").and_then(Value::as_f64),
            ) else {
                return;
            };
            let from = ev.data.get("from").and_then(Value::as_f64);
            record_held_metric(state, metric, value, from, &ev.data, true);
        }
        rs::SLIPPED => {
            if let Some(acc) = non_empty_str(&ev.data, "metric").and_then(|m| state.metrics.get_mut(&m)) {
                acc.slipped = true;
            }
        }
        rs::RUN => {
            state.last_issue = ev.issue;
            state.skip_reason = None;
        }
        rs::JOB_SKIPPED => {
            state.skip_reason = non_empty_str(&ev.data, "why");
        }
        _ => {}
    }
}

fn record_held_metric(
    state: &mut RatchetJobState,
    metric: String,
    value: f64,
    from: Option<f64>,
    data: &Value,
    is_move: bool,
) {
    let existed = state.metrics.contains_key(&metric);
    if !existed {
        state.metric_order.push(metric.clone());
    }
    let unit = non_empty_str(data, "unit");
    let better = parse_better(data, "better");
    let acc = state.metrics.entry(metric).or_default();
    acc.prev_value = if is_move {
        from.or(existed.then_some(acc.value))
    } else {
        None
    };
    acc.value = value;
    if unit.is_some() {
        acc.unit = unit;
    }
    if better.is_some() {
        acc.better = better;
    }
    acc.slipped = false;
}

fn hydrate_ratchet_row_meta(store: &Store, repo: &str, by_job: &mut HashMap<String, RatchetJobState>) -> Result<()> {
    let needs_row_meta = by_job
        .values()
        .any(|st| st.metrics.values().any(|m| m.better.is_none() || m.unit.is_none()));
    if !needs_row_meta {
        return Ok(());
    }
    for ev in store.events_of_kinds(repo, &[crate::ratchet::store::ROW])? {
        let (Some(job), Some(metric)) = (non_empty_str(&ev.data, "job"), non_empty_str(&ev.data, "metric")) else {
            continue;
        };
        if let Some(acc) = by_job.get_mut(&job).and_then(|st| st.metrics.get_mut(&metric)) {
            if acc.unit.is_none() {
                acc.unit = non_empty_str(&ev.data, "unit");
            }
            if acc.better.is_none() {
                acc.better = parse_better(&ev.data, "better");
            }
        }
    }
    Ok(())
}

fn collect_ratchet_repo_state(store: &Store, repo: &str) -> Result<HashMap<String, RatchetJobState>> {
    use crate::ratchet::store as rs;

    let events = store.events_of_kinds(repo, &[rs::SEEDED, rs::MOVED, rs::SLIPPED, rs::RUN, rs::JOB_SKIPPED])?;
    let mut by_job: HashMap<String, RatchetJobState> = HashMap::new();
    for ev in &events {
        let Some(job) = non_empty_str(&ev.data, "job") else {
            continue;
        };
        apply_ratchet_event(by_job.entry(job).or_default(), ev);
    }
    hydrate_ratchet_row_meta(store, repo, &mut by_job)?;
    Ok(by_job)
}

fn finalize_ratchet_metrics(job: &str, state: &RatchetJobState) -> Vec<RatchetMetricStatus> {
    state
        .metric_order
        .iter()
        .filter_map(|name| {
            let acc = state.metrics.get(name)?;
            let builtin = if acc.unit.is_none() || acc.better.is_none() {
                crate::ratchet::recipe::builtin_metric_meta(job, name)
            } else {
                None
            };
            let unit = acc
                .unit
                .clone()
                .or_else(|| builtin.as_ref().map(|(u, _)| u.clone()))
                .unwrap_or_default();
            let better = acc.better.or_else(|| builtin.map(|(_, b)| b)).unwrap_or(Better::Lower);
            Some(RatchetMetricStatus {
                name: name.clone(),
                value: acc.value,
                prev_value: acc.prev_value,
                unit,
                better,
                slipped: acc.slipped,
            })
        })
        .collect()
}

struct JobStatusCtx<'a> {
    paused: bool,
    lanes: &'a [LaneInfo],
    running_jobs: &'a HashSet<(String, String)>,
    active_queue: &'a HashSet<(String, u64)>,
    now: i64,
}

fn build_job_status(
    info: JobInfo,
    evs: &[&EventRecord],
    ended_evs: &[&EventRecord],
    rstate: Option<&RatchetJobState>,
    ctx: &JobStatusCtx<'_>,
) -> JobStatus {
    let (hist, latest) = summarize_job_events(evs, ended_evs);
    let lane = matching_job_lane(ctx.lanes, &info.repo, &info.job);
    let active_lane = lane.filter(|l| l.is_live()).map(|l| l.name.clone());
    let is_running = active_lane.is_some() || ctx.running_jobs.contains(&(info.repo.clone(), info.job.clone()));
    let latest = match latest {
        Some(l) if !is_running && l.awaiting_lane_end => match lane {
            Some(finished) => Some(classify_finished_lane(finished, l.summary)),
            None => Some(LatestJobRun {
                status: "error",
                summary: Some(match l.summary {
                    Some(name) => format!("lane {name} ended without confirmation"),
                    None => "job lane ended without confirmation".into(),
                }),
                skip_reason: None,
                awaiting_lane_end: false,
            }),
        },
        other => other,
    };
    let (schedule_due, next_run_at) = next_job_run(info.ratchet, info.interval_secs, &hist, ctx.now);
    let due = info.enabled && !ctx.paused && !is_running && schedule_due;

    let open_issue = rstate
        .and_then(|st| st.last_issue)
        .filter(|n| ctx.active_queue.contains(&(info.repo.clone(), *n)));
    let metrics = rstate.map_or_default(|st| finalize_ratchet_metrics(&info.job, st));

    let last_summary = latest.as_ref().and_then(|l| l.summary.clone());
    let skip_reason = latest.as_ref().and_then(|l| l.skip_reason.clone()).or_else(|| {
        let allow_ratchet_skip = latest.as_ref().is_none_or(|l| l.status == "skipped");
        allow_ratchet_skip
            .then(|| rstate.and_then(|st| st.skip_reason.clone()))
            .flatten()
    });
    let status = if is_running {
        "running"
    } else if let Some(l) = &latest {
        l.status
    } else if skip_reason.is_some() {
        "skipped"
    } else {
        "never"
    };

    JobStatus {
        repo: info.repo,
        job: info.job,
        kind: info.kind,
        builtin: info.builtin,
        ratchet: info.ratchet,
        enabled: info.enabled,
        repo_paused: ctx.paused,
        interval_secs: info.interval_secs,
        last_run_at: hist.last_completed_ts,
        next_run_at,
        due,
        status: status.to_string(),
        last_summary,
        skip_reason,
        active_lane,
        open_issue,
        metrics,
    }
}

/// Build the full read-only [`JobStatus`] list for one or all repos at timestamp `now`.
pub(crate) fn jobs_status_at(
    store: &Store,
    cfg: &Config,
    repo: Option<&str>,
    lanes: &[LaneInfo],
    running_jobs: &HashSet<(String, String)>,
    now: i64,
) -> Result<Vec<JobStatus>> {
    let listed = list_jobs(cfg, repo)?;
    let active_queue: HashSet<(String, u64)> = store
        .queue_list(repo, false)?
        .into_iter()
        .map(|e| (e.repo, e.issue))
        .collect();

    let mut repo_order: Vec<String> = Vec::new();
    let mut jobs_by_repo: HashMap<String, Vec<JobInfo>> = HashMap::new();
    for info in listed {
        if !jobs_by_repo.contains_key(&info.repo) {
            repo_order.push(info.repo.clone());
        }
        jobs_by_repo.entry(info.repo.clone()).or_default().push(info);
    }

    let mut out = Vec::new();
    for rname in repo_order {
        let rcfg = cfg.repo(&rname)?;
        let repo_jobs = jobs_by_repo.remove(&rname).unwrap_or_default();
        let kind_strings: Vec<String> = repo_jobs.iter().map(|j| format!("job-{}", j.job)).collect();
        let mut kind_refs: Vec<&str> = kind_strings.iter().map(String::as_str).collect();
        kind_refs.push("lane-ended");
        let job_events = store.events_of_kinds(&rname, &kind_refs)?;
        let mut events_by_kind: HashMap<&str, Vec<&EventRecord>> = HashMap::new();
        let mut ended_by_job: HashMap<String, Vec<&EventRecord>> = HashMap::new();
        for ev in &job_events {
            if ev.kind == "lane-ended" {
                if let Some(jname) = job_name_for_lane_ended(&rname, ev) {
                    ended_by_job.entry(jname).or_default().push(ev);
                }
            } else if !is_ratchet_job_skipped_event(&ev.kind, &ev.data) {
                events_by_kind.entry(ev.kind.as_str()).or_default().push(ev);
            }
        }
        let ratchet_state = if repo_jobs.iter().any(|j| j.ratchet) {
            collect_ratchet_repo_state(store, &rname)?
        } else {
            HashMap::new()
        };
        let ctx = JobStatusCtx {
            paused: rcfg.paused,
            lanes,
            running_jobs,
            active_queue: &active_queue,
            now,
        };
        for info in repo_jobs {
            let ev_kind = format!("job-{}", info.job);
            let evs = events_by_kind.get(ev_kind.as_str()).map_or(&[][..], Vec::as_slice);
            let ended_evs = ended_by_job.get(&info.job).map_or(&[][..], Vec::as_slice);
            let rstate = info.ratchet.then(|| ratchet_state.get(&info.job)).flatten();
            out.push(build_job_status(info, evs, ended_evs, rstate, &ctx));
        }
    }
    Ok(out)
}

/// Run one ratchet job (`speed-app`, `speed-build`, `shrink`, `bug-tests`, `invariants`, or configured
/// `ratchet = true`) and record its `job-<name>` event. Callers must hold the `(repo, jname)` running-job reservation.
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
    let Ok(hist) = store.job_history(repo, &kind) else {
        return true;
    };
    next_job_run(true, interval_secs, &hist, now).0
}

/// Whether `lane` is a scheduled job lane: drover spawns those with issue `0`.
pub(crate) fn is_job_lane(lane: &LaneInfo) -> bool {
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
    let cwd = match svc.prepare_job_worktree(name, rcfg, jname) {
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
/// This preflight is read-only. Only the runner holding the ratchet lock advances the cursor.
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

fn deferred_already_running(repo: &str, job: &str) -> JobRunReport {
    JobRunReport {
        repo: repo.to_string(),
        job: job.to_string(),
        status: "deferred".into(),
        detail: format!("job `{repo}/{job}` is already running"),
    }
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
    let (cfg_all, schedule) = svc.scheduling_snapshot()?;
    let targets = schedule
        .ratchets
        .targets(&cfg_all, repo, |rcfg| !rcfg.paused || force)?;
    let mut reports = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        for (jname, jcfg) in crate::ratchet::job::all_ratchet_jobs(rcfg) {
            if jcfg.enabled && svc.with_store_ro(|s| ratchet_job_is_due(s, &name, &jname, jcfg.interval(), force))? {
                let Some(_running) = svc.try_reserve_running_job(&name, &jname) else {
                    reports.push(deferred_already_running(&name, &jname));
                    continue;
                };
                if !force && !svc.with_store_ro(|s| ratchet_job_is_due(s, &name, &jname, jcfg.interval(), false))? {
                    continue;
                }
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
    let (cfg_all, schedule) = svc.scheduling_snapshot()?;
    let targets = schedule.jobs.targets(&cfg_all, repo, |rcfg| !rcfg.paused || force)?;

    // Always harvest finished/stalled job lanes on every tick even when no agent job is due.
    drop(svc.harvest_job_lanes_now(actor));

    let mut reports = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        let noop_harvest = |_: &[String]| {};
        let ctx = JobRunCtx {
            svc,
            cfg_all: &cfg_all,
            name: &name,
            rcfg,
            actor,
            on_harvest: &noop_harvest,
        };
        run_repo_non_ratchet_jobs(&ctx, force, &mut reports)?;
    }
    Ok(reports)
}

/// Run only the named single ratchet job `(repo, job)` (caller must hold the ratchet locks and reservation).
pub(crate) fn run_single_ratchet_job(
    svc: &DroverService,
    repo: &str,
    job: &str,
    force: bool,
    actor: &str,
) -> Result<JobRunReport> {
    let cfg_all = svc.config_snapshot()?;
    let rcfg = cfg_all.repo(repo)?;
    let Some(ResolvedJob::Ratchet(jcfg)) = resolve_job(rcfg, job) else {
        return Err(anyhow!("unknown ratchet job `{job}` on repo `{repo}`"));
    };
    if !force
        && (rcfg.paused
            || !jcfg.enabled
            || !svc.with_store_ro(|s| ratchet_job_is_due(s, repo, job, jcfg.interval(), false))?)
    {
        return Ok(JobRunReport {
            repo: repo.to_string(),
            job: job.to_string(),
            status: "skipped".into(),
            detail: "not due".into(),
        });
    }
    Ok(run_ratchet_job(svc, repo, rcfg, job, &jcfg, actor))
}

/// Run only the named single non-ratchet job `(repo, job)` (caller must hold the `(repo, job)` reservation).
pub(crate) fn run_single_non_ratchet_job(
    svc: &DroverService,
    repo: &str,
    job: &str,
    force: bool,
    actor: &str,
    on_harvest: &dyn Fn(&[String]),
) -> Result<JobRunReport> {
    let cfg_all = svc.config_snapshot()?;
    let rcfg = cfg_all.repo(repo)?;
    let Some(resolved) = resolve_job(rcfg, job) else {
        return Err(anyhow!("unknown job `{job}` on repo `{repo}`"));
    };
    let ctx = JobRunCtx {
        svc,
        cfg_all: &cfg_all,
        name: repo,
        rcfg,
        actor,
        on_harvest,
    };
    let skipped = || JobRunReport {
        repo: repo.to_string(),
        job: job.to_string(),
        status: "skipped".into(),
        detail: "not due".into(),
    };
    match resolved {
        ResolvedJob::Nightly => {
            if !force && (rcfg.paused || !rcfg.local_nightly || !ctx.is_due(NIGHTLY_JOB_NAME, 86_400, false)?) {
                return Ok(skipped());
            }
            Ok(run_local_nightly_job(&ctx))
        }
        ResolvedJob::Rethink(jcfg) => {
            if !force && (rcfg.paused || !jcfg.enabled || !ctx.is_due(rethink::JOB_NAME, jcfg.interval(), false)?) {
                return Ok(skipped());
            }
            let out = svc.run_rethink(repo, actor).map(|r| (r.errors.is_empty(), r.summary()));
            Ok(builtin_report(svc, repo, rethink::JOB_NAME, actor, out))
        }
        ResolvedJob::Hotspots(jcfg) => {
            if !force && (rcfg.paused || !jcfg.enabled || !ctx.is_due(hotspots::JOB_NAME, jcfg.interval(), false)?) {
                return Ok(skipped());
            }
            let out = svc.run_hotspots(repo).map(|r| (r.errors.is_empty(), r.summary()));
            Ok(builtin_report(svc, repo, hotspots::JOB_NAME, actor, out))
        }
        ResolvedJob::Setup(jcfg) => {
            if !force && (rcfg.paused || !jcfg.enabled || !ctx.is_due(setup_scan::JOB_NAME, jcfg.interval(), false)?) {
                return Ok(skipped());
            }
            let out = svc
                .run_setup(repo, jcfg.close_gone(), actor)
                .map(|r| (r.errors.is_empty(), r.summary()));
            Ok(builtin_report(svc, repo, setup_scan::JOB_NAME, actor, out))
        }
        ResolvedJob::Custom(jcfg) => {
            if !force && (rcfg.paused || !jcfg.enabled || !ctx.is_due(job, jcfg.interval(), false)?) {
                return Ok(skipped());
            }
            Ok(run_custom_job(&ctx, job, &jcfg, true))
        }
        ResolvedJob::Ratchet(_) => Err(anyhow!("job `{job}` on repo `{repo}` is a ratchet job")),
    }
}

fn record_custom_job_report(
    ctx: &JobRunCtx<'_>,
    jname: &str,
    jcfg: &ScheduledJobConfig,
    status: String,
    detail: String,
) -> JobRunReport {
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

fn wait_or_error_report(
    ctx: &JobRunCtx<'_>,
    jname: &str,
    jcfg: &ScheduledJobConfig,
    record_wait_as_error: bool,
    wait: String,
) -> JobRunReport {
    if record_wait_as_error {
        return record_custom_job_report(ctx, jname, jcfg, "error".into(), wait);
    }
    JobRunReport {
        repo: ctx.name.to_string(),
        job: jname.to_string(),
        status: "deferred".into(),
        detail: wait,
    }
}

fn live_repo_job_lanes(
    ctx: &JobRunCtx<'_>,
    lane_guard: &crate::service::JobLaneLockGuard<'_>,
) -> (Option<Vec<String>>, Vec<String>) {
    let Ok(listed) = ctx.svc.list_raw_lanes(None) else {
        return (None, Vec::new());
    };
    let harvested = ctx
        .svc
        .harvest_listed_job_lanes_locked(lane_guard, &listed, ctx.actor)
        .unwrap_or_default();
    let harvested_set: HashSet<&str> = harvested.iter().map(String::as_str).collect();
    let live = listed
        .iter()
        .filter(|l| {
            is_job_lane(l)
                && l.is_live()
                && !harvested_set.contains(l.name.as_str())
                && l.repo.as_deref() == Some(ctx.name)
        })
        .map(|l| l.name.clone())
        .collect();
    (Some(live), harvested)
}

fn run_custom_job(
    ctx: &JobRunCtx<'_>,
    jname: &str,
    jcfg: &ScheduledJobConfig,
    record_wait_as_error: bool,
) -> JobRunReport {
    if let Some(cmd) = &jcfg.cmd {
        let (status, detail) = run_cmd_job(ctx.svc, ctx.name, ctx.rcfg, jname, cmd, jcfg.close_gone(), ctx.actor);
        return record_custom_job_report(ctx, jname, jcfg, status, detail);
    }

    // Claim the agent slot under `job_lane_lock` first, then drop the lock before worktree preparation (which may
    // run slow `git fetch` I/O) so unrelated repos' drives and harvests never stall behind one repo's fetch.
    let (pre_claim, harvested) = {
        let lane_guard = ctx.svc.lock_job_lanes();
        let (repo_job_lanes, harvested) = live_repo_job_lanes(ctx, &lane_guard);
        let claim = ctx
            .svc
            .claim_agent_job_slot(ctx.name, jname, repo_job_lanes.as_deref(), ctx.rcfg.max_job_lanes);
        (claim, harvested)
    };
    if !harvested.is_empty() {
        (ctx.on_harvest)(&harvested);
    }
    if let Err(wait) = pre_claim {
        return wait_or_error_report(ctx, jname, jcfg, record_wait_as_error, wait);
    }

    let prepared = match prepare_custom_agent_job(ctx, jname, jcfg) {
        Ok(prep) => prep,
        Err(err) => return record_custom_job_report(ctx, jname, jcfg, "error".into(), format!("{err:#}")),
    };

    // Reacquire `job_lane_lock` and revalidate immediately before spawning so any external lane spawned during
    // worktree preparation (or Shed failure) is observed atomically with `spawn_job_lane`.
    let lane_name = job_lane_name(ctx.name, jname);
    let (outcome, harvested) = {
        let lane_guard = ctx.svc.lock_job_lanes();
        let (repo_job_lanes, harvested) = live_repo_job_lanes(ctx, &lane_guard);
        let outcome = ctx
            .svc
            .claim_agent_job_slot(ctx.name, jname, repo_job_lanes.as_deref(), ctx.rcfg.max_job_lanes)
            .map(|()| {
                let (status, detail) = spawn_prepared_agent_job(ctx, jname, &lane_name, prepared);
                // Bump before recording the `spawned` event so concurrent `list_jobs_status` / `begin_single_job`
                // cannot observe the SQLite event with a pre-spawn Shed snapshot and a released reservation.
                ctx.svc.bump_job_lane_gen();
                record_custom_job_report(ctx, jname, jcfg, status, detail)
            });
        (outcome, harvested)
    };
    if !harvested.is_empty() {
        (ctx.on_harvest)(&harvested);
    }
    match outcome {
        Ok(report) => report,
        Err(wait) => wait_or_error_report(ctx, jname, jcfg, record_wait_as_error, wait),
    }
}

struct JobRunCtx<'a> {
    svc: &'a DroverService,
    cfg_all: &'a crate::config::Config,
    name: &'a str,
    rcfg: &'a RepoConfig,
    actor: &'a str,
    on_harvest: &'a dyn Fn(&[String]),
}

impl JobRunCtx<'_> {
    fn is_due(&self, job: &str, interval: u64, force: bool) -> Result<bool> {
        self.svc
            .with_store_ro(|s| job_is_due(s, self.name, job, interval, force))
    }

    fn run_reserved(
        &self,
        job: &str,
        interval: u64,
        force: bool,
        reports: &mut Vec<JobRunReport>,
        run: impl FnOnce() -> JobRunReport,
    ) -> Result<()> {
        let Some(_running) = self.svc.try_reserve_running_job(self.name, job) else {
            reports.push(deferred_already_running(self.name, job));
            return Ok(());
        };
        if !force && !self.is_due(job, interval, false)? {
            return Ok(());
        }
        reports.push(run());
        Ok(())
    }
}

fn run_repo_non_ratchet_jobs(ctx: &JobRunCtx<'_>, force: bool, reports: &mut Vec<JobRunReport>) -> Result<()> {
    if ctx.rcfg.local_nightly && ctx.is_due(NIGHTLY_JOB_NAME, 86_400, force)? {
        ctx.run_reserved(NIGHTLY_JOB_NAME, 86_400, force, reports, || run_local_nightly_job(ctx))?;
    }
    let rethink_job = crate::rethink::job_config(ctx.rcfg);
    if rethink_job.enabled && ctx.is_due(rethink::JOB_NAME, rethink_job.interval(), force)? {
        ctx.run_reserved(rethink::JOB_NAME, rethink_job.interval(), force, reports, || {
            let out = ctx
                .svc
                .run_rethink(ctx.name, ctx.actor)
                .map(|r| (r.errors.is_empty(), r.summary()));
            builtin_report(ctx.svc, ctx.name, rethink::JOB_NAME, ctx.actor, out)
        })?;
    }
    let hotspots_job = hotspots::job_config(ctx.rcfg);
    if hotspots_job.enabled && ctx.is_due(hotspots::JOB_NAME, hotspots_job.interval(), force)? {
        ctx.run_reserved(hotspots::JOB_NAME, hotspots_job.interval(), force, reports, || {
            let out = ctx
                .svc
                .run_hotspots(ctx.name)
                .map(|r| (r.errors.is_empty(), r.summary()));
            builtin_report(ctx.svc, ctx.name, hotspots::JOB_NAME, ctx.actor, out)
        })?;
    }
    let setup_job = setup_scan::job_config(ctx.rcfg);
    if setup_job.enabled && ctx.is_due(setup_scan::JOB_NAME, setup_job.interval(), force)? {
        ctx.run_reserved(setup_scan::JOB_NAME, setup_job.interval(), force, reports, || {
            let out = ctx
                .svc
                .run_setup(ctx.name, setup_job.close_gone(), ctx.actor)
                .map(|r| (r.errors.is_empty(), r.summary()));
            builtin_report(ctx.svc, ctx.name, setup_scan::JOB_NAME, ctx.actor, out)
        })?;
    }
    for (jname, jcfg) in &ctx.rcfg.job {
        if jcfg.enabled && !is_builtin_job(jname) && !jcfg.ratchet && ctx.is_due(jname, jcfg.interval(), force)? {
            ctx.run_reserved(jname, jcfg.interval(), force, reports, || {
                run_custom_job(ctx, jname, jcfg, false)
            })?;
        }
    }
    Ok(())
}

fn run_local_nightly_job(ctx: &JobRunCtx<'_>) -> JobRunReport {
    let res = (|| -> Result<(bool, String)> {
        let cwd = ctx.svc.prepare_job_worktree(ctx.name, ctx.rcfg, NIGHTLY_JOB_NAME)?;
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
        job: NIGHTLY_JOB_NAME.into(),
        status: status.into(),
        detail,
    }
}

struct PreparedAgentJob {
    cwd: PathBuf,
    agent: String,
    model: Option<String>,
    effort: Option<String>,
    prompt: String,
    mcp_servers: Vec<Value>,
}

fn prepare_custom_agent_job(ctx: &JobRunCtx<'_>, jname: &str, jcfg: &ScheduledJobConfig) -> Result<PreparedAgentJob> {
    let prompt = jcfg.prompt.clone().unwrap_or_else(|| {
        format!(
            "Run scheduled `{}` job (`{}`) for repository `{}` on `{}`. File clear, actionable Anvil issues for real findings and exit cleanly.",
            jname, jcfg.kind, ctx.name, ctx.rcfg.integration
        )
    });
    let (agent, model, effort) = resolve_job_agent(ctx.rcfg, jcfg);
    let cwd = ctx.svc.prepare_job_worktree(ctx.name, ctx.rcfg, jname)?;
    let mcp_servers = lane_mcp_servers(&cwd, &ctx.rcfg.mcp)?;
    Ok(PreparedAgentJob {
        cwd,
        agent,
        model,
        effort,
        prompt,
        mcp_servers,
    })
}

fn spawn_prepared_agent_job(
    ctx: &JobRunCtx<'_>,
    jname: &str,
    lane_name: &str,
    prepared: PreparedAgentJob,
) -> (String, String) {
    let accounts = LaneAccounts {
        default: ctx.cfg_all.default_account.as_deref(),
        rotation: &ctx.cfg_all.accounts,
    };
    let spawn_res = ctx
        .svc
        .with_store(|s| accounts.for_spawn(StoreAccess::Direct(s), &prepared.agent, ctx.rcfg.account.as_deref()))
        .and_then(|account| {
            ctx.svc.spawn_job_lane(&SpawnSpec {
                name: lane_name.to_string(),
                repo: ctx.name.to_string(),
                issue: 0,
                role: jname.to_string(),
                cwd: prepared.cwd,
                agent: prepared.agent,
                model: prepared.model,
                effort: prepared.effort,
                account,
                prompt: prepared.prompt,
                env: ctx.rcfg.agent_env("job", None)?,
                mcp_servers: prepared.mcp_servers,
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
pub(crate) fn job_lane_wait(running: Option<&[String]>, lane_name: &str, max_job_lanes: usize) -> Option<String> {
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
