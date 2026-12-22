//! `drover clean`: prune what drover's finished work leaves behind. Extends `housekeep`'s worktree pruning to:
//!
//! - shed lanes that are no longer live, whose queued issue is terminal or has moved on to another lane;
//! - issue worktrees with no queued or in-flight issue, unless dirty, unpushed or a live lane's cwd;
//! - orphaned subagent worktrees under `repo.git/.claude/worktrees/*`, unless dirty, unpushed or owned by a live lane;
//! - remote `drover/issue-N` branches whose issue is merged, closed or dequeued-and-closed on the host, with no
//!   open PR and no live lane (an open issue drover never queued keeps its branch: it may be someone's work;
//!   a branch whose issue did not merge through drover is kept unless its tip is on the integration branch);
//! - remote `wip/` branches untouched for `wip_days`, with no open PR.
//!
//! It is a dry run unless `apply` is set, and refuses to run when shed can't list lanes, so a live lane is never
//! mistaken for none. Live lanes are never closed.

use crate::config::RepoConfig;
use crate::model::{HostPr, IssueStage, LaneInfo, QueueEntry};
use crate::ops::{claude_worktree_is_live, claude_worktrees, is_live_cwd, prune_git_worktrees, remove_worktree_dir};
use crate::service::DroverService;
use crate::worktree::git_with_auth;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

/// Prefix of drover's issue branches.
pub(crate) const ISSUE_BRANCH_PREFIX: &str = "drover/issue-";
/// Prefix of work-in-progress snapshot branches.
pub(crate) const WIP_BRANCH_PREFIX: &str = "wip/";
/// Default days a `wip/` branch may sit untouched before `clean` prunes it.
pub const WIP_STALE_DAYS: u64 = 14;

/// One thing `clean` pruned, would prune, or held back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanItem {
    pub repo: String,
    /// Lane name, worktree path or branch.
    pub target: String,
    pub why: String,
    /// Removed (false in a dry run, or when removing failed: see `error`).
    pub done: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanReport {
    pub dry_run: bool,
    pub lanes: Vec<CleanItem>,
    pub worktrees: Vec<CleanItem>,
    pub branches: Vec<CleanItem>,
    /// Kept on purpose, each with why (dirty worktree, unpushed work, a repo whose refs could not be read).
    pub held: Vec<CleanItem>,
}

/// Why lane `lane` may be closed, or `None` to keep it.
///
/// Only a lane drover can show it is done with is closed: one tied to a queued issue whose entry is terminal or has
/// moved on to a different lane. A lane with no issue, an issue drover never queued, or an in-flight entry with no
/// lane recorded yet (drive spawns the lane before saving its name) may still hold output nobody has read, so it stays.
pub(crate) fn lane_prunable(lane: &LaneInfo, entries: &[QueueEntry]) -> Option<String> {
    if lane.is_live() {
        return None;
    }
    let repo = lane.repo.as_deref()?;
    let issue = lane.issue?;
    let owner = entries.iter().find(|e| e.repo == repo && e.issue == issue)?;
    if owner.stage.is_terminal() {
        return Some(format!("{} and its issue is {}", lane.state, owner.stage.as_str()));
    }
    match owner.lane.as_deref() {
        Some(current) if current != lane.name => Some(format!("{}, the issue has moved on to {current}", lane.state)),
        _ => None,
    }
}

/// Whether issue `n` of `repo` still has work: a non-terminal queue entry or a live lane.
fn issue_active(repo: &str, n: u64, entries: &[QueueEntry], lanes: &[LaneInfo]) -> bool {
    entries
        .iter()
        .any(|e| e.repo == repo && e.issue == n && !e.stage.is_terminal())
        || lanes
            .iter()
            .any(|l| l.is_live() && l.repo.as_deref() == Some(repo) && l.issue == Some(n))
}

/// Why remote branch `branch` (last commit at `commit_ts`) may be deleted, or `None` to keep it.
pub(crate) fn branch_prunable(
    repo: &str,
    branch: &str,
    commit_ts: i64,
    now: i64,
    wip_days: u64,
    open_prs: &[HostPr],
    entries: &[QueueEntry],
    lanes: &[LaneInfo],
) -> Option<String> {
    if open_prs.iter().any(|p| p.head_branch == branch) {
        return None;
    }
    if let Some(n) = branch
        .strip_prefix(ISSUE_BRANCH_PREFIX)
        .and_then(|s| s.parse::<u64>().ok())
    {
        if issue_active(repo, n, entries, lanes) {
            return None;
        }
        let done = entries.iter().find(|e| e.repo == repo && e.issue == n);
        return Some(done.map_or_else(
            || format!("#{n} is not queued and has no open PR"),
            |e| format!("#{n} is {} and has no open PR", e.stage.as_str()),
        ));
    }
    if branch.starts_with(WIP_BRANCH_PREFIX) {
        let age_days = now.saturating_sub(commit_ts) / 86_400;
        if u64::try_from(age_days).is_ok_and(|d| d >= wip_days) {
            return Some(format!("untouched for {age_days} days, no open PR"));
        }
    }
    None
}

/// The issue number of a `drover/issue-N` branch.
fn branch_issue(branch: &str) -> Option<u64> {
    branch.strip_prefix(ISSUE_BRANCH_PREFIX)?.parse::<u64>().ok()
}

/// The issue of a `drover/issue-N` branch that has no queue entry at all.
fn unqueued_issue(repo: &str, branch: &str, entries: &[QueueEntry]) -> Option<u64> {
    let n = branch_issue(branch)?;
    (!entries.iter().any(|e| e.repo == repo && e.issue == n)).then_some(n)
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Why worktree `wt` must be kept even though no issue needs it: uncommitted or unpushed work. `merged_head` is
/// the PR head its issue merged at: a squash merge leaves those commits off every remote branch once the PR
/// branch is pruned, but the host took them as the PR head and landed them, so that exact HEAD is not held.
pub(crate) fn worktree_hold(wt: &Path, merged_head: Option<&str>) -> Option<String> {
    // Read-only: refreshing the index would bump the gitdir mtime that marks a subagent worktree as active.
    let Some(status) = git(
        wt,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    ) else {
        return Some("not a readable git worktree".into());
    };
    if !status.trim().is_empty() {
        return Some("uncommitted changes".into());
    }
    // Status skips files marked assume-unchanged or skip-worktree, so edits to them stay hidden. `ls-files -v`
    // tags those with a lowercase letter or `S`. Drover never sets either flag, so keep any checkout that has one.
    let Some(tagged) = git(wt, &["--no-optional-locks", "ls-files", "-v", "-z"]) else {
        return Some("unreadable index, so could not check hidden edits".into());
    };
    if tagged
        .split('\0')
        .filter_map(|entry| entry.chars().next())
        .any(|tag| tag == 'S' || tag.is_ascii_lowercase())
    {
        return Some("tracked files marked assume-unchanged or skip-worktree may hide uncommitted edits".into());
    }
    // Fail closed: if what is on origin can't be read, the worktree may hold the only copy of its commits.
    if git(wt, &["remote", "get-url", "origin"]).is_none() {
        return Some("no `origin` remote, so could not check unpushed commits".into());
    }
    let Some(unpushed) = git(wt, &["rev-list", "--count", "HEAD", "--not", "--remotes=origin"])
        .and_then(|n| n.trim().parse::<u64>().ok())
    else {
        return Some("unreadable history, so could not check unpushed commits".into());
    };
    if unpushed == 0 {
        return None;
    }
    let head = git(wt, &["rev-parse", "HEAD"]).map(|h| h.trim().to_string());
    if merged_head.is_some_and(|m| !m.is_empty() && head.as_deref() == Some(m)) {
        return None;
    }
    Some(format!("{unpushed} commit(s) not on origin"))
}

/// Why a `drover/issue-N` branch whose issue did not merge through drover must be kept: its tip is not (or
/// can't be shown to be) on `origin/<integration>`, so deleting it could lose the only copy of that work.
fn unmerged_hold(bare: &Path, branch: &str, integration: &str) -> Option<String> {
    let tip = format!("refs/remotes/origin/{branch}");
    let target = format!("refs/remotes/origin/{integration}");
    let out = Command::new("git")
        .arg("-C")
        .arg(bare)
        .args(["merge-base", "--is-ancestor", &tip, &target])
        .output();
    match out.map(|o| o.status.code()) {
        Ok(Some(0)) => None,
        Ok(Some(1)) => Some(format!(
            "its issue did not merge and it has commits not on `{integration}`"
        )),
        _ => Some(format!("could not check it against `{integration}`")),
    }
}

/// `(branch, last commit unix time)` of the bare clone's `origin/drover/issue-*` and `origin/wip/*` refs.
fn remote_branches(bare: &Path) -> Vec<(String, i64)> {
    let out = git(
        bare,
        &[
            "for-each-ref",
            "--format=%(refname:strip=3) %(committerdate:unix)",
            "refs/remotes/origin/drover/",
            "refs/remotes/origin/wip/",
        ],
    )
    .unwrap_or_default();
    out.lines()
        .filter_map(|l| {
            let (name, ts) = l.rsplit_once(' ')?;
            Some((name.to_string(), ts.trim().parse().ok()?))
        })
        .filter(|(n, _)| n.starts_with(ISSUE_BRANCH_PREFIX) || n.starts_with(WIP_BRANCH_PREFIX))
        .collect()
}

fn item(repo: &str, target: impl Into<String>, why: impl Into<String>) -> CleanItem {
    CleanItem {
        repo: repo.to_string(),
        target: target.into(),
        why: why.into(),
        done: false,
        error: None,
    }
}

/// Issue worktrees of `repo` under `repo_dir`: `(issue, path)`.
fn issue_worktrees(repo_dir: &Path) -> Vec<(u64, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(repo_dir) else {
        return Vec::new();
    };
    let mut out: Vec<(u64, PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let n = name.strip_prefix("issue-")?.parse::<u64>().ok()?;
            Some((n, e.path()))
        })
        .collect();
    out.sort();
    out
}

impl DroverService {
    /// `drover clean`: see the module docs. `apply` removes; otherwise it only reports.
    pub fn clean(&self, repo: Option<&str>, apply: bool, wip_days: u64, actor: &str) -> Result<CleanReport> {
        let _guard = if apply { self.protect_ci_cleanup()? } else { None };
        let cfg_all = self.read_cfg()?;
        let targets = cfg_all.target_repos(repo)?;
        let lanes = self
            .lane_runner()
            .list_lanes(None)
            .map_err(|e| anyhow!("can't list shed lanes, so clean can't tell what is live: {e:#}"))?;
        let entries = self.with_read_store(|s| s.queue_list(None, true))?;
        let mut rep = CleanReport {
            dry_run: !apply,
            ..CleanReport::default()
        };

        self.clean_lanes(&targets, &entries, &lanes, apply, &mut rep);

        let now = crate::db::Store::now_ts();
        for name in &targets {
            let rcfg = cfg_all.repo(name)?;
            let repo_dir = cfg_all.work_dir.join(name);
            let bare = repo_dir.join("repo.git");
            Self::clean_worktrees(name, &repo_dir, &bare, &entries, &lanes, apply, &mut rep);
            if bare.exists() {
                self.clean_branches(name, rcfg, &bare, now, wip_days, &entries, &lanes, apply, &mut rep);
            }
        }

        let removed = rep
            .lanes
            .iter()
            .chain(&rep.worktrees)
            .chain(&rep.branches)
            .filter(|i| i.done)
            .count();
        if removed > 0 {
            self.append_event(
                "drover",
                None,
                "clean",
                actor,
                &serde_json::json!({
                    "lanes": rep.lanes.iter().filter(|i| i.done).count(),
                    "worktrees": rep.worktrees.iter().filter(|i| i.done).count(),
                    "branches": rep.branches.iter().filter(|i| i.done).count(),
                }),
            )?;
        }
        Ok(rep)
    }

    fn clean_lanes(
        &self,
        targets: &[String],
        entries: &[QueueEntry],
        lanes: &[LaneInfo],
        apply: bool,
        rep: &mut CleanReport,
    ) {
        for lane in lanes {
            let Some(lrepo) = lane.repo.as_deref() else { continue };
            if !targets.iter().any(|t| t == lrepo) {
                continue;
            }
            let Some(why) = lane_prunable(lane, entries) else {
                continue;
            };
            let mut it = item(lrepo, lane.name.clone(), why);
            if apply {
                match self.lane_runner().close_lane(&lane.name) {
                    Ok(()) => {
                        if (lane.role.as_deref() == Some("verify") || lane.name.ends_with("-verify"))
                            && !lane.cwd.is_empty()
                        {
                            crate::har::clear_har_files(Path::new(&lane.cwd));
                        }
                        it.done = true;
                    }
                    Err(e) => it.error = Some(format!("{e:#}")),
                }
            }
            rep.lanes.push(it);
        }
    }

    fn clean_worktrees(
        repo: &str,
        repo_dir: &Path,
        bare: &Path,
        entries: &[QueueEntry],
        lanes: &[LaneInfo],
        apply: bool,
        rep: &mut CleanReport,
    ) {
        let live_cwds: Vec<PathBuf> = lanes
            .iter()
            .filter(|l| l.is_live() && !l.cwd.is_empty())
            .map(|l| PathBuf::from(&l.cwd))
            .collect();
        for (n, wt) in issue_worktrees(repo_dir) {
            let wt_s = wt.to_string_lossy().into_owned();
            if issue_active(repo, n, entries, lanes) || is_live_cwd(&live_cwds, &wt) {
                continue;
            }
            let merged_head = entries
                .iter()
                .find(|e| e.repo == repo && e.issue == n && e.stage == IssueStage::Merged)
                .and_then(|e| e.head_sha.as_deref());
            if let Some(why) = worktree_hold(&wt, merged_head) {
                rep.held.push(item(
                    repo,
                    wt_s,
                    format!("#{n} is done or gone, but the worktree has {why}"),
                ));
                continue;
            }
            let mut it = item(repo, wt_s, format!("#{n} is not queued or in flight"));
            if apply {
                if remove_worktree_dir(bare, &wt) {
                    it.done = true;
                } else {
                    it.error = Some("the folder is still there".into());
                }
            }
            rep.worktrees.push(it);
        }

        Self::clean_claude_worktrees(repo, repo_dir, bare, &live_cwds, apply, rep);
    }

    fn clean_claude_worktrees(
        repo: &str,
        repo_dir: &Path,
        bare: &Path,
        live_cwds: &[PathBuf],
        apply: bool,
        rep: &mut CleanReport,
    ) {
        let now = SystemTime::now();
        for (_name, wt) in claude_worktrees(bare) {
            if claude_worktree_is_live(repo_dir, bare, &wt, live_cwds, now) {
                continue;
            }
            let wt_s = wt.to_string_lossy().into_owned();
            if let Some(why) = worktree_hold(&wt, None) {
                rep.held.push(item(
                    repo,
                    wt_s,
                    format!("orphaned subagent worktree under repo.git/.claude/worktrees, but it has {why}"),
                ));
                continue;
            }
            let mut it = item(
                repo,
                wt_s,
                "orphaned subagent worktree under repo.git/.claude/worktrees",
            );
            if apply {
                if remove_worktree_dir(bare, &wt) {
                    it.done = true;
                } else {
                    it.error = Some("the folder is still there".into());
                }
            }
            rep.worktrees.push(it);
        }
        if apply
            && bare.exists()
            && (bare.join("worktrees").exists() || bare.join(".claude").join("worktrees").exists())
        {
            prune_git_worktrees(bare);
        }
    }

    fn clean_branches(
        &self,
        repo: &str,
        rcfg: &RepoConfig,
        bare: &Path,
        now: i64,
        wip_days: u64,
        entries: &[QueueEntry],
        lanes: &[LaneInfo],
        apply: bool,
        rep: &mut CleanReport,
    ) {
        if let Err(e) = git_with_auth(
            rcfg,
            &["fetch", "--prune", "origin", "+refs/heads/*:refs/remotes/origin/*"],
            Some(bare),
        ) {
            rep.held.push(item(
                repo,
                "remote branches",
                format!("fetch failed, so none are judged: {e:#}"),
            ));
            return;
        }
        let host = match self.host(repo) {
            Ok(h) => h,
            Err(e) => {
                rep.held.push(item(repo, "remote branches", format!("no host: {e:#}")));
                return;
            }
        };
        let open_prs = match host.list_prs(true) {
            Ok(prs) => prs,
            Err(e) => {
                rep.held
                    .push(item(repo, "remote branches", format!("can't list open PRs: {e:#}")));
                return;
            }
        };
        for (branch, ts) in remote_branches(bare) {
            let Some(mut why) = branch_prunable(repo, &branch, ts, now, wip_days, &open_prs, entries, lanes) else {
                continue;
            };
            // An issue drover never queued may be someone's own work on it: only its closing frees the branch.
            if let Some(n) = unqueued_issue(repo, &branch, entries) {
                match host.get_issue(n) {
                    Ok(i) if i.state.eq_ignore_ascii_case("open") => {
                        rep.held.push(item(
                            repo,
                            branch,
                            format!("#{n} is open but not queued: queue or close it"),
                        ));
                        continue;
                    }
                    Ok(_) => why = format!("#{n} is closed, not queued, and has no open PR"),
                    Err(e) => {
                        rep.held.push(item(repo, branch, format!("can't look up #{n}: {e:#}")));
                        continue;
                    }
                }
            }
            // Only a drover merge proves the work landed; any other ending needs the tip on the integration branch.
            let merged = entries
                .iter()
                .any(|e| e.repo == repo && branch_issue(&branch) == Some(e.issue) && e.stage == IssueStage::Merged);
            if branch_issue(&branch).is_some() && !merged {
                if let Some(hold) = unmerged_hold(bare, &branch, &rcfg.integration) {
                    rep.held.push(item(repo, branch, format!("{why}, but {hold}")));
                    continue;
                }
            }
            let mut it = item(repo, branch.clone(), why);
            if apply {
                match git_with_auth(rcfg, &["push", "origin", "--delete", &branch], Some(bare)) {
                    Ok(_) => it.done = true,
                    Err(e) => it.error = Some(format!("{e:#}")),
                }
            }
            rep.branches.push(it);
        }
    }
}

#[cfg(test)]
mod tests;
