use crate::config::{HostToolConfig, ProviderKind, RepoConfig};
use crate::db::{ExpectedPrState, PendingDriveAsk, Store, StoreAccess};
use crate::flow::{
    decide, effective_in_flight_cap, find_overlap, is_dependency_of_occupied, next_pre_impl_stage, overlap_wait_reason,
    stage_feedback_key, unresolved_blockers, FlowAction, IssueFacts, PreImplStage,
};
use crate::heavy::{
    action_needs_slot, classify_heavy_action, is_fast_path_small_pr, order_heavy_dispatch, DispatchCandidate,
    DispatchClass, HeavyHolder, HeavySlots, HEAVY_WAIT,
};
use crate::host::anvil::AnvilHost;
use crate::host::RepoHost;
use crate::liveness::{watch_lanes, LaneAccounts, Watch};
use crate::model::{
    adopt_pr_option, allocate_fresh_branch, AskRecord, CheckState, HostPr, IssueStage, LandHold, LaneInfo, QueueEntry,
    StageVerdict, UpdateConflict, FLEET_SCOPE, PARK_OPTION, RETRY_IMPL_OPTION, START_FRESH_PR_OPTION,
};
use crate::repo_ctx::{host_tools_prompt_section, policy_prompt_section, RepoConventions};
use crate::shed::{close_paused_lane, default_lane_name, lane_mcp_servers, paused_candidate, LaneRunner, SpawnSpec};
use crate::spike::SpikeCtx;
use crate::worktree::{
    branch_facts, ensure_job_worktree, prepare_issue, run_check_command, update_branch, BranchFacts, UpdateOutcome,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriveReport {
    pub repo: String,
    pub actions: Vec<String>,
    pub recovery_active: bool,
    pub effective_cap: usize,
    pub in_flight: usize,
}

pub trait WorktreeManager: Send + Sync {
    fn prepare(&self, repo_name: &str, cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf>;

    /// A drive must check for live users before recovering a broken checkout. Return any recovery path.
    fn prepare_for_lane(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        issue: u64,
        branch: &str,
        _lanes: &dyn LaneRunner,
    ) -> Result<(PathBuf, Option<PathBuf>)> {
        self.prepare(repo_name, cfg, issue, branch).map(|cwd| (cwd, None))
    }
    /// Run `check_cmd` in `cwd` with `env` added; whether it passed, and its output tail.
    fn run_checks(&self, cwd: &Path, check_cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)>;

    /// The worktree scheduled job `job` runs in: its own `job-<job>` directory at `origin/<integration>`.
    fn prepare_job(&self, repo_name: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf>;

    /// [`BranchFacts`] for each open PR head, keyed by head SHA. Default: none known.
    fn branch_facts(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _heads: &[String],
    ) -> Result<HashMap<String, BranchFacts>> {
        Ok(HashMap::new())
    }

    /// Return true only when these exact commits are known to merge cleanly without touching a checkout.
    fn heads_merge_cleanly(&self, _repo_name: &str, _earlier: &str, _later: &str) -> bool {
        false
    }

    /// The base and head trees the `ratchet` check part measures a PR with, its head checked out at `cwd`.
    /// Default: none, so the part applies its rules to no measured rows.
    fn ratchet_lab(
        &self,
        _cfg: &RepoConfig,
        _cwd: &Path,
        _fixed_bugs: BTreeSet<u64>,
    ) -> Option<Box<dyn crate::ratchet::check::Lab>> {
        None
    }

    /// Merge `origin/<integration>` into the PR branch at `head` and push it. Default: nothing to do.
    fn update(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _issue: u64,
        _branch: &str,
        _head: &str,
    ) -> Result<UpdateOutcome> {
        Ok(UpdateOutcome::UpToDate)
    }

    /// Update a checkout that drive already prepared, with the original hook for custom managers.
    fn update_prepared(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        issue: u64,
        _cwd: &Path,
        branch: &str,
        head: &str,
    ) -> Result<UpdateOutcome> {
        self.update(repo_name, cfg, issue, branch, head)
    }

    /// The commit remote branch `branch` points at, or `None` when it does not exist. Default: none.
    fn remote_head(&self, _repo_name: &str, _cfg: &RepoConfig, _branch: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// Existing local worktree path for `issue`, if known, without running git or network commands.
    fn issue_worktree(&self, _repo_name: &str, _cfg: &RepoConfig, _issue: u64) -> Option<PathBuf> {
        None
    }

    /// Delete remote branch `branch`; a branch that is already gone is fine. Default: nothing to do.
    fn delete_branch(&self, _repo_name: &str, _cfg: &RepoConfig, _branch: &str) -> Result<()> {
        Ok(())
    }

    /// Current `HEAD` commit SHA in `cwd`, if verifiable. Default: `None` for non-git test managers.
    fn checked_out_head(&self, _cfg: &RepoConfig, _cwd: &Path) -> Result<Option<String>> {
        Ok(None)
    }

    /// Local branch at publication time. A detached Git HEAD has an empty branch name.
    fn checked_out_branch(&self, _cfg: &RepoConfig, _cwd: &Path) -> Result<Option<String>> {
        Ok(None)
    }

    /// Whether worktree `cwd` has uncommitted changes, if verifiable. Default: `None` for non-git test managers.
    fn is_dirty(&self, _cfg: &RepoConfig, _cwd: &Path) -> Result<Option<bool>> {
        Ok(None)
    }
}

pub struct GitWorktreeManager {
    pub work_dir: PathBuf,
}

fn lane_blocks_worktree_repair(lane: &LaneInfo, repo_name: &str, issue: u64, wt: &Path) -> bool {
    let same_issue = lane.repo.as_deref() == Some(repo_name) && lane.issue == Some(issue);
    let inside = !lane.cwd.is_empty() && crate::ops::path_eq_or_inside(Path::new(&lane.cwd), wt);
    (same_issue || inside) && !crate::shed::is_reapable_lane_state(&lane.state)
}

impl WorktreeManager for GitWorktreeManager {
    fn prepare(&self, repo_name: &str, cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf> {
        // Callers without a LaneRunner may prepare a healthy checkout but cannot establish idleness.
        let (paths, _) = prepare_issue(&self.work_dir, repo_name, cfg, issue, branch, |_| {
            anyhow::bail!("worktree repair requires a live lane check")
        })?;
        Ok(paths.worktree)
    }

    fn prepare_for_lane(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        issue: u64,
        branch: &str,
        lanes: &dyn LaneRunner,
    ) -> Result<(PathBuf, Option<PathBuf>)> {
        let (paths, saved) = prepare_issue(&self.work_dir, repo_name, cfg, issue, branch, |wt| {
            // Re-list right before moving anything. An unavailable Shed is not evidence of idleness.
            for lane in lanes.list_lanes(None)? {
                if lane_blocks_worktree_repair(&lane, repo_name, issue, wt) {
                    anyhow::bail!("worktree repair deferred while {} is active", lane.name);
                }
            }
            Ok(())
        })?;
        Ok((paths.worktree, saved))
    }

    fn issue_worktree(&self, repo_name: &str, _cfg: &RepoConfig, issue: u64) -> Option<PathBuf> {
        Some(self.work_dir.join(repo_name).join(format!("issue-{issue}")))
    }

    fn run_checks(&self, cwd: &Path, check_cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        run_check_command(cwd, check_cmd, env)
    }

    fn prepare_job(&self, repo_name: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(ensure_job_worktree(&self.work_dir, repo_name, cfg, job)?.worktree)
    }

    fn branch_facts(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        heads: &[String],
    ) -> Result<HashMap<String, BranchFacts>> {
        branch_facts(&self.work_dir, repo_name, cfg, heads)
    }

    fn heads_merge_cleanly(&self, repo_name: &str, earlier: &str, later: &str) -> bool {
        crate::worktree::heads_merge_cleanly(&self.work_dir, repo_name, earlier, later)
    }

    fn ratchet_lab(
        &self,
        cfg: &RepoConfig,
        cwd: &Path,
        fixed_bugs: BTreeSet<u64>,
    ) -> Option<Box<dyn crate::ratchet::check::Lab>> {
        Some(Box::new(
            crate::ratchet::lab::GitLab::new(
                cwd,
                &cfg.integration,
                cfg.ratchet_measure_max_minutes,
                cfg.ratchet_check_max_minutes,
            )
            .with_fixed_bugs(fixed_bugs),
        ))
    }

    fn update(&self, repo_name: &str, cfg: &RepoConfig, issue: u64, branch: &str, head: &str) -> Result<UpdateOutcome> {
        let cwd = self.prepare(repo_name, cfg, issue, branch)?;
        update_branch(cfg, &cwd, branch, head)
    }

    fn update_prepared(
        &self,
        _repo_name: &str,
        cfg: &RepoConfig,
        _issue: u64,
        cwd: &Path,
        branch: &str,
        head: &str,
    ) -> Result<UpdateOutcome> {
        update_branch(cfg, cwd, branch, head)
    }

    fn remote_head(&self, repo_name: &str, cfg: &RepoConfig, branch: &str) -> Result<Option<String>> {
        crate::worktree::remote_head(&self.work_dir, repo_name, cfg, branch)
    }

    fn delete_branch(&self, repo_name: &str, cfg: &RepoConfig, branch: &str) -> Result<()> {
        crate::worktree::delete_remote_branch(&self.work_dir, repo_name, cfg, branch)
    }

    fn checked_out_head(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
        crate::worktree::checked_out_head(cfg, cwd).map(Some)
    }

    fn checked_out_branch(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
        let name = crate::worktree::git_with_auth(cfg, &["branch", "--show-current"], Some(cwd))?;
        Ok(Some(name.trim().to_owned()))
    }

    fn is_dirty(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<bool>> {
        crate::worktree::is_dirty(cfg, cwd).map(Some)
    }
}

fn title_mentions_issue_exact(title: &str, issue: u64) -> bool {
    let needle = format!("#{issue}");
    let bytes = title.as_bytes();
    let mut start = 0;
    while let Some(rel) = title[start..].find(&needle) {
        let idx = start + rel;
        let before_ok = idx == 0 || !bytes.get(idx.saturating_sub(1)).is_some_and(u8::is_ascii_alphanumeric);
        let after = idx + needle.len();
        let after_ok = !bytes.get(after).is_some_and(u8::is_ascii_digit);
        if before_ok && after_ok {
            return true;
        }
        start = after;
    }
    false
}

/// Strictly match an OPEN same-repo PR to an issue:
/// 1. Authoritative `pr.issue == Some(issue)` (e.g. Anvil).
/// 2. Reject any PR explicitly belonging to another issue (`pr.issue == Some(other)`).
/// 3. Exact branch marker (`issue-<N>`, `drover/<N>`, `fix/<N>`, `feat/<N>`).
/// 4. Exact `#<N>` token in title (word-bounded; never arbitrary PR body mentions).
#[must_use]
pub fn match_pr_for_issue(issue: u64, prs: &[HostPr]) -> Option<HostPr> {
    let open_prs: Vec<&HostPr> = prs
        .iter()
        .filter(|p| p.state.eq_ignore_ascii_case("open") && p.same_repo)
        .collect();

    if let Some(pr) = open_prs.iter().find(|p| p.issue == Some(issue)) {
        return Some((*pr).clone());
    }

    let unowned: Vec<&HostPr> = open_prs.into_iter().filter(|p| p.issue.is_none()).collect();

    let branch_markers = [
        format!("issue-{issue}"),
        format!("drover/{issue}"),
        format!("fix/{issue}"),
        format!("feat/{issue}"),
    ];
    if let Some(pr) = unowned.iter().find(|p| {
        let b = p.head_branch.to_ascii_lowercase();
        branch_markers.iter().any(|m| b == *m || b.ends_with(&format!("/{m}")))
    }) {
        return Some((*pr).clone());
    }

    unowned
        .iter()
        .find(|p| title_mentions_issue_exact(&p.title, issue))
        .map(|p| (*p).clone())
}

/// Closing keywords that link a PR to an issue (case-insensitive, word-bounded).
const CLOSING_KEYWORDS: [&str; 9] = [
    "closes", "closed", "close", "fixes", "fixed", "fix", "resolves", "resolved", "resolve",
];

/// Extract issue numbers linked by `Closes/Fixes/Resolves #N` (and past/base tenses) in `text`.
#[must_use]
pub(crate) fn closing_issues(text: &str) -> Vec<u64> {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while bytes.get(i).is_some() {
        let before_ok = i == 0
            || !bytes
                .get(i.saturating_sub(1))
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        if before_ok {
            let rest = lower.get(i..).unwrap_or("");
            if let Some(kw) = CLOSING_KEYWORDS.iter().find(|k| rest.starts_with(**k)) {
                let mut pos = i + kw.len();
                let mut saw_sep = false;
                while let Some(&b) = lower_bytes.get(pos) {
                    if b.is_ascii_whitespace() || b == b':' {
                        saw_sep = true;
                        pos += 1;
                    } else {
                        break;
                    }
                }
                if saw_sep && lower_bytes.get(pos) == Some(&b'#') {
                    pos += 1;
                    let digit_start = pos;
                    while lower_bytes.get(pos).is_some_and(u8::is_ascii_digit) {
                        pos += 1;
                    }
                    let after_ok = !lower_bytes.get(pos).is_some_and(u8::is_ascii_alphanumeric);
                    if after_ok {
                        if let Some(n) = text.get(digit_start..pos).and_then(|s| s.parse::<u64>().ok()) {
                            if n > 0 && !out.contains(&n) {
                                out.push(n);
                            }
                            i = pos;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

/// Best-effort issue number linked to `pr`: authoritative `pr.issue`, else the first `Closes/Fixes/Resolves #N`
/// in `pr.body`.
#[must_use]
pub(crate) fn pr_linked_issue(pr: &HostPr) -> Option<u64> {
    pr.issue.or_else(|| closing_issues(&pr.body).into_iter().next())
}

/// Whether `pr` explicitly links `issue` via `pr.issue == Some(issue)` or `Closes/Fixes/Resolves #<issue>` in body.
/// Rejects any PR explicitly owned by a different issue (`pr.issue == Some(other)`).
#[must_use]
pub(crate) fn pr_links_issue(pr: &HostPr, issue: u64) -> bool {
    if let Some(linked) = pr.issue {
        return linked == issue;
    }
    closing_issues(&pr.body).contains(&issue)
}

fn is_pr_tracked_by_other(issue: u64, pr: &HostPr, entries: &[QueueEntry]) -> bool {
    entries.iter().any(|e| {
        !e.stage.is_terminal()
            && e.issue != issue
            && (e.pr_number == Some(pr.number) || e.workflow.pr_head_branch.as_deref() == Some(pr.head_branch.as_str()))
    })
}

/// Whether `pr` is on `entry`'s own implementation branch (`entry.workflow.impl_branch` or `drover/issue-<N>`).
fn is_own_impl_branch(entry: &QueueEntry, pr: &HostPr) -> bool {
    pr.head_branch == default_impl_branch(entry)
}

/// Consistent PR eligibility guard applied on first adoption and on every subsequent tick:
/// open, verified same-repo, targeting `cfg.integration`, non-spike, draft-eligible (for external branches;
/// PRs on the issue's own impl branch are always eligible even as drafts), not declined by the owner,
/// and not already tracked by another active queue item.
fn is_pr_eligible_for_entry(entry: &QueueEntry, cfg: &RepoConfig, pr: &HostPr, entries: &[QueueEntry]) -> bool {
    pr.state.eq_ignore_ascii_case("open")
        && pr.same_repo
        && pr.base_branch == cfg.integration
        && !pr.head_branch.starts_with(crate::spike::SPIKE_BRANCH_PREFIX)
        && (is_own_impl_branch(entry, pr) || is_auto_adopt_eligible(pr, cfg))
        && !entry.workflow.declined_prs.contains(&pr.number)
        && !is_pr_tracked_by_other(entry.issue, pr, entries)
}

/// Open eligible same-repo PRs targeting `cfg.integration` that link `entry.issue` (`pr.issue == Some(issue)` or
/// `Closes/Fixes/Resolves #N`), excluding spike branches, declined PRs, and PRs tracked by another active queue item.
#[must_use]
pub(crate) fn auto_adopt_candidates<'a>(
    entry: &QueueEntry,
    cfg: &RepoConfig,
    prs: &'a [HostPr],
    entries: &[QueueEntry],
) -> Vec<&'a HostPr> {
    let mut out: Vec<&HostPr> = prs
        .iter()
        .filter(|pr| is_pr_eligible_for_entry(entry, cfg, pr, entries) && pr_links_issue(pr, entry.issue))
        .collect();
    out.sort_by_key(|pr| pr.number);
    out
}

/// Match an eligible open PR for `entry` outside the first-adoption ask path.
/// When `entry.workflow.skip_auto_adopt` is set (owner chose "Start fresh"), only a new non-declined PR on
/// `default_impl_branch(entry)` (the persisted fresh branch or `drover/issue-<N>`) can match.
fn match_eligible_pr_for_entry(
    entry: &QueueEntry,
    cfg: &RepoConfig,
    prs: &[HostPr],
    entries: &[QueueEntry],
) -> Option<HostPr> {
    let eligible: Vec<HostPr> = prs
        .iter()
        .filter(|pr| is_pr_eligible_for_entry(entry, cfg, pr, entries))
        .cloned()
        .collect();
    if entry.workflow.skip_auto_adopt {
        let expected_branch = default_impl_branch(entry);
        return eligible
            .into_iter()
            .find(|p| p.head_branch == expected_branch && p.issue.is_none_or(|n| n == entry.issue));
    }
    if let Some(branch) = entry.workflow.impl_branch.as_deref() {
        if let Some(pr) = eligible
            .iter()
            .find(|p| p.head_branch == branch && p.issue.is_none_or(|n| n == entry.issue))
        {
            return Some(pr.clone());
        }
    }
    match_pr_for_issue(entry.issue, &eligible)
}

fn sync_snapshot_entry(snapshot_entries: &mut [QueueEntry], updated: &QueueEntry) {
    if let Some(slot) = snapshot_entries.iter_mut().find(|e| e.issue == updated.issue) {
        *slot = updated.clone();
    }
}

const DEFAULT_AUTO_ADOPT_DRAFT_AUTHORS: &[&str] = &[
    "owner",
    "drover",
    "claude",
    "codex",
    "t3",
    "t3-code",
    "antigravity",
    "antigravity-acp",
];

/// Whether a single matched PR is eligible for automatic adoption on first `impl` spawn:
/// ready PRs are always eligible; draft PRs are eligible only when owned by the owner, the repo's configured
/// `agent`, or an author in `cfg.auto_adopt_draft_authors` (defaulting to [`DEFAULT_AUTO_ADOPT_DRAFT_AUTHORS`]).
#[must_use]
pub(crate) fn is_auto_adopt_eligible(pr: &HostPr, cfg: &RepoConfig) -> bool {
    if !pr.draft {
        return true;
    }
    let Some(author) = pr.author.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return cfg.provider == ProviderKind::Anvil;
    };
    let slug_owner = cfg.slug.split_once('/').map(|(owner, _)| owner);
    if slug_owner.is_some_and(|owner| owner.eq_ignore_ascii_case(author)) {
        return true;
    }
    if !cfg.agent.is_empty() && cfg.agent.eq_ignore_ascii_case(author) {
        return true;
    }
    match &cfg.auto_adopt_draft_authors {
        Some(authors) => authors
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .any(|a| a.eq_ignore_ascii_case(author)),
        None => DEFAULT_AUTO_ADOPT_DRAFT_AUTHORS
            .iter()
            .any(|a| a.eq_ignore_ascii_case(author)),
    }
}

#[must_use]
pub fn parse_review_verdict(output: &str) -> Option<&str> {
    for line in output.lines().rev() {
        let trimmed = line.trim();
        let upper = trimmed.to_ascii_uppercase();
        if upper.contains("VERDICT: PASS") || upper == "PASS" {
            return Some("PASS");
        }
        if upper.contains("VERDICT: FAIL") || upper == "FAIL" {
            return Some("FAIL");
        }
    }
    None
}

fn record_failed_head(entry: &mut QueueEntry, sha: &str) {
    if !sha.is_empty() && !entry.failed_heads.iter().any(|h| h.eq_ignore_ascii_case(sha)) {
        entry.failed_heads.push(sha.to_string());
    }
}

/// Max characters of a pre-impl stage's notes kept for the issue comment and impl prompt.
const STAGE_NOTES_MAX_CHARS: usize = 12_000;

/// `workflow.notes` key holding the `## Not fixed` refs of the architect lane's whole output, parsed before its notes
/// are cut to [`STAGE_NOTES_MAX_CHARS`]: a section near the top of a long note must still keep those children open.
pub(crate) const ARCHITECT_NOT_FIXED_NOTE: &str = "architect_not_fixed";

/// `workflow.notes` key holding the findings of the last failed review, verify or check run, for the next fix prompt.
pub(crate) const LAST_FAILURE_NOTE: &str = "last_failure";

/// `workflow.notes` key holding the head SHA [`LAST_FAILURE_NOTE`] was found at.
pub(crate) const LAST_FAILURE_HEAD_NOTE: &str = "last_failure_head";

/// Max characters of a failed review's output kept as its findings.
const FINDINGS_MAX_CHARS: usize = 3000;

/// Keep `findings` (what failed at `head`) for the next fix round.
pub(crate) fn record_findings(entry: &mut QueueEntry, head: Option<&str>, findings: &str) {
    if findings.trim().is_empty() {
        return;
    }
    entry
        .workflow
        .notes
        .insert(LAST_FAILURE_NOTE.into(), findings.trim().to_string());
    match head {
        Some(h) => entry
            .workflow
            .notes
            .insert(LAST_FAILURE_HEAD_NOTE.into(), h.to_string()),
        None => entry.workflow.notes.remove(LAST_FAILURE_HEAD_NOTE),
    };
}

fn clear_findings(entry: &mut QueueEntry) {
    entry.workflow.notes.remove(LAST_FAILURE_NOTE);
    entry.workflow.notes.remove(LAST_FAILURE_HEAD_NOTE);
}

/// The fix-prompt section quoting the findings recorded at `head`. Findings from another head are stale (a later
/// push was already checked or reviewed again), so they are left out.
pub(crate) fn findings_section(entry: &QueueEntry, head: &str) -> String {
    let Some(findings) = entry.workflow.notes.get(LAST_FAILURE_NOTE) else {
        return String::new();
    };
    if entry
        .workflow
        .notes
        .get(LAST_FAILURE_HEAD_NOTE)
        .is_some_and(|h| !h.eq_ignore_ascii_case(head))
    {
        return String::new();
    }
    format!(
        "\n## Findings to fix\nThe failed run at this head reported the points below. Address every one of them, \
         and say in your final message how each was fixed.\n\n{findings}\n"
    )
}

/// What every lane spawned for one repo shares.
pub(crate) struct LaneCtx<'a> {
    pub(crate) repo_name: &'a str,
    pub(crate) cfg: &'a RepoConfig,
    pub(crate) lanes: &'a dyn LaneRunner,
    host_tools: &'a [HostToolConfig],
    policy_file: Option<&'a Path>,
    pub(crate) store: StoreAccess<'a>,
    accounts: LaneAccounts<'a>,
}

/// Parameters for [`LaneCtx::claim_and_spawn`].
pub(crate) struct SpawnRequest<'a> {
    pub(crate) expected_stage: IssueStage,
    pub(crate) target_stage: IssueStage,
    pub(crate) expected_pr: ExpectedPrState,
    pub(crate) role: &'a str,
    pub(crate) cwd: PathBuf,
    pub(crate) prompt: String,
    pub(crate) reviewer: bool,
    pub(crate) actor: &'a str,
}

impl LaneCtx<'_> {
    pub(crate) fn prepare(
        &self,
        worktrees: &dyn WorktreeManager,
        issue: u64,
        branch: &str,
        actor: &str,
    ) -> Result<PathBuf> {
        let (cwd, saved) = worktrees.prepare_for_lane(self.repo_name, self.cfg, issue, branch, self.lanes)?;
        if let Some(saved) = saved {
            self.store.with(|s| {
                s.append_event(
                    self.repo_name,
                    Some(issue),
                    "worktree-repaired",
                    actor,
                    &json!({"branch": branch, "path": cwd, "saved": saved}),
                )
            })?;
        }
        Ok(cwd)
    }

    /// Repo conventions, host tools for `role`, and fleet policy, as a prompt section.
    pub(crate) fn conventions(&self, role: &str, cwd: &Path) -> String {
        format!(
            "{}{}{}",
            RepoConventions::load(cwd).prompt_section(),
            host_tools_prompt_section(self.host_tools, self.repo_name, role, &self.cfg.host_tools_skip, cwd),
            policy_prompt_section(self.policy_file),
        )
    }

    /// Spawn the `role` lane for `issue`; reviewer roles use the review agent/model/effort. Returns the lane name.
    fn spawn(&self, issue: u64, role: &str, cwd: PathBuf, prompt: String, reviewer: bool) -> Result<String> {
        let cfg = self.cfg;
        let (agent, model, effort) = if reviewer {
            (
                cfg.review_agent.clone().unwrap_or_else(|| cfg.agent.clone()),
                cfg.review_model.clone().or_else(|| cfg.model.clone()),
                cfg.review_effort.clone().or_else(|| cfg.effort.clone()),
            )
        } else {
            (cfg.agent.clone(), cfg.model.clone(), cfg.effort.clone())
        };
        let name = default_lane_name(self.repo_name, issue, role);
        let mcp_servers = lane_mcp_servers(&cwd, &cfg.mcp)?;
        let account = self.accounts.for_spawn(self.store, &agent, cfg.account.as_deref())?;
        let mut env = cfg.lane_env();
        if role == "verify" {
            crate::har::clear_har_files(&cwd);
            env.insert(
                crate::har::HAR_DIR_ENV.to_string(),
                crate::har::resolve_verify_har_dir(&cwd).display().to_string(),
            );
        }
        self.lanes.spawn_lane(&SpawnSpec {
            name: name.clone(),
            repo: self.repo_name.to_string(),
            issue,
            role: role.into(),
            cwd,
            agent,
            model,
            effort,
            account,
            prompt,
            env,
            mcp_servers,
        })?;
        Ok(name)
    }

    /// Atomically claim `entry` (`expected_stage -> target_stage`), spawn its Shed lane, and commit `entry` +
    /// optional event in one transaction.
    ///
    /// - Returns `Ok(None)` without calling Shed if `entry` was concurrently parked, removed, changed stage, changed
    ///   PR identity/head, given an open ask, given an unresolved blocker, or already has a lane.
    /// - Rolls back the claim to `expected_stage` if spawning fails.
    /// - Closes the newly spawned lane if the row was concurrently removed while Shed was spawning it (or on DB error).
    pub(crate) fn claim_and_spawn<S: std::hash::BuildHasher>(
        &self,
        entry: &mut QueueEntry,
        req: SpawnRequest<'_>,
        done_issues: &HashSet<u64, S>,
        prepare_commit: impl FnOnce(&mut QueueEntry),
        make_event: impl FnOnce(&str) -> Option<(String, serde_json::Value)>,
    ) -> Result<Option<String>> {
        let Some(claim) = self.store.with(|s| {
            s.queue_claim_spawn(
                self.repo_name,
                entry.issue,
                req.expected_stage,
                req.target_stage,
                &req.expected_pr,
                done_issues,
            )
        })?
        else {
            return Ok(None);
        };
        let cwd_for_cleanup = (req.role == "verify").then(|| req.cwd.clone());
        let lane_name = match self.spawn(entry.issue, req.role, req.cwd, req.prompt, req.reviewer) {
            Ok(name) => name,
            Err(err) => {
                drop(self.store.with(|s| {
                    s.queue_release_spawn(
                        self.repo_name,
                        entry.issue,
                        req.target_stage,
                        req.expected_stage,
                        claim.prev_waiting.as_deref(),
                    )
                }));
                return Err(err);
            }
        };
        entry.stage = req.target_stage;
        entry.lane = Some(lane_name.clone());
        entry.updated_at = Store::now_ts();
        prepare_commit(entry);
        let ev = make_event(&lane_name);
        let commit_res = self.store.with(|s| {
            let ev_ref = ev.as_ref().map(|(k, v)| (k.as_str(), v));
            s.queue_commit_spawn(entry, &req.expected_pr, ev_ref, req.actor)
        });
        match commit_res {
            Ok(true) => Ok(Some(lane_name)),
            Ok(false) => {
                drop(self.lanes.close_lane(&lane_name));
                if let Some(cwd) = cwd_for_cleanup {
                    crate::har::clear_har_files(&cwd);
                }
                Ok(None)
            }
            Err(err) => {
                drop(self.lanes.close_lane(&lane_name));
                if let Some(cwd) = cwd_for_cleanup {
                    crate::har::clear_har_files(&cwd);
                }
                Err(err)
            }
        }
    }
}

/// The impl prompt's Anvil PR step: `anvil prs create`, or the same fields sent by `POST`
/// to `/api/v1/repos/{repo}/prs`, with `"issue": <N>` so Anvil links the PR to its issue.
pub(crate) fn anvil_pr_howto(cfg: &RepoConfig, branch: &str, title: &str, issue: u64) -> String {
    let base = cfg
        .api_url
        .as_deref()
        .unwrap_or("http://127.0.0.1:7781")
        .trim_end_matches('/');
    let repo = cfg.slug.rsplit('/').next().unwrap_or(&cfg.slug);
    let body = json!({
        "head_branch": branch,
        "base_branch": cfg.integration,
        "title": title,
        "body": format!("Fixes #{issue}"),
        "issue": issue,
    })
    .to_string()
    .replace('\'', "'\\''");
    format!(
        "When finished, run tests, commit and `git push -u origin {branch}`, then open the PR on Anvil with `anvil prs create` (head `{branch}`, base `{}`, `--issue {issue}`) or its API:\n`curl -sS -X POST {base}/api/v1/repos/{repo}/prs -H 'Content-Type: application/json' -d '{body}'`\nKeep `\"issue\": {issue}` so Anvil links the PR to the issue. Exit cleanly once the PR is created.",
        cfg.integration
    )
}

/// How a lane changes its PR's body: drive pushes the file before the next check run.
fn pr_body_howto() -> String {
    format!(
        "To set or refresh the PR body (for example a new head sha after a push), write the whole \
         body to `{}` in this worktree: drover pushes it to the PR before the next check run, then \
         removes the file. If the host refuses it, the body is kept in `{}`: write the \
         file again to retry.",
        crate::needs::path(crate::needs::Need::PrBody),
        pr_body::FAILED_BODY,
    )
}

/// Both ordinary fixes and merge-conflict repairs must leave evidence for the final push.
fn fix_handoff(branch: &str, integration: &str) -> String {
    let body = pr_body::LANE_BODY;
    let check = crate::needs::gatekeeper_check_cmd();
    format!(
        "Commit and push to `{branch}`. Before finishing, check the exact pushed HEAD.\n\
         Update the full PR body in `{body}` with the current SHA (`git rev-parse HEAD`) and test evidence. \
         Preserve the issue link and human summary. Leave this file uncommitted for Drover to publish before checks.\n\
         Run the repo's check command. For Gatekeeper use `GATEKEEPER_HEAD=$(git rev-parse HEAD) \
         {check} --base origin/{integration} --pr-body {body}`. Fix failures locally, including \
         core/duplication, rust/complexity, core/test-health and core/pr-body. After any new push, refresh \
         the SHA and rerun checks until green. Report the final SHA and results, or the exact blocker."
    )
}

fn review_guidance(round: u32, max_rounds: u32) -> String {
    let scope = if round >= 5 {
        "Convergence mode. Emit `VERDICT: FAIL` only for P0/P1 blockers (correctness bugs, security \
         vulnerabilities, data loss, broken requirements or regressions). Otherwise emit `VERDICT: PASS` \
         and list any minor, theoretical or style concerns as concise follow-up recommendations in the review comment."
    } else {
        "Perform a full review and report actionable defects."
    };
    format!(
        "Review round {round}/{max_rounds}. Check correctness, invariants, security, tests, and edge cases. {scope}\n\
         After a pure-update merge, a passing `drover/checks` on this exact head is authoritative for those \
         checks. Do not fail solely because the PR body still cites the pre-merge SHA."
    )
}

/// The default implementation branch for `entry`: its persisted fresh branch if allocated, else `drover/issue-<N>`.
pub(crate) fn default_impl_branch(entry: &QueueEntry) -> String {
    entry
        .workflow
        .impl_branch
        .clone()
        .unwrap_or_else(|| format!("drover/issue-{}", entry.issue))
}

fn pr_branch(matched_pr: Option<&HostPr>, entry: &QueueEntry) -> String {
    matched_pr
        .map(|p| p.head_branch.clone())
        .or_else(|| entry.workflow.pr_head_branch.clone())
        .unwrap_or_else(|| default_impl_branch(entry))
}

/// Resolve the branch for an `impl` lane. If a PR is already tracked or matched, reuse its branch.
/// Otherwise prefer `default_impl_branch(entry)`, allocating a distinct `drover/issue-<N>-fresh-<k>`
/// branch when the candidate is occupied by an existing open/declined PR, another active queue entry,
/// or an existing remote branch on a first fresh spawn (so "Start fresh" never pushes over a declined PR).
fn resolve_impl_branch(
    repo_name: &str,
    cfg: &RepoConfig,
    worktrees: &dyn WorktreeManager,
    entry: &QueueEntry,
    matched_pr: Option<&HostPr>,
    prs: &[HostPr],
    snapshot_entries: &[QueueEntry],
) -> String {
    if let Some(branch) = matched_pr
        .map(|p| p.head_branch.as_str())
        .or(entry.workflow.pr_head_branch.as_deref())
    {
        return branch.to_string();
    }
    let check_remote = entry.workflow.skip_auto_adopt && entry.workflow.impl_attempts == 0;
    let is_occupied = |candidate: &str| -> bool {
        let taken_by_pr = prs.iter().any(|p| {
            p.head_branch == candidate
                && (p.state.eq_ignore_ascii_case("open") || entry.workflow.declined_prs.contains(&p.number))
        });
        if taken_by_pr {
            return true;
        }
        let taken_by_other_entry = snapshot_entries.iter().any(|e| {
            !e.stage.is_terminal()
                && e.issue != entry.issue
                && (e.workflow.pr_head_branch.as_deref() == Some(candidate)
                    || e.workflow.impl_branch.as_deref() == Some(candidate))
        });
        if taken_by_other_entry {
            return true;
        }
        check_remote
            && worktrees
                .remote_head(repo_name, cfg, candidate)
                .ok()
                .flatten()
                .is_some()
    };
    if let Some(existing) = entry.workflow.impl_branch.as_deref() {
        if !is_occupied(existing) {
            return existing.to_string();
        }
    }
    allocate_fresh_branch(entry.issue, is_occupied)
}

fn diff_excerpt(host: &dyn RepoHost, pr_number: u64) -> String {
    host.pr_diff(pr_number)
        .unwrap_or_default()
        .chars()
        .take(12_000)
        .collect()
}

/// Keep the last `max` characters of `text`, trimmed.
fn tail_chars(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    let skip = trimmed.chars().count().saturating_sub(max);
    trimmed.chars().skip(skip).collect()
}

/// Prefix of the `waiting` text of an issue whose merge a `drover land pause` holds.
pub(crate) const LAND_HOLD_WAIT: &str = "landing paused";

/// The `waiting` text of an issue ready to merge while `hold` stands.
pub(crate) fn land_hold_wait_reason(hold: &LandHold) -> String {
    let scope = if hold.scope == FLEET_SCOPE {
        "fleet-wide"
    } else {
        "for this repo"
    };
    if hold.reason.trim().is_empty() {
        format!("{LAND_HOLD_WAIT} {scope}")
    } else {
        format!("{LAND_HOLD_WAIT} {scope}: {}", hold.reason.trim())
    }
}

/// Notes from finished pre-impl stages, as an impl-prompt section.
fn stage_notes_section(entry: &QueueEntry) -> String {
    let mut out = String::new();
    for stage in PreImplStage::ALL {
        if let Some(notes) = entry.workflow.notes.get(stage.as_str()) {
            out.push_str(&format!("\n## {} stage notes\n{}\n", stage.as_str(), notes.trim()));
        }
    }
    out.push_str(&owner_notes_section(entry));
    out
}

/// The owner's `drover amend` notes, as a prompt section; they override the issue text where the two disagree.
pub(crate) fn owner_notes_section(entry: &QueueEntry) -> String {
    entry
        .workflow
        .notes
        .get(crate::amend::OWNER_NOTES_KEY)
        .map(|n| n.trim())
        .filter(|n| !n.is_empty())
        .map_or_default(|n| format!("\n## Owner amendments (these override the issue text)\n{n}\n"))
}

/// Close a merged issue on the host. A failure does not stop the merge bookkeeping, but it is logged as a
/// `close-issue-failed` event and a report line so the still-open issue is visible.
pub(crate) fn close_issue_best_effort(
    host: &dyn RepoHost,
    store: StoreAccess<'_>,
    actor: &str,
    entry: &QueueEntry,
    report: &mut DriveReport,
) -> Result<()> {
    if let Err(e) = host.close_issue(entry.issue) {
        store.with(|s| {
            s.append_event(
                &entry.repo,
                Some(entry.issue),
                "close-issue-failed",
                actor,
                &json!({"error": e.to_string()}),
            )
        })?;
        report.actions.push(format!(
            "{}#{}: closing the issue on the host failed: {e}",
            entry.repo, entry.issue
        ));
    }
    Ok(())
}

/// Best-effort attach the host issue's labels onto a `"merged"` event payload so drover's event log
/// can identify fixed bug/`repro` issues without calling the host later.
fn attach_issue_labels(host: &dyn RepoHost, issue: u64, data: &mut serde_json::Value) {
    if let Ok(hi) = host.get_issue(issue) {
        if !hi.labels.is_empty() {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("labels".into(), json!(hi.labels));
            }
        }
    }
}

/// Record a finished review (stage 0) or verify (stage 1) lane's verdict.
fn record_fail_verdict(host: &dyn RepoHost, entry: &mut QueueEntry, stage: &str, findings: &str) {
    let head = entry.head_sha.clone();
    if let Some(sha) = &head {
        record_failed_head(entry, sha);
    }
    if findings.is_empty() {
        return;
    }
    record_findings(entry, head.as_deref(), findings);
    let at = match (entry.pr_number, head.as_deref()) {
        (Some(pr), Some(h)) => format!(" on PR #{pr} at `{h}`"),
        (Some(pr), None) => format!(" on PR #{pr}"),
        (None, Some(h)) => format!(" at `{h}`"),
        (None, None) => String::new(),
    };
    drop(host.comment_issue(
        entry.issue,
        &format!("### {stage} verdict: FAIL{at}\n\nThe next fix round gets these findings.\n\n{findings}"),
    ));
}

#[allow(
    clippy::too_many_arguments,
    reason = "harvest helper updates store, host comments, entry and report"
)]
fn harvest_verdict(
    host: &dyn RepoHost,
    store: StoreAccess<'_>,
    repo_name: &str,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    out: &str,
    max_rounds: u32,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let stage = entry.stage.as_str();
    let Some(v) = parse_review_verdict(out) else {
        let ev = (
            "lane-ended",
            json!({"lane": lane_name, "stage": stage, "note": "no verdict emitted", "round": entry.round.saturating_add(1)}),
        );
        return count_failed_lane_round(
            store,
            actor,
            entry,
            lane_name,
            "no verdict emitted",
            ev,
            max_rounds,
            report,
            opened_asks,
        );
    };
    if entry.stage == IssueStage::Verify {
        entry.workflow.verify = entry
            .head_sha
            .clone()
            .map(|sha| StageVerdict { sha, pass: v == "PASS" });
    } else {
        entry.last_verdict = Some(v.to_string());
    }
    let findings = tail_chars(out, FINDINGS_MAX_CHARS);
    if v == "FAIL" {
        record_fail_verdict(host, entry, stage, &findings);
    } else {
        clear_findings(entry);
    }
    let kind = format!("{stage}-verdict");
    let data = json!({"verdict": v, "head_sha": entry.head_sha, "tail": tail_chars(out, 1200)});
    store.with(|s| s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[(&kind, data)], actor))?;
    report
        .actions
        .push(format!("{repo_name}#{}: harvested {stage} verdict {v}", entry.issue));
    Ok(())
}

/// Count a stage lane (design, architect, review, verify) that ended without its result as a failed round.
///
/// The stage stays where it is, so the next tick spawns the lane again; once `max_rounds` attempts are spent the
/// issue waits on an owner ask instead of respawning forever. Retrying from that ask allows one more attempt.
#[allow(
    clippy::too_many_arguments,
    reason = "escalation helper updates store, entry, report, and newly opened asks"
)]
fn count_failed_lane_round(
    store: StoreAccess<'_>,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    why: &str,
    event: (&str, serde_json::Value),
    max_rounds: u32,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let stage = entry.stage.as_str();
    entry.round = entry.round.saturating_add(1);
    if entry.round < max_rounds {
        store.with(|s| s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[event], actor))?;
        report.actions.push(format!(
            "{}#{}: {stage} stage left undone ({why}); round {}/{max_rounds}, respawning next tick",
            entry.repo, entry.issue, entry.round
        ));
        return Ok(());
    }
    let prompt = format!(
        "{}#{} {stage} lane `{lane_name}` ended without a result ({why}) after {} round(s) — how should we proceed?",
        entry.repo, entry.issue, entry.round
    );
    let options = [format!("Retry {stage} lane"), PARK_OPTION.into()];
    let pending = PendingDriveAsk::Standard {
        kind: "owner",
        question: &prompt,
        options: &options,
        waiting: None,
    };
    if let Some((ask, created)) =
        store.with(|s| s.queue_save_drive_with_ask(entry, Some(pending), Some(lane_name), &[event], actor))?
    {
        if created {
            opened_asks.push(ask.clone());
        }
        report.actions.push(format!(
            "{}#{}: {stage} stage left undone ({why}); {} round(s) spent, escalated ask {}",
            entry.repo, entry.issue, entry.round, ask.id
        ));
    }
    Ok(())
}

/// Record a finished design/architect lane: mark the stage done, keep its notes, and post them on the issue.
///
/// With `approve` (`approve_pre_impl`), the issue then waits on an owner approval ask carrying the stage's notes and
/// the `docs/design/*.png` mockups found in the lane's worktree `cwd`; the next stage only runs once it is approved.
///
/// A lane whose output could not be read, or was empty, leaves the stage undone (a `stage-empty` event) and counts
/// as a failed round (see [`count_failed_lane_round`]): an impl lane must never start without the notes, and a
/// rethink issue's children must never be closed on a design nobody wrote.
fn apply_pre_impl_notes(host: &dyn RepoHost, entry: &mut QueueEntry, stage: &str, out: &str) -> String {
    if entry.stage == IssueStage::Architect {
        let mut keep: Vec<u64> = crate::rethink::not_fixed(&[out]).into_iter().collect();
        keep.sort_unstable();
        if keep.is_empty() {
            entry.workflow.notes.remove(ARCHITECT_NOT_FIXED_NOTE);
        } else {
            let refs: Vec<String> = keep.iter().map(|n| format!("- #{n}")).collect();
            entry.workflow.notes.insert(
                ARCHITECT_NOT_FIXED_NOTE.into(),
                format!("## Not fixed\n{}", refs.join("\n")),
            );
        }
    }
    let notes = tail_chars(out, STAGE_NOTES_MAX_CHARS);
    drop(host.comment_issue(entry.issue, &format!("**drover {stage} stage**\n\n{notes}")));
    entry.workflow.notes.insert(stage.to_string(), notes.clone());
    if !entry.workflow.done.iter().any(|d| d == stage) {
        entry.workflow.done.push(stage.to_string());
    }
    if let Some(pre) = PreImplStage::from_role(stage) {
        entry.workflow.notes.remove(&stage_feedback_key(pre));
    }
    notes
}

#[allow(
    clippy::too_many_arguments,
    reason = "harvest helper updates store, host comments, entry and report"
)]
fn harvest_pre_impl(
    host: &dyn RepoHost,
    store: StoreAccess<'_>,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    out: Result<String>,
    max_rounds: u32,
    approve: bool,
    images: &[String],
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let stage = entry.stage.as_str();
    let out = match out {
        Ok(out) if !out.trim().is_empty() => out,
        other => {
            let why = other.map_or_else(
                |e| format!("lane output unreadable: {e:#}"),
                |_| "no notes emitted".into(),
            );
            let ev = (
                "stage-empty",
                json!({"stage": stage, "note": why, "round": entry.round.saturating_add(1)}),
            );
            return count_failed_lane_round(
                store,
                actor,
                entry,
                lane_name,
                &why,
                ev,
                max_rounds,
                report,
                opened_asks,
            );
        }
    };
    let notes = apply_pre_impl_notes(host, entry, stage, &out);
    let stage_done = (
        "stage-done",
        json!({"stage": stage, "has_notes": entry.workflow.notes.contains_key(stage)}),
    );
    if let Some(pre) = PreImplStage::from_role(stage).filter(|_| approve) {
        open_stage_approval(
            store,
            actor,
            entry,
            lane_name,
            pre,
            &notes,
            images,
            stage_done,
            report,
            opened_asks,
        )?;
    } else {
        store.with(|s| s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[stage_done], actor))?;
    }
    report
        .actions
        .push(format!("{}#{}: harvested {stage} stage", entry.repo, entry.issue));
    Ok(())
}

/// Most characters of a stage's notes quoted on its approval ask; the full notes are on the issue.
const APPROVAL_SUMMARY_MAX_CHARS: usize = 2_000;

/// Atomically persist `entry`'s finished `stage` and pause it on the owner approval ask with mockups attached.
#[allow(
    clippy::too_many_arguments,
    reason = "approval ask helper updates store, entry, report, and newly opened asks"
)]
fn open_stage_approval(
    store: StoreAccess<'_>,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    stage: PreImplStage,
    notes: &str,
    images: &[String],
    stage_done: (&str, serde_json::Value),
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let name = stage.as_str();
    let attached = match images.len() {
        0 => String::new(),
        1 => " (1 mockup attached)".into(),
        n => format!(" ({n} mockups attached)"),
    };
    let question = format!(
        "{}#{} {name} stage is ready for owner approval{attached}.\n\n{}\n\nApprove to continue, request revisions \
         (or reply with feedback) to rerun the {name} stage, or park the issue. The full notes are on the issue.",
        entry.repo,
        entry.issue,
        tail_chars(notes, APPROVAL_SUMMARY_MAX_CHARS),
    );
    let pending = PendingDriveAsk::StageApproval {
        stage,
        question: &question,
        images,
    };
    if let Some((ask, created)) =
        store.with(|s| s.queue_save_drive_with_ask(entry, Some(pending), Some(lane_name), &[stage_done], actor))?
    {
        if created {
            opened_asks.push(ask.clone());
        }
        report.actions.push(format!(
            "{}#{}: {name} stage awaits owner approval, opened ask {} with {} image(s)",
            entry.repo,
            entry.issue,
            ask.id,
            ask.images.len()
        ));
    }
    Ok(())
}

/// An `impl` lane exiting in fewer than this many seconds without opening a PR is treated as a quick crash and
/// backed off before respawning so transient infra failures do not burn all attempts immediately.
pub(crate) const IMPL_FAST_EXIT_SECS: i64 = 120;

/// Exponential backoff delays (seconds) for quick pre-PR `impl` exits: 30s -> 1m -> 2m -> 5m (capped).
pub(crate) const IMPL_RETRY_BACKOFF_SECS: [i64; 4] = [30, 60, 120, 300];

/// Backoff delay (seconds) for `attempts` quick pre-PR `impl` exits, or `None` when the lane ran at least
/// [`IMPL_FAST_EXIT_SECS`] (not a quick crash).
#[must_use]
pub(crate) fn impl_retry_backoff_secs(attempts: u32, elapsed_secs: Option<i64>) -> Option<i64> {
    if attempts == 0 || elapsed_secs.is_some_and(|e| e >= IMPL_FAST_EXIT_SECS) {
        return None;
    }
    let last = IMPL_RETRY_BACKOFF_SECS.len().saturating_sub(1);
    let idx = usize::try_from(attempts.saturating_sub(1)).unwrap_or(last).min(last);
    IMPL_RETRY_BACKOFF_SECS.get(idx).copied()
}

/// Reliable terminal-state timestamp (unix seconds) for a finished lane, or `None` when the exit time is unknown or
/// unreliable (for example a lost process reaped after a Shed restart without an exit status, or an `asleep` session
/// whose `since` records hibernation rather than turn completion).
#[must_use]
fn impl_terminal_ts(lane: &LaneInfo) -> Option<i64> {
    match lane.state.as_str() {
        "done" => lane.since,
        "exited" | "gone" if lane.exit.is_some() => lane.since,
        _ => None,
    }
}

/// Host PR snapshot for a single drive tick, refreshed once after Shed's lane listing before any pre-PR `impl`
/// failure or escalation is recorded against potentially stale PR data. Also caches direct `get_pr` lookups for
/// tracked PRs outside the host's bounded `list_prs` page.
struct PrSnapshot<'a> {
    host: &'a dyn RepoHost,
    cfg: &'a RepoConfig,
    prs: Vec<HostPr>,
    failed_lookups: HashMap<u64, String>,
    refreshed_after_lanes: bool,
}

impl PrSnapshot<'_> {
    /// Return PR `pr_number` from the snapshot, fetching it directly via `host.get_pr` if it was outside the
    /// bounded `list_prs` page. Caches both hits and failures for the remainder of the tick.
    fn lookup_tracked_pr(&mut self, pr_number: u64) -> std::result::Result<HostPr, String> {
        if let Some(pr) = self.prs.iter().find(|p| p.number == pr_number) {
            return Ok(pr.clone());
        }
        if let Some(err) = self.failed_lookups.get(&pr_number) {
            return Err(err.clone());
        }
        match self.host.get_pr(pr_number) {
            Ok(pr) => {
                self.prs.push(pr.clone());
                Ok(pr)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                self.failed_lookups.insert(pr_number, msg.clone());
                Err(msg)
            }
        }
    }

    fn has_open_pr(&mut self, entry: &QueueEntry, entries: &[QueueEntry]) -> Result<bool> {
        if let Some(n) = entry.pr_number {
            match self.lookup_tracked_pr(n) {
                Ok(pr) if pr.state.eq_ignore_ascii_case("open") => return Ok(true),
                Ok(_) => {}
                Err(err) if entry.stage == IssueStage::Impl => {
                    anyhow::bail!("PR #{n} lookup failed during impl harvest: {err}");
                }
                Err(_) => return Ok(true),
            }
        }
        Ok(match_eligible_pr_for_entry(entry, self.cfg, &self.prs, entries).is_some())
    }

    /// Check whether `entry` has an open PR, refreshing from the host once after `list_lanes` before treating an
    /// `impl` lane as having ended without opening a PR.
    fn has_open_pr_for_impl_harvest(&mut self, entry: &QueueEntry, entries: &[QueueEntry]) -> Result<bool> {
        if self.has_open_pr(entry, entries)? {
            return Ok(true);
        }
        if entry.stage == IssueStage::Impl && !self.refreshed_after_lanes {
            self.prs = self.host.list_open_prs()?;
            self.failed_lookups.clear();
            self.refreshed_after_lanes = true;
            return self.has_open_pr(entry, entries);
        }
        Ok(false)
    }
}

/// Update pre-PR `impl` retry counters and backoff when an `impl` lane finishes without opening a PR.
/// Uses `ended_at` (a reliable terminal-state timestamp) rather than harvest time so delayed harvests never bypass
/// quick-crash backoff; unknown exit times (`None`) are handled conservatively with backoff.
/// Returns `(escalation_prompt, backoff_secs)`.
fn record_impl_no_pr(
    repo_name: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    ended_at: Option<i64>,
    max_rounds: u32,
    report: &mut DriveReport,
) -> (Option<String>, Option<i64>) {
    entry.workflow.impl_attempts = entry.workflow.impl_attempts.saturating_add(1);
    let attempts = entry.workflow.impl_attempts;
    let elapsed = entry
        .workflow
        .impl_started_at
        .zip(ended_at)
        .map(|(started, ended)| ended.min(entry.updated_at).saturating_sub(started));
    entry.workflow.impl_started_at = None;
    if attempts >= max_rounds {
        entry.workflow.impl_retry_after = None;
        let prompt = format!(
            "{repo_name}#{} impl lane `{lane_name}` ended without opening a PR after {attempts} attempt(s) — how should we proceed?",
            entry.issue
        );
        return (Some(prompt), None);
    }
    let backoff = impl_retry_backoff_secs(attempts, elapsed);
    if let Some(delay) = backoff {
        entry.workflow.impl_retry_after = Some(entry.updated_at.saturating_add(delay));
        entry.waiting = Some(format!("impl retry backoff ({delay}s remaining)"));
        report.actions.push(format!(
            "{repo_name}#{}: impl lane {lane_name} ended without opening a PR (attempt {attempts}/{max_rounds}); backing off {delay}s",
            entry.issue
        ));
    } else {
        entry.workflow.impl_retry_after = None;
    }
    (None, backoff)
}

/// Record a finished `impl` or `fix` lane, escalating atomically with the queue update once `max_rounds` pre-PR
/// impl attempts end without opening a PR.
#[allow(
    clippy::too_many_arguments,
    reason = "harvest helper updates store, entry, PR snapshot, report, and newly opened asks"
)]
fn harvest_impl_or_fix(
    store: StoreAccess<'_>,
    repo_name: &str,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    ended_at: Option<i64>,
    pr_snapshot: &mut PrSnapshot<'_>,
    harvest_entries: &[QueueEntry],
    max_rounds: u32,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let has_open_pr = pr_snapshot.has_open_pr_for_impl_harvest(entry, harvest_entries)?;
    let options = [RETRY_IMPL_OPTION.to_string(), PARK_OPTION.to_string()];
    let (prompt, backoff_secs) = if entry.stage == IssueStage::Impl && !has_open_pr {
        record_impl_no_pr(repo_name, entry, lane_name, ended_at, max_rounds, report)
    } else {
        if entry.stage == IssueStage::Impl && has_open_pr {
            entry.workflow.clear_impl_retry();
        }
        (None, None)
    };
    let pending = prompt.as_deref().map(|question| PendingDriveAsk::Standard {
        kind: "owner",
        question,
        options: &options,
        waiting: Some("waiting on owner ask"),
    });
    let event_stage = if pending.is_some() {
        IssueStage::WaitingAsk
    } else {
        entry.stage
    };
    let ev = (
        "lane-ended",
        json!({
            "lane": lane_name,
            "stage": event_stage.as_str(),
            "has_open_pr": has_open_pr,
            "impl_attempts": entry.workflow.impl_attempts,
            "backoff_secs": backoff_secs,
        }),
    );
    if let Some((ask, created)) =
        store.with(|s| s.queue_save_drive_with_ask(entry, pending, Some(lane_name), &[ev], actor))?
    {
        if created {
            opened_asks.push(ask);
        }
    }
    Ok(())
}

/// Handle a tracked lane confirmed missing from Shed: scrub verify HARs if needed, clear the stale lane reference,
/// and route `impl`/`fix` lanes through [`harvest_impl_or_fix`] so missing impl lanes obey retry limits and backoff.
#[allow(
    clippy::too_many_arguments,
    reason = "missing-lane harvest helper threads context, store, host, worktrees, entry, PRs, and report"
)]
fn harvest_missing_lane(
    repo_name: &str,
    cfg: &RepoConfig,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    worktrees: &dyn WorktreeManager,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    pr_snapshot: &mut PrSnapshot<'_>,
    harvest_entries: &[QueueEntry],
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    // Lane disappeared from shed — scrub/harvest any verify HARs before clearing stale reference so flow can recover.
    if entry.stage == IssueStage::Verify || lane_name.ends_with("-verify") {
        if let Some(cwd) = worktrees.issue_worktree(repo_name, cfg, entry.issue) {
            harvest_verify_hars(repo_name, cfg, store, host, &cwd, actor, report);
        }
    }
    entry.lane = None;
    entry.updated_at = Store::now_ts();
    if entry.stage == IssueStage::Impl || entry.stage == IssueStage::Fix {
        // Exit time is unknown for a vanished lane, so pass `None` to apply crash backoff conservatively.
        harvest_impl_or_fix(
            store,
            repo_name,
            actor,
            entry,
            lane_name,
            None,
            pr_snapshot,
            harvest_entries,
            cfg.max_rounds,
            report,
            opened_asks,
        )?;
    } else {
        store.with(|s| s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[], actor))?;
    }
    Ok(())
}

/// The `docs/design/*.png` files in worktree `cwd`, as sorted absolute paths. Symlinks are skipped, so a lane can
/// never attach a file from outside its worktree. A lane with no (absolute) worktree path has none.
fn design_images(cwd: &Path) -> Vec<String> {
    if !cwd.is_absolute() {
        return Vec::new();
    }
    let Ok(dir) = std::fs::read_dir(cwd.join(DESIGN_IMAGES_DIR)) else {
        return Vec::new();
    };
    let mut images: Vec<String> = dir
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("png")))
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file()))
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    images.sort();
    images
}

/// Where design and architect lanes leave mockup images for the stage approval ask, relative to the worktree.
const DESIGN_IMAGES_DIR: &str = "docs/design";

/// After `entry`'s PR merged: close or unblock a rethink issue's children (see [`crate::rethink::on_merged`]).
/// A failure is reported, never fatal to the drive tick: the merge already happened. It marks `entry`
/// [`crate::rethink::FOLLOW_THROUGH_PENDING`] instead, so the next tick retries it and its children stay blocked.
#[allow(
    clippy::too_many_arguments,
    reason = "drive-loop helper threads the store, host and report it updates"
)]
fn close_rethink_children(
    repo_name: &str,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    entry: &mut QueueEntry,
    pr_number: u64,
    actor: &str,
    report: &mut DriveReport,
) -> Result<()> {
    let notes: Vec<&str> = ["architect", ARCHITECT_NOT_FIXED_NOTE]
        .iter()
        .filter_map(|k| entry.workflow.notes.get(*k).map(String::as_str))
        .collect();
    let failures =
        match crate::rethink::on_merged_with_access(repo_name, store, host, entry.issue, pr_number, &notes, actor) {
            Ok(done) => {
                report.actions.extend(done.actions);
                done.failures
            }
            Err(e) => vec![format!("{e:#}")],
        };
    let pending = !failures.is_empty();
    for f in &failures {
        report.actions.push(format!(
            "{repo_name}#{}: rethink follow-through failed, retrying next tick: {f}",
            entry.issue
        ));
    }
    let was_pending = entry.waiting.as_deref() == Some(crate::rethink::FOLLOW_THROUGH_PENDING);
    if pending != was_pending {
        entry.waiting = pending.then(|| crate::rethink::FOLLOW_THROUGH_PENDING.to_string());
        entry.updated_at = Store::now_ts();
        store.with(|s| s.queue_save_drive(entry))?;
    }
    Ok(())
}

fn follow_through_pending(entry: &QueueEntry) -> bool {
    entry.stage == IssueStage::Merged && entry.waiting.as_deref() == Some(crate::rethink::FOLLOW_THROUGH_PENDING)
}

fn record_new_in_flight(in_flight: &mut usize, loaded_stage: IssueStage, had_pr: bool) {
    if !loaded_stage.is_in_flight() && !had_pr {
        *in_flight += 1;
    }
}

fn mirror_targets(cfg: &RepoConfig) -> Vec<(&str, &str, bool)> {
    if cfg.provider != ProviderKind::Anvil {
        return Vec::new();
    }
    cfg.mirror
        .iter()
        .filter(|m| m.branch == cfg.integration || m.branch == "*")
        .map(|m| (m.remote_url.as_str(), cfg.integration.as_str(), m.leak_check))
        .collect()
}

fn needs_branch_facts(cfg: &RepoConfig) -> bool {
    cfg.update_before_review
        || cfg.serialize_overlaps
        || (cfg.heavy && cfg.fast_path_max_bypasses > 0 && cfg.fast_path_max_files > 0)
}

/// [`BranchFacts`] per issue (paired with the `head_sha` they were computed for) for every queued issue with an
/// open PR, when an update, overlap, or heavy fast-path rule is on.
fn open_pr_facts(
    repo_name: &str,
    cfg: &RepoConfig,
    entries: &[QueueEntry],
    all_prs: &[HostPr],
    worktrees: &dyn WorktreeManager,
) -> HashMap<u64, (String, BranchFacts)> {
    if !needs_branch_facts(cfg) {
        return HashMap::new();
    }
    let heads: Vec<(u64, String)> = entries
        .iter()
        .filter(|e| !e.stage.is_terminal())
        .filter_map(|e| {
            let pr = e
                .pr_number
                .and_then(|n| all_prs.iter().find(|p| p.number == n).cloned())
                .or_else(|| match_eligible_pr_for_entry(e, cfg, all_prs, entries))?;
            pr.state.eq_ignore_ascii_case("open").then_some((e.issue, pr.head_sha))
        })
        .collect();
    if heads.is_empty() {
        return HashMap::new();
    }
    let shas: Vec<String> = heads.iter().map(|(_, h)| h.clone()).collect();
    let by_head = worktrees.branch_facts(repo_name, cfg, &shas).unwrap_or_default();
    heads
        .into_iter()
        .filter_map(|(issue, head)| by_head.get(&head).cloned().map(|f| (issue, (head, f))))
        .collect()
}

/// Ensure `pr_facts` and `pr_files` reflect `matched_pr`'s current `head_sha` when update/overlap/fast-path rules
/// are on, covering freshly auto-adopted PRs (e.g. body-only `Closes #N` matches) and PRs reloaded mid-tick.
#[allow(
    clippy::too_many_arguments,
    reason = "branch-facts refresh helper updates per-issue facts and touched-file maps"
)]
fn ensure_entry_branch_facts(
    repo_name: &str,
    cfg: &RepoConfig,
    worktrees: &dyn WorktreeManager,
    entry: &QueueEntry,
    matched_pr: Option<&HostPr>,
    hold_wait: bool,
    pr_facts: &mut HashMap<u64, (String, BranchFacts)>,
    pr_files: &mut HashMap<u64, Vec<String>>,
) {
    if hold_wait || !needs_branch_facts(cfg) {
        return;
    }
    let Some(pr) = matched_pr.filter(|p| p.state.eq_ignore_ascii_case("open")) else {
        pr_facts.remove(&entry.issue);
        pr_files.remove(&entry.issue);
        return;
    };
    if pr_facts
        .get(&entry.issue)
        .is_some_and(|(sha, _)| sha.eq_ignore_ascii_case(&pr.head_sha))
    {
        return;
    }
    let by_head = worktrees
        .branch_facts(repo_name, cfg, std::slice::from_ref(&pr.head_sha))
        .unwrap_or_default();
    if let Some(facts) = by_head.get(&pr.head_sha) {
        pr_files.insert(entry.issue, facts.files.clone());
        pr_facts.insert(entry.issue, (pr.head_sha.clone(), facts.clone()));
    } else {
        pr_facts.remove(&entry.issue);
        pr_files.remove(&entry.issue);
    }
}

/// Run a [`FlowAction::Update`]: move the entry to the pushed merge, or record the conflict the next fix round resolves.
#[allow(
    clippy::too_many_arguments,
    reason = "update helper threads lane context, store, worktrees, entry, expected PR state, and report"
)]
fn run_update(
    ctx: &LaneCtx,
    store: StoreAccess<'_>,
    worktrees: &dyn WorktreeManager,
    actor: &str,
    entry: &mut QueueEntry,
    expected_pr: &ExpectedPrState,
    branch: &str,
    (pr_number, head_sha): (u64, String),
    report: &mut DriveReport,
) -> Result<()> {
    let (repo_name, base) = (ctx.repo_name, format!("origin/{}", ctx.cfg.integration));
    let update = repair::update_or_resume(ctx, worktrees, entry, expected_pr, branch, &head_sha, actor);
    let update = match update {
        Ok(None) => {
            report
                .actions
                .push(format!("{repo_name}#{}: PR #{pr_number} conflict-resumed", entry.issue));
            return Ok(());
        }
        Ok(Some(outcome)) => Ok(outcome),
        Err(err) => Err(err),
    };
    let (kind, note) = update_result(entry, &base, pr_number, &head_sha, update);
    entry.updated_at = Store::now_ts();
    let saved = store.with(|s| {
        if s.queue_save_drive_expected(entry, expected_pr)? {
            s.append_event(repo_name, Some(entry.issue), kind, actor, &note)?;
            Ok(true)
        } else {
            Ok(false)
        }
    })?;
    if saved {
        report.actions.push(format!(
            "{repo_name}#{}: PR #{pr_number} {kind} with {base}",
            entry.issue
        ));
    }
    Ok(())
}

fn update_result(
    entry: &mut QueueEntry,
    base: &str,
    pr_number: u64,
    head_sha: &str,
    update: Result<UpdateOutcome>,
) -> (&'static str, serde_json::Value) {
    match update {
        Ok(UpdateOutcome::Updated { head, files }) => {
            entry.workflow.update_conflict = None;
            entry.workflow.verify = None;
            entry.workflow.heavy_bypasses = 0;
            entry.stage = IssueStage::Checking;
            entry.head_sha = Some(head.clone());
            entry.last_verdict = None;
            entry.waiting = None;
            (
                "pure-update",
                json!({"pr": pr_number, "from": head_sha, "to": head, "files": files}),
            )
        }
        Ok(UpdateOutcome::UpToDate) => ("update-noop", json!({"pr": pr_number, "head_sha": head_sha})),
        Ok(UpdateOutcome::Conflict { files }) => {
            entry.waiting = Some(format!("merging {base} conflicts in {}", files.join(", ")));
            entry.workflow.update_conflict = Some(UpdateConflict {
                head: head_sha.to_string(),
                files: files.clone(),
            });
            (
                "update-conflict",
                json!({"pr": pr_number, "head_sha": head_sha, "files": files}),
            )
        }
        Err(err) => {
            entry.waiting = Some(format!("update with {base} failed: {err}"));
            (
                "update-failed",
                json!({"pr": pr_number, "head_sha": head_sha, "error": err.to_string()}),
            )
        }
    }
}

struct CheckoutSpec<'a> {
    pr_number: u64,
    head_sha: &'a str,
    action_label: &'a str,
    require_clean: bool,
}

/// Verify that `cwd` checked out the exact PR `head_sha` (and is clean when `spec.require_clean` is set)
/// before running checks or spawning review, verification, or fix lanes. Returns `Ok(true)` when verified (or
/// when the test worktree manager has no git checkout), and `Ok(false)` after recording a wait reason when the
/// checkout mismatches, is dirty, or cannot be verified.
#[allow(
    clippy::too_many_arguments,
    reason = "checkout verification records wait state and report action on mismatch or dirty worktree"
)]
fn verify_checkout(
    repo_name: &str,
    cfg: &RepoConfig,
    store: StoreAccess<'_>,
    worktrees: &dyn WorktreeManager,
    cwd: &Path,
    entry: &mut QueueEntry,
    expected_pr: &ExpectedPrState,
    spec: &CheckoutSpec<'_>,
    report: &mut DriveReport,
) -> Result<bool> {
    let head_reason = match worktrees.checked_out_head(cfg, cwd) {
        Ok(Some(actual)) if actual.eq_ignore_ascii_case(spec.head_sha) => None,
        Ok(None) => return Ok(true),
        Ok(Some(actual)) => Some(format!(
            "refused {}: worktree HEAD `{actual}` does not match PR #{} head `{}`",
            spec.action_label, spec.pr_number, spec.head_sha
        )),
        Err(err) => Some(format!(
            "refused {}: failed to verify worktree HEAD for PR #{}: {err:#}",
            spec.action_label, spec.pr_number
        )),
    };
    let reason = if let Some(r) = head_reason {
        r
    } else if spec.require_clean {
        match worktrees.is_dirty(cfg, cwd) {
            Ok(Some(false) | None) => return Ok(true),
            Ok(Some(true)) => format!(
                "refused {}: worktree `{}` has uncommitted changes for PR #{} head `{}`",
                spec.action_label,
                cwd.display(),
                spec.pr_number,
                spec.head_sha
            ),
            Err(err) => format!(
                "refused {}: failed to verify clean worktree for PR #{}: {err:#}",
                spec.action_label, spec.pr_number
            ),
        }
    } else {
        return Ok(true);
    };
    record_refusal(repo_name, store, entry, expected_pr, &reason, report)?;
    Ok(false)
}

/// Persist `reason` as the entry's wait reason (once) and report it.
fn record_refusal(
    repo_name: &str,
    store: StoreAccess<'_>,
    entry: &mut QueueEntry,
    expected_pr: &ExpectedPrState,
    reason: &str,
    report: &mut DriveReport,
) -> Result<()> {
    if entry.waiting.as_deref() == Some(reason) {
        report.actions.push(format!("{repo_name}#{}: {reason}", entry.issue));
    } else {
        entry.waiting = Some(reason.to_string());
        entry.updated_at = Store::now_ts();
        if store.with(|s| s.queue_save_drive_expected(entry, expected_pr))? {
            report.actions.push(format!("{repo_name}#{}: {reason}", entry.issue));
        }
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "prepare+verify helper threads lane context, worktrees, entry, expected PR, branch, spec, actor, and report"
)]
fn prepare_verified_checkout(
    ctx: &LaneCtx,
    worktrees: &dyn WorktreeManager,
    entry: &mut QueueEntry,
    expected_pr: &ExpectedPrState,
    branch: &str,
    spec: &CheckoutSpec<'_>,
    actor: &str,
    report: &mut DriveReport,
) -> Result<Option<PathBuf>> {
    let cwd = ctx.prepare(worktrees, entry.issue, branch, actor)?;
    if verify_checkout(
        ctx.repo_name,
        ctx.cfg,
        ctx.store,
        worktrees,
        &cwd,
        entry,
        expected_pr,
        spec,
        report,
    )? {
        Ok(Some(cwd))
    } else {
        Ok(None)
    }
}

enum FirstImplAdoption {
    None,
    Matched(Box<HostPr>),
    OpenedAsk,
}

fn open_pr_adopt_ask(
    ctx: &LaneCtx,
    entry: &mut QueueEntry,
    expected_pr: &ExpectedPrState,
    candidates: &[&HostPr],
    actor: &str,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let mut summary_rows = Vec::new();
    let mut options = Vec::new();
    for pr in candidates {
        let draft_tag = if pr.draft { " [draft]" } else { "" };
        summary_rows.push(format!(
            "- PR #{} (`{}`){draft_tag}: {}",
            pr.number, pr.head_branch, pr.title
        ));
        options.push(adopt_pr_option(pr.number, &pr.head_branch));
    }
    options.push(START_FRESH_PR_OPTION.into());
    options.push(PARK_OPTION.into());
    let question = format!(
        "{}#{}: multiple open PRs target `{}` and link this issue — which PR should drover adopt?\n{}",
        ctx.repo_name,
        entry.issue,
        ctx.cfg.integration,
        summary_rows.join("\n")
    );
    entry.updated_at = Store::now_ts();
    let pending = PendingDriveAsk::Standard {
        kind: "pr-adopt",
        question: &question,
        options: &options,
        waiting: Some("multiple open PRs match; waiting on owner ask"),
    };
    if let Some((ask, created)) = ctx
        .store
        .with(|s| s.queue_save_drive_with_ask_expected(entry, expected_pr, Some(pending), None, &[], actor))?
    {
        if created {
            opened_asks.push(ask.clone());
            report.actions.push(format!(
                "{}#{}: multiple matching PRs; opened owner ask {}",
                ctx.repo_name, entry.issue, ask.id
            ));
        }
    }
    Ok(())
}

/// Resolve automatic PR adoption on an untracked `queued` issue's first `impl` candidate tick:
/// - exact default-branch single match passes straight through,
/// - multiple eligible matches open a `pr-adopt` owner ask,
/// - a single eligible match atomically adopts the PR via [`Store::queue_adopt_pr_drive`],
/// - otherwise falls back to an eligible open PR on `default_impl_branch(entry)`.
#[allow(
    clippy::too_many_arguments,
    reason = "adoption helper coordinates lane context, snapshot, cap counter, and asks"
)]
fn resolve_first_impl_adoption(
    ctx: &LaneCtx,
    entry: &mut QueueEntry,
    expected_pr: &mut ExpectedPrState,
    prs: &[HostPr],
    snapshot_entries: &mut [QueueEntry],
    ready_for_impl: bool,
    in_flight: &mut usize,
    had_pr: &mut bool,
    actor: &str,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<FirstImplAdoption> {
    let expected_branch = default_impl_branch(entry);
    let candidates = auto_adopt_candidates(entry, ctx.cfg, prs, snapshot_entries);
    if candidates.len() == 1 && candidates.first().is_some_and(|c| c.head_branch == expected_branch) {
        return Ok(candidates
            .first()
            .copied()
            .cloned()
            .map_or(FirstImplAdoption::None, |p| FirstImplAdoption::Matched(Box::new(p))));
    }
    if ready_for_impl && candidates.len() > 1 {
        open_pr_adopt_ask(ctx, entry, expected_pr, &candidates, actor, report, opened_asks)?;
        return Ok(FirstImplAdoption::OpenedAsk);
    }
    if ready_for_impl && candidates.len() == 1 {
        if let Some(&cand) = candidates.first() {
            if ctx.store.with(|s| s.queue_adopt_pr_drive(entry, cand, actor))? {
                *expected_pr = ExpectedPrState::from_entry(entry);
                *in_flight += 1;
                *had_pr = true;
                sync_snapshot_entry(snapshot_entries, entry);
                report.actions.push(format!(
                    "{}#{}: adopted PR #{} (`{}`)",
                    ctx.repo_name, entry.issue, cand.number, cand.head_branch
                ));
                return Ok(FirstImplAdoption::Matched(Box::new(cand.clone())));
            }
        }
        return Ok(FirstImplAdoption::None);
    }
    if candidates.is_empty() {
        let fallback = match_default_branch_pr(entry, ctx.cfg, prs, snapshot_entries, &expected_branch);
        return Ok(fallback.map_or(FirstImplAdoption::None, |p| FirstImplAdoption::Matched(Box::new(p))));
    }
    Ok(FirstImplAdoption::None)
}

fn is_first_impl_candidate(entry: &QueueEntry) -> bool {
    entry.workflow.spike.is_none()
        && entry.pr_number.is_none()
        && entry.stage == IssueStage::Queued
        && entry.round == 0
        && entry.workflow.impl_attempts == 0
        && !entry.workflow.skip_auto_adopt
}

fn match_default_branch_pr(
    entry: &QueueEntry,
    cfg: &RepoConfig,
    prs: &[HostPr],
    snapshot_entries: &[QueueEntry],
    expected_branch: &str,
) -> Option<HostPr> {
    prs.iter()
        .find(|p| {
            is_pr_eligible_for_entry(entry, cfg, p, snapshot_entries)
                && p.head_branch == expected_branch
                && p.issue.is_none_or(|n| n == entry.issue)
        })
        .cloned()
}

fn is_open_ready_same_repo_pr(pr: &HostPr) -> bool {
    pr.state.eq_ignore_ascii_case("open") && !pr.draft && pr.same_repo
}

fn is_lane_live_for_entry(entry: &QueueEntry, lanes_known: bool, lane_by_name: &HashMap<String, LaneInfo>) -> bool {
    entry
        .lane
        .as_ref()
        .is_some_and(|name| !lanes_known || lane_by_name.get(name).is_some_and(LaneInfo::is_live))
}

fn sync_matched_pr_metadata(entry: &mut QueueEntry, pr: &HostPr, lane_live: bool) -> (bool, bool) {
    let pr_changed = entry.pr_number != Some(pr.number);
    let head_changed = entry
        .head_sha
        .as_deref()
        .is_some_and(|h| !h.eq_ignore_ascii_case(&pr.head_sha));
    let mut pr_just_opened = false;
    if entry.pr_number.is_none() && pr.state.eq_ignore_ascii_case("open") {
        pr_just_opened = true;
        entry.round = 0;
        entry.workflow.clear_impl_retry();
    }
    entry.pr_number = Some(pr.number);
    entry.pr_url = Some(pr.url.clone());
    entry.pr_draft = pr.draft;
    entry.workflow.pr_head_branch = Some(pr.head_branch.clone());
    if pr_changed || ((head_changed || entry.head_sha.is_none()) && !lane_live) {
        // PR or head moved — invalidate old review/verify evidence so a prior PASS never transfers.
        entry.last_verdict = None;
        entry.workflow.verify = None;
    }
    if pr_changed || (head_changed && !lane_live) {
        clear_findings(entry);
    }
    if pr_changed
        || entry
            .workflow
            .update_conflict
            .as_ref()
            .is_some_and(|c| !c.head.eq_ignore_ascii_case(&pr.head_sha))
    {
        entry.workflow.update_conflict = None;
    }
    (pr_just_opened, pr_changed)
}

fn harvest_tail_lines(stage: IssueStage) -> usize {
    match stage {
        IssueStage::Design | IssueStage::Architect => 400,
        IssueStage::Spike => crate::spike::FINDINGS_TAIL_LINES,
        _ => 120,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HarvestKind {
    Spike,
    Verdict,
    PreImpl,
    ImplOrFix,
    Other,
}

fn harvest_kind(stage: IssueStage, has_spike: bool) -> HarvestKind {
    match stage {
        IssueStage::Spike if has_spike => HarvestKind::Spike,
        IssueStage::Review | IssueStage::Verify => HarvestKind::Verdict,
        IssueStage::Design | IssueStage::Architect => HarvestKind::PreImpl,
        IssueStage::Impl | IssueStage::Fix => HarvestKind::ImplOrFix,
        _ => HarvestKind::Other,
    }
}

fn should_harvest_verify_hars(stage: IssueStage, lane: &LaneInfo, lane_name: &str) -> bool {
    match stage {
        IssueStage::Review | IssueStage::Verify => {
            stage == IssueStage::Verify || lane.role.as_deref() == Some("verify")
        }
        IssueStage::Design | IssueStage::Architect | IssueStage::Impl | IssueStage::Fix => false,
        _ => lane.role.as_deref() == Some("verify") || lane_name.ends_with("-verify"),
    }
}

fn count_in_flight(entries: &[QueueEntry]) -> usize {
    entries
        .iter()
        .filter(|e| e.stage.is_in_flight() || (!e.stage.is_terminal() && e.pr_number.is_some()))
        .count()
}

fn tracked_pr_to_hydrate(entry: &QueueEntry, asked: &HashSet<u64>) -> Option<u64> {
    if !entry.stage.is_terminal() && entry.stage != IssueStage::Parked && !asked.contains(&entry.issue) {
        entry.pr_number
    } else {
        None
    }
}

fn is_ready_for_first_impl(
    hold_wait: bool,
    lane_live: bool,
    heavy: Option<&HeavySlots>,
    can_start_new: bool,
    entry: &QueueEntry,
    done_issues: &HashSet<u64>,
) -> bool {
    let heavy_blocked = heavy.is_some_and(|h| !h.free());
    !hold_wait && !lane_live && !heavy_blocked && can_start_new && unresolved_blockers(entry, done_issues).is_empty()
}

fn is_heavy_fast_path_pr(
    heavy: Option<&HeavySlots>,
    matched_pr: Option<&HostPr>,
    entry: &QueueEntry,
    snapshot_entries: &[QueueEntry],
    pr_files: &HashMap<u64, Vec<String>>,
    asked: &HashSet<u64>,
    facts_overlap: bool,
    max_files: usize,
) -> bool {
    heavy.is_some()
        && matched_pr.is_some_and(is_open_ready_same_repo_pr)
        && is_fast_path_small_pr(
            entry.round,
            pr_files.get(&entry.issue).map(Vec::len),
            facts_overlap || find_overlap(entry, snapshot_entries, pr_files, asked).is_some(),
            max_files,
        )
}

fn is_gated_by_heavy_build(heavy: Option<&HeavySlots>, decided: &FlowAction) -> bool {
    heavy.is_some_and(|slots| action_needs_slot(decided) && !slots.free())
}

fn update_wait_heavy_bypasses(
    entry: &mut QueueEntry,
    gated_by_heavy_build: bool,
    reason: &str,
    tracker: &mut HeavyTickTracker,
    share_with_repairs: bool,
) {
    if gated_by_heavy_build {
        entry.workflow.heavy_bypasses = entry
            .workflow
            .heavy_bypasses
            .saturating_add(tracker.missed_builds(entry, share_with_repairs));
    } else if reason != HEAVY_WAIT {
        entry.workflow.heavy_bypasses = 0;
    }
}

fn wait_state_changed(
    entry: &QueueEntry,
    expected_pr: &ExpectedPrState,
    reason: &str,
    pr_just_opened: bool,
    loaded_pr_draft: bool,
    loaded_heavy_bypasses: u32,
) -> bool {
    pr_just_opened
        || entry.pr_number != expected_pr.pr_number
        || entry.waiting.as_deref() != Some(reason)
        || entry.pr_draft != loaded_pr_draft
        || entry.workflow.heavy_bypasses != loaded_heavy_bypasses
}

fn wait_requires_open_ask(open_ask: bool, reason: &str) -> bool {
    open_ask && reason == "waiting on owner ask"
}

fn should_persist_impl_branch(matched_pr: Option<&HostPr>, entry: &QueueEntry, branch: &str) -> bool {
    matched_pr.is_none()
        && entry.workflow.pr_head_branch.is_none()
        && (branch != format!("drover/issue-{}", entry.issue) || entry.workflow.impl_branch.is_some())
}

fn record_heavy_fast_check(tracker: &mut HeavyTickTracker, fast_path_pr: bool, entry: &QueueEntry) {
    if fast_path_pr {
        tracker.record_fast_check(entry);
    }
}

fn pre_merge_aborted(
    fresh: &QueueEntry,
    loaded_stage: IssueStage,
    pr_number: u64,
    expected_pr: &ExpectedPrState,
    head_sha: &str,
    open_ask_now: bool,
    done_issues: &HashSet<u64>,
) -> bool {
    fresh.stage != loaded_stage
        || fresh.pr_number != Some(pr_number)
        || fresh.workflow.pr_head_branch != expected_pr.pr_head_branch
        || fresh.head_sha.as_deref() != Some(head_sha)
        || open_ask_now
        || !crate::flow::unresolved_blockers(fresh, done_issues).is_empty()
}

/// Record that `lane` of `repo` now holds a heavy slot (a no-op outside heavy repos).
fn hold_slot(heavy: Option<&mut HeavySlots>, repo: &str, lane: &str, role: &str, issue: u64) {
    if let Some(slots) = heavy {
        slots.take(HeavyHolder {
            repo: repo.to_string(),
            issue: Some(issue),
            lane: lane.to_string(),
            role: role.to_string(),
        });
    }
}

/// Tracks fast-path PRs that took a scarce heavy resource (a building slot, the overflow check pass or the
/// daemon's check worker) in this tick so deferred higher-position items increment their anti-starvation counter
/// only when actually bypassed.
#[derive(Default)]
struct HeavyTickTracker {
    fast_checks: Vec<(i64, u64)>,
    fast_builds: Vec<(i64, u64)>,
    repairs_since_impl: u32,
}

impl HeavyTickTracker {
    fn record_fast_check(&mut self, entry: &QueueEntry) {
        self.fast_checks.push((entry.position, entry.issue));
    }

    fn record_fast_build(&mut self, entry: &QueueEntry) {
        self.fast_builds.push((entry.position, entry.issue));
    }

    fn bypassed_by_check(&self, entry: &QueueEntry) -> bool {
        self.fast_checks
            .iter()
            .any(|&(pos, iss)| (pos, iss) > (entry.position, entry.issue))
    }

    fn bypassed_by_build(&self, entry: &QueueEntry) -> bool {
        self.fast_builds
            .iter()
            .any(|&(pos, iss)| (pos, iss) > (entry.position, entry.issue))
    }

    /// Only an actual repair grant counts. Credit just the first eligible implementation
    /// that missed a slot, so one grant cannot turn the whole backlog into priority work.
    fn missed_builds(&mut self, entry: &QueueEntry, share_with_repairs: bool) -> u32 {
        if share_with_repairs {
            std::mem::take(&mut self.repairs_since_impl)
        } else {
            u32::from(self.bypassed_by_build(entry))
        }
    }
}

struct HeavyPlanCtx<'a> {
    worktrees: &'a dyn WorktreeManager,
    cfg: &'a RepoConfig,
    host: &'a dyn RepoHost,
    snapshot_entries: &'a [QueueEntry],
    prs: &'a [HostPr],
    lane_by_name: &'a HashMap<String, LaneInfo>,
    lanes_known: bool,
    asked: &'a HashSet<u64>,
    done_issues: &'a HashSet<u64>,
    pr_facts: &'a HashMap<u64, (String, BranchFacts)>,
    pr_files: &'a HashMap<u64, Vec<String>>,
    verify_enabled: bool,
    in_flight: usize,
    effective_cap: usize,
    now: i64,
}

fn planned_matched_pr(
    entry: &QueueEntry,
    cfg: &RepoConfig,
    prs: &[HostPr],
    snapshot_entries: &[QueueEntry],
) -> Option<HostPr> {
    if entry.workflow.spike.is_some() {
        return None;
    }
    if let Some(n) = entry.pr_number {
        return prs.iter().find(|p| p.number == n).cloned();
    }
    if is_first_impl_candidate(entry) {
        let expected_branch = default_impl_branch(entry);
        let candidates = auto_adopt_candidates(entry, cfg, prs, snapshot_entries);
        if candidates.len() == 1 && candidates.first().is_some_and(|c| c.head_branch == expected_branch) {
            return candidates.first().copied().cloned();
        }
        if candidates.is_empty() {
            return match_default_branch_pr(entry, cfg, prs, snapshot_entries, &expected_branch);
        }
        return None;
    }
    match_eligible_pr_for_entry(entry, cfg, prs, snapshot_entries)
}

fn normalize_planned_entry(entry: &QueueEntry, matched_pr: Option<&HostPr>, lane_live: bool) -> QueueEntry {
    let mut planned = entry.clone();
    if let Some(pr) = matched_pr.filter(|p| p.state.eq_ignore_ascii_case("open")) {
        let _ = sync_matched_pr_metadata(&mut planned, pr, lane_live);
    }
    planned
}

fn classify_entry_for_heavy_plan(entry: &QueueEntry, plan: &HeavyPlanCtx<'_>) -> DispatchClass {
    if entry.stage.is_terminal() {
        return DispatchClass::NonHeavy;
    }
    let open_ask = plan.asked.contains(&entry.issue);
    let hold_wait = entry.stage == IssueStage::Parked || open_ask;
    let lane_live = is_lane_live_for_entry(entry, plan.lanes_known, plan.lane_by_name);
    if hold_wait || lane_live || !unresolved_blockers(entry, plan.done_issues).is_empty() {
        return DispatchClass::NonHeavy;
    }
    let matched_pr = planned_matched_pr(entry, plan.cfg, plan.prs, plan.snapshot_entries);
    let planned_entry = normalize_planned_entry(entry, matched_pr.as_ref(), lane_live);
    let any_overlap = find_overlap(&planned_entry, plan.snapshot_entries, plan.pr_files, plan.asked);
    let overlap = if plan.cfg.serialize_overlaps {
        any_overlap.clone()
    } else {
        None
    };
    let checks = match &matched_pr {
        Some(pr) if is_open_ready_same_repo_pr(pr) => pr_body::status(
            plan.cfg,
            plan.host,
            plan.worktrees,
            &planned_entry,
            pr,
            !plan.lanes_known,
        ),
        _ => CheckState::None,
    };
    let dep_override = is_dependency_of_occupied(entry.issue, plan.snapshot_entries);
    let can_start_new = !plan.cfg.paused && (plan.in_flight < plan.effective_cap || dep_override);
    let facts = IssueFacts {
        entry: planned_entry.clone(),
        pr: matched_pr.clone(),
        checks,
        lane_live,
        open_ask,
        integration: plan.cfg.integration.clone(),
        max_rounds: plan.cfg.max_rounds,
        pre_impl: None,
        verify: plan.verify_enabled,
        behind: plan.cfg.update_before_review && plan.pr_facts.get(&entry.issue).is_some_and(|(_, f)| f.behind),
        overlap,
        now: plan.now,
    };
    let decided = decide(&facts, can_start_new, plan.done_issues);
    let fast_path_pr = matched_pr.as_ref().is_some_and(is_open_ready_same_repo_pr)
        && is_fast_path_small_pr(
            planned_entry.round,
            plan.pr_files.get(&entry.issue).map(Vec::len),
            any_overlap.is_some(),
            plan.cfg.fast_path_max_files,
        );
    classify_heavy_action(&decided, planned_entry.round, fast_path_pr, plan.cfg.prefer_open_prs())
}

/// Use the existing fast-path and anti-starvation order within each pool. When
/// overflow is enabled, start ready lanes across the fleet before a synchronous
/// check ties up the drive lock. Keep only issue IDs across turn boundaries.
fn plan_heavy_entries(
    entries: &[QueueEntry],
    plan: &HeavyPlanCtx<'_>,
    slots: &HeavySlots,
    checks: &mut VecDeque<u64>,
) -> VecDeque<u64> {
    let candidates: Vec<DispatchCandidate> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| DispatchCandidate {
            index,
            position: entry.position,
            issue: entry.issue,
            class: classify_entry_for_heavy_plan(entry, plan),
            heavy_bypasses: entry.workflow.heavy_bypasses,
        })
        .collect();
    let order = order_heavy_dispatch(&candidates, plan.cfg.fast_path_max_bypasses);
    let mut remaining = VecDeque::new();
    for candidate in order.into_iter().filter_map(|idx| candidates.get(idx)) {
        if slots.allows_overflow() && matches!(candidate.class, DispatchClass::FastCheck | DispatchClass::NormalCheck) {
            checks.push_back(candidate.issue);
        } else {
            remaining.push_back(candidate.issue);
        }
    }
    remaining
}

enum PreMerge {
    Hold(LandHold),
    LawRefused(String),
    Abort,
    Proceed,
}

pub fn drive_repo(
    repo_name: &str,
    cfg: &RepoConfig,
    store: &Store,
    host: &dyn RepoHost,
    lanes: &dyn LaneRunner,
    worktrees: &dyn WorktreeManager,
    actor: &str,
) -> Result<DriveReport> {
    let mut opened_asks = Vec::new();
    drive_repo_with_context(
        repo_name,
        cfg,
        StoreAccess::Direct(store),
        host,
        lanes,
        worktrees,
        actor,
        &[],
        None,
        LaneAccounts::default(),
        &mut DriveTurn::default(),
        None,
        &mut || None,
        &mut opened_asks,
        None,
    )?
    .ok_or_else(|| anyhow::anyhow!("single-repo drive yielded without a fleet budget"))
}

fn record_open_prs_snapshot(out: Option<&mut Option<Vec<HostPr>>>, prs: Vec<HostPr>) {
    if let Some(slot) = out {
        *slot = Some(
            prs.into_iter()
                .filter(|p| p.state.eq_ignore_ascii_case("open"))
                .collect(),
        );
    }
}

/// Keep only tracked, finished lanes for normal harvesting. Orphans have no queue row to consume their result.
fn paused_entries(
    repo: &str,
    cfg: &RepoConfig,
    lanes: &dyn LaneRunner,
    listed: &[LaneInfo],
    entries: &mut Vec<QueueEntry>,
    store: StoreAccess<'_>,
    actor: &str,
) -> Result<()> {
    let idle: HashMap<_, _> = listed
        .iter()
        .filter(|l| paused_candidate(l, repo))
        .map(|l| (l.name.as_str(), l))
        .collect();
    let tracked: HashSet<_> = entries.iter().filter_map(|e| e.lane.as_deref()).collect();
    for (&name, &lane) in &idle {
        if lane.issue == Some(0) {
            crate::ops::finish_job_lane(Some(cfg), lanes, store, lane, actor)?;
        } else if !tracked.contains(name) && close_paused_lane(lanes, repo, lane)? {
            store.with(|s| {
                s.lane_watch_forget(name)?;
                s.append_event(
                    repo,
                    lane.issue,
                    "lane-ended",
                    actor,
                    &json!({"lane": name, "state": lane.state, "reason": "paused"}),
                )
            })?;
        }
    }
    entries.retain(|e| {
        e.lane
            .as_deref()
            .and_then(|name| idle.get(name))
            .is_some_and(|lane| lane.issue == Some(e.issue))
    });
    Ok(())
}

/// One repo's place in the fleet round robin. A successful spawn is recorded even
/// if a later entry fails, so the next repo still sees any serial lock it took.
#[derive(Default)]
pub(crate) struct DriveTurn {
    pub(crate) background: bool,
    pub(crate) checking: Option<checks::Reservation>,
    /// This repo's most recently retried errored check, so retries rotate past it instead of restarting in queue
    /// order. Kept per repository by the worker, so fresh or other repos' checks in between do not reset it.
    pub(crate) retry_cursor: Option<u64>,
    pub(crate) request: Option<checks::Check>,
    check_pass: bool,
    retry_pass: bool,
    pub(crate) serial_busy: bool,
    pub(crate) spawned: bool,
    pub(crate) waiting: crate::schedule::Waiting,
    deferred_checks: VecDeque<u64>,
    retry_checks: VecDeque<u64>,
    pending: Option<PendingDrive>,
}

impl DriveTurn {
    pub(crate) fn ready_for_checks(&self) -> bool {
        self.has_queued_checks() && self.pending.as_ref().is_some_and(|p| p.remaining.is_empty())
    }

    fn has_queued_checks(&self) -> bool {
        !self.deferred_checks.is_empty() || !self.retry_checks.is_empty()
    }

    /// Ready checks first, then those whose worker errored, so one broken check cannot starve the rest.
    /// Errored checks start after the last one the worker tried, so each gets its turn.
    fn next_check_pass(&mut self) -> VecDeque<u64> {
        self.check_pass = true;
        if self.deferred_checks.is_empty() {
            self.retry_pass = true;
            let mut retries = std::mem::take(&mut self.retry_checks);
            if let Some(pos) = retries.iter().position(|&issue| Some(issue) == self.retry_cursor) {
                retries.rotate_left(pos.saturating_add(1));
            }
            retries
        } else {
            std::mem::take(&mut self.deferred_checks)
        }
    }

    fn record_spawn(&mut self, in_flight: &mut usize, loaded_stage: IssueStage, had_pr: bool) {
        self.spawned = true;
        record_new_in_flight(in_flight, loaded_stage, had_pr);
    }

    fn serial_gate(&mut self, action: FlowAction) -> FlowAction {
        if self.serial_busy
            && matches!(
                action,
                FlowAction::SpawnPreImpl { .. }
                    | FlowAction::SpawnImpl
                    | FlowAction::SpawnReview { .. }
                    | FlowAction::SpawnVerify { .. }
                    | FlowAction::SpawnFix { .. }
                    | FlowAction::SpawnSpike
            )
        {
            self.waiting.serial = true;
            FlowAction::Wait {
                reason: SERIAL_WAIT.into(),
            }
        } else {
            action
        }
    }
}

const SERIAL_WAIT: &str = "serial lock busy";

/// Everything that must survive a turn boundary. Harvest, host lookups and local
/// priority planning happen once per tick. Each remaining issue is reloaded just
/// before its decision, as it is on a single-repo drive.
struct PendingDrive {
    remaining: VecDeque<u64>,
    prs: Vec<HostPr>,
    failed_lookups: HashMap<u64, String>,
    lane_by_name: HashMap<String, LaneInfo>,
    lanes_known: bool,
    done_issues: HashSet<u64>,
    asked: HashSet<u64>,
    snapshot_entries: Vec<QueueEntry>,
    pr_facts: HashMap<u64, (String, BranchFacts)>,
    pr_files: HashMap<u64, Vec<String>>,
    heavy_tracker: HeavyTickTracker,
    report: DriveReport,
}

/// Drive `repo_name`, acquiring `store` only around SQLite operations so slow checks, git, shed, and host HTTP calls
/// never block concurrent API writes. Newly opened asks are appended to `opened_asks` so the caller can push them
/// without diffing `list_asks` across concurrent writes. A `None` report means this repo
/// yielded for a peer or the check pass. Resume with the same `turn` and fleet budget.
#[allow(
    clippy::too_many_arguments,
    reason = "orchestration core threads store access, host, lanes, worktrees, and context"
)]
pub(crate) fn drive_repo_with_context(
    repo_name: &str,
    cfg: &RepoConfig,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    lanes: &dyn LaneRunner,
    worktrees: &dyn WorktreeManager,
    actor: &str,
    host_tools: &[HostToolConfig],
    policy_file: Option<&Path>,
    accounts: LaneAccounts<'_>,
    turn: &mut DriveTurn,
    mut heavy: Option<&mut HeavySlots>,
    disk_wait: &mut dyn FnMut() -> Option<String>,
    opened_asks: &mut Vec<AskRecord>,
    open_prs_out: Option<&mut Option<Vec<HostPr>>>,
) -> Result<Option<DriveReport>> {
    let ctx = LaneCtx {
        repo_name,
        cfg,
        lanes,
        host_tools,
        policy_file,
        store,
        accounts,
    };
    let verify_enabled = cfg.roles.iter().any(|r| r.eq_ignore_ascii_case("verify"));
    let pre_impl_enabled = PreImplStage::ALL
        .iter()
        .any(|s| cfg.roles.iter().any(|r| r.eq_ignore_ascii_case(s.as_str())));

    let spike_ctx = SpikeCtx {
        lane: &ctx,
        host,
        worktrees,
        actor,
    };

    let state = if let Some(mut pending) = turn.pending.take() {
        if pending.remaining.is_empty() {
            pending.remaining = turn.next_check_pass();
        }
        pending
    } else {
        let mut report = DriveReport {
            repo: repo_name.to_string(),
            ..DriveReport::default()
        };

        let mut entries =
            store.with(|s| s.queue_list_drive_candidates(repo_name, crate::rethink::FOLLOW_THROUGH_PENDING))?;
        if !cfg.paused && entries.is_empty() {
            let initial_prs = host.list_open_prs()?;
            store.with(Store::lane_watch_prune)?;
            record_open_prs_snapshot(open_prs_out, initial_prs);
            report.effective_cap = cfg.max_in_flight;
            return Ok(Some(report));
        }
        let initial_prs = if cfg.paused { Vec::new() } else { host.list_open_prs()? };
        let (live_lanes, lanes_known) = match lanes.list_lanes(Some(repo_name)) {
            Ok(listed) => (listed, true),
            Err(err) => {
                report.actions.push(format!(
                    "{repo_name}: lane listing failed, keeping tracked lanes until shed responds: {err:#}"
                ));
                (Vec::new(), false)
            }
        };
        let mut pr_snapshot = PrSnapshot {
            host,
            cfg,
            prs: initial_prs,
            failed_lookups: HashMap::new(),
            refreshed_after_lanes: false,
        };
        if cfg.paused {
            paused_entries(repo_name, cfg, lanes, &live_lanes, &mut entries, store, actor)?;
            if entries.is_empty() {
                return Ok(Some(report));
            }
            if entries
                .iter()
                .any(|e| matches!(e.stage, IssueStage::Impl | IssueStage::Fix))
            {
                pr_snapshot.prs = host.list_open_prs()?;
                pr_snapshot.failed_lookups.clear();
                pr_snapshot.refreshed_after_lanes = true;
            }
        }

        let mut lane_by_name: HashMap<String, LaneInfo> = HashMap::new();
        for l in &live_lanes {
            lane_by_name.insert(l.name.clone(), l.clone());
        }

        let harvest_entries = entries.clone();
        // Harvest finished lanes (review, impl, fix) before making new decisions.
        for entry in &mut entries {
            let Some(lane_name) = entry.lane.clone() else {
                continue;
            };
            let Some(lane) = lane_by_name.get(&lane_name) else {
                // Only clear/account for a missing lane when Shed actually answered; a listing failure leaves tracked
                // lanes untouched so an outage never counts as disappearance or triggers a duplicate respawn.
                if lanes_known {
                    harvest_missing_lane(
                        repo_name,
                        cfg,
                        store,
                        host,
                        worktrees,
                        actor,
                        entry,
                        &lane_name,
                        &mut pr_snapshot,
                        &harvest_entries,
                        &mut report,
                        opened_asks,
                    )?;
                }
                continue;
            };
            if lane.is_live() {
                continue;
            }
            let tail_lines = harvest_tail_lines(entry.stage);
            // Scrubbed before anything stores or posts it: verdict tails, stage notes, issue comments.
            let read = lanes.read_lane(&lane_name, tail_lines).map(|out| cfg.scrub(&out));
            let images = if matches!(entry.stage, IssueStage::Design | IssueStage::Architect) {
                design_images(&PathBuf::from(&lane.cwd))
            } else {
                Vec::new()
            };
            // Refresh PRs before closing a finished `impl` lane so a host outage leaves the Shed lane and its terminal
            // timestamp intact for the next tick.
            if entry.stage == IssueStage::Impl {
                pr_snapshot.has_open_pr_for_impl_harvest(entry, &harvest_entries)?;
            }
            // Close the lane before opening any ask or saving the queue entry so Shed I/O never sits between an
            // opened ask and its `WaitingAsk` queue update.
            if cfg.paused {
                // A transient read failure must not consume a verdict or stage note that is still available.
                if read.is_err() && lane.state != "gone" && !matches!(entry.stage, IssueStage::Impl | IssueStage::Fix) {
                    continue;
                }
                if !close_paused_lane(lanes, repo_name, lane)? {
                    continue;
                }
            } else {
                drop(lanes.close_lane(&lane_name));
            }
            entry.lane = None;
            entry.updated_at = Store::now_ts();
            match harvest_kind(entry.stage, entry.workflow.spike.is_some()) {
                HarvestKind::Spike => {
                    let (out, why) = match &read {
                        Ok(out) => (
                            Some(out.as_str()),
                            "the spike lane ended without a findings note".to_string(),
                        ),
                        Err(e) => (None, format!("the spike lane's output was unreadable: {e:#}")),
                    };
                    spike_ctx.finish(entry, out, &why, &mut report)?;
                    store.with(|s| s.lane_watch_forget(&lane_name))?;
                }
                HarvestKind::Verdict => {
                    if should_harvest_verify_hars(entry.stage, lane, &lane_name) {
                        harvest_verify_hars(
                            repo_name,
                            cfg,
                            store,
                            host,
                            &PathBuf::from(&lane.cwd),
                            actor,
                            &mut report,
                        );
                    }
                    let out = read.unwrap_or_default();
                    harvest_verdict(
                        host,
                        store,
                        repo_name,
                        actor,
                        entry,
                        &lane_name,
                        &out,
                        cfg.max_rounds,
                        &mut report,
                        opened_asks,
                    )?;
                }
                HarvestKind::PreImpl => {
                    harvest_pre_impl(
                        host,
                        store,
                        actor,
                        entry,
                        &lane_name,
                        read,
                        cfg.max_rounds,
                        cfg.approve_pre_impl,
                        &images,
                        &mut report,
                        opened_asks,
                    )?;
                }
                HarvestKind::ImplOrFix => {
                    harvest_impl_or_fix(
                        store,
                        repo_name,
                        actor,
                        entry,
                        &lane_name,
                        impl_terminal_ts(lane),
                        &mut pr_snapshot,
                        &harvest_entries,
                        cfg.max_rounds,
                        &mut report,
                        opened_asks,
                    )?;
                }
                HarvestKind::Other => {
                    if should_harvest_verify_hars(entry.stage, lane, &lane_name) {
                        harvest_verify_hars(
                            repo_name,
                            cfg,
                            store,
                            host,
                            &PathBuf::from(&lane.cwd),
                            actor,
                            &mut report,
                        );
                    }
                    store.with(|s| s.queue_save_drive_with_ask(entry, None, Some(&lane_name), &[], actor))?;
                }
            }
        }

        // Keep completed verdicts and stage notes, but never nudge, spawn, check or land while paused.
        if cfg.paused {
            return Ok(Some(report));
        }

        // Live lanes: move rate-limited ones to an account with headroom, nudge or respawn silent ones (#23).
        let watch = Watch {
            repo_name,
            cfg,
            store,
            host,
            lanes,
            accounts,
            actor,
            now: Store::now_ts(),
        };
        watch_lanes(&watch, &mut entries, &lane_by_name, &mut report, opened_asks)?;
        spike_ctx.enforce_timeboxes(&mut entries, &lane_by_name, watch.now, &mut report)?;
        // Read after harvest and watch, so an ask either opened this tick holds its issue in this tick's decision.
        let open_asks = store.with(|s| s.list_asks(Some(repo_name), true))?;

        // Retry rethink follow-through that failed on an earlier tick.
        for entry in entries.iter_mut().filter(|e| follow_through_pending(e)) {
            if let Some(pr_number) = entry.pr_number {
                close_rethink_children(repo_name, store, host, entry, pr_number, actor, &mut report)?;
            }
        }

        // A merged rethink issue with follow-through still pending is not done yet: its children stay blocked.
        let done_issues: HashSet<u64> = if entries.iter().any(|e| !e.blocked_by.is_empty()) {
            store.with(|s| s.queue_done_issue_numbers(repo_name, crate::rethink::FOLLOW_THROUGH_PENDING))?
        } else {
            HashSet::new()
        };

        let (effective_cap, recovery_active) =
            effective_in_flight_cap(cfg.max_in_flight, cfg.auto_recovery, cfg.paused, &entries);
        report.effective_cap = effective_cap;
        report.recovery_active = recovery_active;

        let in_flight = count_in_flight(&entries);

        let asked: HashSet<u64> = open_asks.iter().filter_map(|a| a.issue).collect();
        // Hydrate any tracked PRs that aren't in the open-PR list (e.g. merged/closed) before computing branch facts.
        for entry in &entries {
            if let Some(n) = tracked_pr_to_hydrate(entry, &asked) {
                drop(pr_snapshot.lookup_tracked_pr(n));
            }
        }
        let snapshot_entries = entries.clone();
        let pr_facts = open_pr_facts(repo_name, cfg, &entries, &pr_snapshot.prs, worktrees);
        let pr_files: HashMap<u64, Vec<String>> = pr_facts.iter().map(|(i, (_, f))| (*i, f.files.clone())).collect();
        let remaining = if let Some(slots) = heavy.as_deref() {
            let plan = HeavyPlanCtx {
                worktrees,
                cfg,
                host,
                snapshot_entries: &snapshot_entries,
                prs: &pr_snapshot.prs,
                lane_by_name: &lane_by_name,
                lanes_known,
                asked: &asked,
                done_issues: &done_issues,
                pr_facts: &pr_facts,
                pr_files: &pr_files,
                verify_enabled,
                in_flight,
                effective_cap,
                now: Store::now_ts(),
            };
            plan_heavy_entries(&entries, &plan, slots, &mut turn.deferred_checks)
        } else {
            entries.into_iter().map(|entry| entry.issue).collect()
        };
        report.in_flight = in_flight;
        PendingDrive {
            remaining,
            prs: pr_snapshot.prs,
            failed_lookups: pr_snapshot.failed_lookups,
            lane_by_name,
            lanes_known,
            done_issues,
            asked,
            snapshot_entries,
            pr_facts,
            pr_files,
            heavy_tracker: HeavyTickTracker::default(),
            report,
        }
    };
    let PendingDrive {
        mut remaining,
        prs,
        failed_lookups,
        lane_by_name,
        lanes_known,
        done_issues,
        mut asked,
        mut snapshot_entries,
        mut pr_facts,
        mut pr_files,
        mut heavy_tracker,
        mut report,
    } = state;
    let mut pr_snapshot = PrSnapshot {
        host,
        cfg,
        prs,
        failed_lookups,
        refreshed_after_lanes: true,
    };
    let effective_cap = report.effective_cap;
    let mut in_flight = report.in_flight;
    let before = heavy.as_deref().map(HeavySlots::grants);
    let mut yield_after_check = false;
    while !remaining.is_empty() || turn.has_queued_checks() {
        if remaining.is_empty()
            || turn.request.is_some()
            || heavy
                .as_deref()
                .is_some_and(|slots| slots.can_run_check() && (yield_after_check || Some(slots.grants()) != before))
        {
            report.in_flight = in_flight;
            turn.pending = Some(PendingDrive {
                remaining,
                prs: pr_snapshot.prs,
                failed_lookups: pr_snapshot.failed_lookups,
                lane_by_name,
                lanes_known,
                done_issues,
                asked,
                snapshot_entries,
                pr_facts,
                pr_files,
                heavy_tracker,
                report,
            });
            return Ok(None);
        }
        let Some(issue) = remaining.pop_front() else { break };
        if turn
            .checking
            .as_ref()
            .is_some_and(|c| c.repo == repo_name && c.issue == issue)
        {
            continue;
        }
        // Reload fresh entry and open-ask flag from one SQLite snapshot so a concurrent `answer_ask` can never
        // split the two reads (stale `entry` with `open_ask = false`), and concurrent edits or rethink
        // follow-through on earlier entries are never clobbered.
        let Some((mut fresh, open_ask)) = store.with(|s| s.queue_get_with_open_ask(repo_name, issue))? else {
            continue;
        };
        let entry = &mut fresh;
        turn.serial_busy |= turn.spawned && !cfg.serial.is_empty();
        let loaded_stage = entry.stage;
        let loaded_pr_draft = entry.pr_draft;
        let loaded_heavy_bypasses = entry.workflow.heavy_bypasses;
        let mut expected_pr = ExpectedPrState::from_entry(entry);
        let mut had_pr = entry.pr_number.is_some();
        if entry.stage.is_terminal() {
            continue;
        }

        let is_spike = entry.workflow.spike.is_some();
        let hold_wait = entry.stage == IssueStage::Parked || open_ask;
        let lane_live = is_lane_live_for_entry(entry, lanes_known, &lane_by_name);

        let dep_override = is_dependency_of_occupied(entry.issue, &snapshot_entries);
        let can_start_new = !cfg.paused && (in_flight < effective_cap || dep_override);

        let first_impl_candidate = is_first_impl_candidate(entry);

        // A spike never has a PR: one that mentions the issue is not its own, and must not move it on.
        let mut matched_pr = if is_spike {
            None
        } else if let Some(n) = entry.pr_number {
            if hold_wait {
                pr_snapshot.prs.iter().find(|p| p.number == n).cloned()
            } else {
                match pr_snapshot.lookup_tracked_pr(n) {
                    Ok(pr) => Some(pr),
                    Err(err) => {
                        let reason = format!("PR #{n} lookup failed, waiting for the next tick");
                        if entry.waiting.as_deref() != Some(reason.as_str()) {
                            entry.waiting = Some(reason);
                            entry.updated_at = Store::now_ts();
                            store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                        }
                        report.actions.push(format!(
                            "{repo_name}#{}: PR #{n} lookup failed, waiting for the next tick: {err}",
                            entry.issue
                        ));
                        continue;
                    }
                }
            }
        } else if first_impl_candidate {
            None
        } else {
            match_eligible_pr_for_entry(entry, cfg, &pr_snapshot.prs, &snapshot_entries)
        };

        let pre_impl = if !hold_wait && pre_impl_enabled && !is_spike && matched_pr.is_none() && !lane_live {
            // Without the labels drover can't tell whether a stage applies: wait, never skip it and start impl.
            match host.get_issue(entry.issue) {
                Ok(issue) => next_pre_impl_stage(&cfg.roles, &cfg.role_labels, &issue.labels, &entry.workflow.done),
                Err(e) => {
                    report.actions.push(format!(
                        "{repo_name}#{}: issue lookup failed, waiting for the next tick: {e:#}",
                        entry.issue
                    ));
                    continue;
                }
            }
        } else {
            None
        };

        if first_impl_candidate && pre_impl.is_none() {
            let ready_for_impl = is_ready_for_first_impl(
                hold_wait,
                lane_live,
                heavy.as_deref(),
                can_start_new,
                entry,
                &done_issues,
            );
            match resolve_first_impl_adoption(
                &ctx,
                entry,
                &mut expected_pr,
                &pr_snapshot.prs,
                &mut snapshot_entries,
                ready_for_impl && !turn.serial_busy,
                &mut in_flight,
                &mut had_pr,
                actor,
                &mut report,
                opened_asks,
            )? {
                FirstImplAdoption::None => {}
                FirstImplAdoption::Matched(pr) => matched_pr = Some(*pr),
                FirstImplAdoption::OpenedAsk => {
                    asked.insert(entry.issue);
                    continue;
                }
            }
        }

        if let Some(pr) = &matched_pr {
            let foreign_issue = pr.issue.is_some_and(|n| n != entry.issue);
            if pr.state.eq_ignore_ascii_case("closed") || foreign_issue {
                entry.pr_number = None;
                entry.pr_url = None;
                entry.pr_draft = false;
                entry.head_sha = None;
                entry.last_verdict = None;
                entry.workflow.verify = None;
                entry.workflow.update_conflict = None;
                entry.workflow.pr_head_branch = None;
                clear_findings(entry);
                matched_pr = match_eligible_pr_for_entry(entry, cfg, &pr_snapshot.prs, &snapshot_entries);
            }
        }

        let mut pr_just_opened = false;
        if let Some(pr) = &matched_pr {
            let (opened, pr_changed) = sync_matched_pr_metadata(entry, pr, lane_live);
            pr_just_opened = opened;
            if pr_changed {
                sync_snapshot_entry(&mut snapshot_entries, entry);
            }
        }

        ensure_entry_branch_facts(
            repo_name,
            cfg,
            worktrees,
            entry,
            matched_pr.as_ref(),
            hold_wait,
            &mut pr_facts,
            &mut pr_files,
        );

        // Parked issues and issues with an open ask always resolve to `FlowAction::Wait`; skip host lookups so we
        // don't hold a stale snapshot across network I/O.
        let checks = match &matched_pr {
            Some(pr) if !hold_wait && pr.state.eq_ignore_ascii_case("open") => {
                pr_body::status(cfg, host, worktrees, entry, pr, lane_live || !lanes_known)
            }
            _ => CheckState::None,
        };

        let mut facts = IssueFacts {
            entry: entry.clone(),
            pr: matched_pr.clone(),
            checks,
            lane_live,
            open_ask,
            integration: cfg.integration.clone(),
            max_rounds: cfg.max_rounds,
            pre_impl,
            verify: verify_enabled,
            behind: cfg.update_before_review && pr_facts.get(&entry.issue).is_some_and(|(_, f)| f.behind),
            overlap: None,
            now: Store::now_ts(),
        };

        // Only probe when a green PR would otherwise advance to review or its preparatory update.
        // Keep heavy priority based on files, and let the same decision rules report the actual blocker.
        if cfg.serialize_overlaps
            && checks == CheckState::Pass
            && matches!(
                decide(&facts, can_start_new, &done_issues),
                FlowAction::SpawnReview { .. } | FlowAction::Update { .. }
            )
        {
            facts.overlap = crate::flow::find_overlap_unless(entry, &snapshot_entries, &pr_files, &asked, |peer| {
                let Some((earlier, _)) = pr_facts.get(&peer.issue) else {
                    return false;
                };
                matched_pr
                    .as_ref()
                    .is_some_and(|pr| worktrees.heads_merge_cleanly(repo_name, earlier, &pr.head_sha))
            });
        }

        // Heavy slots are fleet-wide: a dependency override lifts this repo's cap, never the heavy one.
        let fast_path_pr = is_heavy_fast_path_pr(
            heavy.as_deref(),
            matched_pr.as_ref(),
            entry,
            &snapshot_entries,
            &pr_files,
            &asked,
            facts.overlap.is_some(),
            cfg.fast_path_max_files,
        );
        if turn.checking.as_ref().is_some_and(|c| c.owns(entry, facts.pr.as_ref())) {
            continue;
        }
        let decided = decide(&facts, can_start_new, &done_issues);
        let decided = repair::route_interrupted(&ctx, worktrees, entry, matched_pr.as_ref(), lane_live, decided);
        let share_with_repairs = cfg.prefer_open_prs() && matches!(decided, FlowAction::SpawnImpl);
        let gated_by_heavy_build = is_gated_by_heavy_build(heavy.as_deref(), &decided);
        let action = match heavy.as_deref() {
            Some(slots) => slots.gate(decided),
            None => decided,
        };
        turn.waiting.heavy |= gated_by_heavy_build;
        let action = turn.serial_gate(action);
        let action = if heavy.is_some() && action_needs_slot(&action) {
            disk_wait().map_or(action, |reason| FlowAction::Wait { reason })
        } else {
            action
        };
        match action {
            FlowAction::Wait { reason } => {
                update_wait_heavy_bypasses(
                    entry,
                    gated_by_heavy_build,
                    &reason,
                    &mut heavy_tracker,
                    share_with_repairs,
                );
                if wait_state_changed(
                    entry,
                    &expected_pr,
                    &reason,
                    pr_just_opened,
                    loaded_pr_draft,
                    loaded_heavy_bypasses,
                ) {
                    entry.waiting = Some(reason.clone());
                    entry.updated_at = Store::now_ts();
                    let overlap = facts.overlap.as_ref().filter(|o| reason == overlap_wait_reason(o));
                    let require_open_ask = wait_requires_open_ask(open_ask, &reason);
                    store.with(|s| {
                        let saved = s.queue_save_drive_wait(
                            entry,
                            loaded_stage,
                            &expected_pr,
                            require_open_ask,
                            pr_just_opened,
                        )?;
                        if saved {
                            if let Some(overlap) = overlap {
                                s.append_event(
                                    repo_name,
                                    Some(entry.issue),
                                    "conflict-predicted",
                                    actor,
                                    &json!({
                                        "pr": entry.pr_number,
                                        "peer": overlap.issue,
                                        "files": overlap.files,
                                    }),
                                )?;
                            }
                        }
                        Ok(())
                    })?;
                }
            }
            FlowAction::MarkMerged => {
                let pr_number = entry.pr_number;
                let mut data = json!({"pr": entry.pr_number, "head_sha": entry.head_sha, "title": entry.title});
                attach_issue_labels(host, entry.issue, &mut data);
                // Best-effort: a PR merged outside drover still closes its issue on the host.
                close_issue_best_effort(host, store, actor, entry, &mut report)?;
                entry.stage = IssueStage::Merged;
                entry.waiting = None;
                entry.lane = None;
                entry.workflow.heavy_bypasses = 0;
                entry.updated_at = Store::now_ts();
                let saved = store.with(|s| {
                    if s.queue_save_drive_expected(entry, &expected_pr)? {
                        s.append_event(repo_name, Some(entry.issue), "merged", actor, &data)?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                })?;
                if saved {
                    report
                        .actions
                        .push(format!("{repo_name}#{}: marked merged", entry.issue));
                    if let Some(pr_number) = pr_number {
                        close_rethink_children(repo_name, store, host, entry, pr_number, actor, &mut report)?;
                    }
                }
            }
            FlowAction::SpawnPreImpl { stage } => {
                let role = stage.as_str();
                let branch = default_impl_branch(entry);
                let cwd = ctx.prepare(worktrees, entry.issue, &branch, actor)?;
                let issue_obj = host.get_issue(entry.issue).ok();
                let title = issue_obj
                    .as_ref()
                    .map(|i| i.title.clone())
                    .or_else(|| entry.title.clone())
                    .unwrap_or_else(|| format!("Issue #{}", entry.issue));
                let body = issue_obj.as_ref().map_or_default(|i| i.body.clone());
                let task = match stage {
                    PreImplStage::Design => {
                        "Produce a design: the user-facing behaviour, the chosen approach and alternatives considered, risks, open questions, and how the acceptance criteria will be checked.".to_string()
                    }
                    PreImplStage::Architect => {
                        format!(
                            "Produce an architecture plan: affected crates/modules and layers (respect `{}`), interface and data changes, migrations, and a step-by-step implementation plan with the tests to add.",
                            crate::needs::path(crate::needs::Need::ArchToml)
                        )
                    }
                };
                let earlier = stage_notes_section(entry);
                let feedback = entry
                    .workflow
                    .notes
                    .get(&stage_feedback_key(stage))
                    .map_or_default(|f| {
                        format!(
                            "\n## Owner feedback on the previous {role} notes\nThe owner asked for revisions. Address this feedback in your new notes:\n{}\n",
                            f.trim()
                        )
                    });
                let mockups = if cfg.approve_pre_impl {
                    format!(" Save any mockup or diagram images as PNG files in `{DESIGN_IMAGES_DIR}/` (leave them uncommitted): drover attaches them to the owner approval ask.")
                } else {
                    String::new()
                };
                let prompt = format!(
                    "Run the {role} stage for {repo_name}#{} ({title}) before implementation, targeting `{}`.\n\nIssue description:\n{body}\n{}{earlier}{feedback}\n{task}\nDo not edit source files, commit, push, or open a PR.{mockups} End with your complete {role} notes as your final message: drover posts them on the issue and hands them to the impl lane.",
                    entry.issue,
                    cfg.integration,
                    ctx.conventions(role, &cwd),
                );
                let req = SpawnRequest {
                    expected_stage: loaded_stage,
                    target_stage: stage.issue_stage(),
                    expected_pr: expected_pr.clone(),
                    role,
                    cwd,
                    prompt,
                    reviewer: false,
                    actor,
                };
                if let Some(lane_name) = ctx.claim_and_spawn(
                    entry,
                    req,
                    &done_issues,
                    |e| {
                        e.waiting = None;
                        e.title = Some(title);
                        e.workflow.heavy_bypasses = 0;
                    },
                    |lane_name| Some((format!("spawn-{role}"), json!({"lane": lane_name, "branch": branch}))),
                )? {
                    turn.record_spawn(&mut in_flight, loaded_stage, had_pr);
                    report
                        .actions
                        .push(format!("{repo_name}#{}: spawned {role} lane {lane_name}", entry.issue));
                }
            }
            FlowAction::SpawnImpl => {
                let branch = resolve_impl_branch(
                    repo_name,
                    cfg,
                    worktrees,
                    entry,
                    matched_pr.as_ref(),
                    &pr_snapshot.prs,
                    &snapshot_entries,
                );
                let persist_impl_branch = should_persist_impl_branch(matched_pr.as_ref(), entry, &branch);
                let cwd = ctx.prepare(worktrees, entry.issue, &branch, actor)?;
                let issue_obj = host.get_issue(entry.issue).ok();
                let title = issue_obj
                    .as_ref()
                    .map(|i| i.title.clone())
                    .or_else(|| entry.title.clone())
                    .unwrap_or_else(|| format!("Issue #{}", entry.issue));
                let body = issue_obj.as_ref().map_or_default(|i| i.body.clone());
                let conv_section = format!("{}{}", ctx.conventions("impl", &cwd), stage_notes_section(entry));
                let pr_howto = if cfg.provider == ProviderKind::Anvil {
                    anvil_pr_howto(cfg, &branch, &title, entry.issue)
                } else {
                    format!(
                        "When finished, run tests, push `{branch}`, and open a pull request targeting `{}` referencing `Fixes #{}`.",
                        cfg.integration, entry.issue
                    )
                };
                let pr_body_note = pr_body_howto();
                let prompt = format!(
                    "Implement {repo_name}#{} ({title}) on branch `{branch}` targeting `{}`.\n\nIssue description:\n{body}\n{conv_section}\n{pr_howto}\n{pr_body_note}",
                    entry.issue, cfg.integration
                );
                let req = SpawnRequest {
                    expected_stage: loaded_stage,
                    target_stage: IssueStage::Impl,
                    expected_pr: expected_pr.clone(),
                    role: "impl",
                    cwd,
                    prompt,
                    reviewer: false,
                    actor,
                };
                if let Some(lane_name) = ctx.claim_and_spawn(
                    entry,
                    req,
                    &done_issues,
                    |e| {
                        e.waiting = None;
                        e.title = Some(title);
                        e.workflow.impl_started_at = Some(Store::now_ts());
                        e.workflow.impl_retry_after = None;
                        e.workflow.heavy_bypasses = 0;
                        if persist_impl_branch {
                            e.workflow.impl_branch = Some(branch.clone());
                        }
                    },
                    |lane_name| Some(("spawn-impl".into(), json!({"lane": lane_name, "branch": branch}))),
                )? {
                    sync_snapshot_entry(&mut snapshot_entries, entry);
                    hold_slot(heavy.as_deref_mut(), repo_name, &lane_name, "impl", entry.issue);
                    heavy_tracker.repairs_since_impl = 0;
                    turn.record_spawn(&mut in_flight, loaded_stage, had_pr);
                    report
                        .actions
                        .push(format!("{repo_name}#{}: spawned impl lane {lane_name}", entry.issue));
                }
            }
            FlowAction::RunChecks { pr_number, head_sha } => {
                // A check whose worker errored goes after every other ready check in this repo.
                if turn.background && !turn.retry_pass && checks::is_errored(entry) {
                    turn.retry_checks.push_back(entry.issue);
                    continue;
                }
                // Publication would reject a result against another base, so never spend the worker on it.
                if let Some(reason) = checks::base_refusal(cfg, pr_number, matched_pr.as_ref()) {
                    record_refusal(repo_name, store, entry, &expected_pr, &reason, &mut report)?;
                    continue;
                }
                // Share the daemon's one local worker across all repos. Revisit waiting checks in
                // scheduler order after giving every ready non-check action a chance.
                if turn.checking.is_some() && cfg.check_cmd.is_some() {
                    checks::wait(store, entry, &expected_pr, heavy_tracker.bypassed_by_check(entry))?;
                    continue;
                }
                if turn.background && !turn.check_pass && heavy.as_deref().is_none_or(HeavySlots::allows_overflow) {
                    turn.deferred_checks.push_back(entry.issue);
                    continue;
                }
                let branch = pr_branch(matched_pr.as_ref(), entry);
                let spec = CheckoutSpec {
                    pr_number,
                    head_sha: &head_sha,
                    action_label: "checks",
                    require_clean: true,
                };
                let Some(cwd) = prepare_verified_checkout(
                    &ctx,
                    worktrees,
                    entry,
                    &expected_pr,
                    &branch,
                    &spec,
                    actor,
                    &mut report,
                )?
                else {
                    continue;
                };
                // Publication compares the local branch, so a detached or foreign checkout must wait here.
                if let Some(reason) = checks::branch_refusal(cfg, worktrees, &cwd, pr_number, &branch) {
                    record_refusal(repo_name, store, entry, &expected_pr, &reason, &mut report)?;
                    continue;
                }
                let conv_chk = RepoConventions::load(&cwd);
                let resolved_cmd = conv_chk.resolve_check_cmd(cfg.check_cmd.as_deref(), &cwd);
                let Some(base_check_cmd) = resolved_cmd.as_deref() else {
                    if cfg.provider == crate::config::ProviderKind::Anvil && entry.failed_heads.contains(&head_sha) {
                        let reason = "cannot recheck a failed head without a gate command";
                        record_refusal(repo_name, store, entry, &expected_pr, reason, &mut report)?;
                        continue;
                    }
                    // No local check_cmd configured — mark status pass so review can proceed.
                    drop(host.post_commit_status(&head_sha, "success", "drover/checks", "no check_cmd configured"));
                    entry.stage = IssueStage::Checking;
                    entry.head_sha = Some(head_sha.clone());
                    entry.workflow.heavy_bypasses = 0;
                    entry.updated_at = Store::now_ts();
                    if store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))? {
                        report.actions.push(format!(
                            "{repo_name}#{}: PR #{pr_number} checks passed (no check_cmd)",
                            entry.issue
                        ));
                    }
                    continue;
                };
                if turn.checking.is_some() {
                    checks::wait(store, entry, &expected_pr, heavy_tracker.bypassed_by_check(entry))?;
                    continue;
                }
                if heavy.as_deref().is_some_and(|slots| !slots.can_run_check()) {
                    turn.waiting.heavy = true;
                    // A check command will build: in a heavy repo it needs a free slot or an overflow check pass.
                    if heavy_tracker.bypassed_by_check(entry) {
                        entry.workflow.heavy_bypasses = entry.workflow.heavy_bypasses.saturating_add(1);
                    }
                    if entry.waiting.as_deref() != Some(HEAVY_WAIT)
                        || entry.workflow.heavy_bypasses != loaded_heavy_bypasses
                    {
                        entry.waiting = Some(HEAVY_WAIT.into());
                        entry.updated_at = Store::now_ts();
                        store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                    }
                    continue;
                }
                if heavy.is_some() {
                    if let Some(reason) = disk_wait() {
                        if !checks::is_errored(entry) && entry.waiting.as_ref() != Some(&reason) {
                            entry.waiting = Some(reason);
                            entry.updated_at = Store::now_ts();
                            store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                        }
                        continue;
                    }
                }
                yield_after_check = heavy.as_deref().is_some_and(HeavySlots::allows_overflow);
                let consumed_overflow_check = heavy.as_deref_mut().is_some_and(HeavySlots::record_check_run);
                // A fast-path check bypasses older checks whether it took a free slot or the overflow pass: either
                // way it holds the daemon's one worker ahead of them.
                record_heavy_fast_check(&mut heavy_tracker, fast_path_pr, entry);
                let Some(pr) = matched_pr.as_ref() else {
                    continue;
                };
                let live_body = pr.body.as_str();
                let mut body_warnings = Vec::new();
                let (body_sync, refused) =
                    pr_body::sync_for_check(host, &cwd, pr, entry.workflow.failed_input.as_ref(), &mut body_warnings);
                pr_body::record(store, repo_name, entry.issue, actor, &body_sync, pr_number, &mut report);
                let pr_body = body_sync.body(live_body);
                let base_check_cmd = pr_body::gate_command(cfg, base_check_cmd);
                let gk_cmd = crate::needs::gatekeeper_check_cmd();
                let effective_cmd = if (base_check_cmd.starts_with(&gk_cmd)
                    || base_check_cmd.starts_with("gatekeeper check"))
                    && !base_check_cmd.contains("--pr-body")
                {
                    let body_rel = body_sync.write_gate_file(&cwd, pr_body, &mut body_warnings);
                    let safe_head = head_sha.replace('\'', "");
                    let safe_base = cfg.integration.replace('\'', "");
                    let base_flag = if base_check_cmd.contains("--base") {
                        String::new()
                    } else {
                        format!(" --base 'origin/{safe_base}'")
                    };
                    format!("GATEKEEPER_HEAD='{safe_head}' {base_check_cmd}{base_flag} --pr-body {body_rel}")
                } else {
                    base_check_cmd
                };
                for warning in body_warnings {
                    report
                        .actions
                        .push(format!("{repo_name}#{}: PR body: {warning}", entry.issue));
                }
                let mut check = checks::Check {
                    entry: entry.clone(),
                    pr: pr_number,
                    head: head_sha,
                    branch,
                    cwd,
                    body: pr_body.to_string(),
                    refused,
                    command: effective_cmd,
                    overflow: consumed_overflow_check,
                    retry: checks::is_errored(entry),
                };
                if turn.background {
                    check.reserve(store, &expected_pr)?;
                    turn.request = Some(check);
                    report.actions.push(format!(
                        "{repo_name}#{}: queued checks for PR #{pr_number}",
                        entry.issue
                    ));
                } else {
                    let result = check.run(cfg, store, worktrees, actor)?;
                    check.publish(result, cfg, store, host, &expected_pr, actor, opened_asks, &mut report)?;
                }
            }
            FlowAction::Update { pr_number, head_sha } => {
                let branch = pr_branch(matched_pr.as_ref(), entry);
                run_update(
                    &ctx,
                    store,
                    worktrees,
                    actor,
                    entry,
                    &expected_pr,
                    &branch,
                    (pr_number, head_sha),
                    &mut report,
                )?;
                // Keep this tick's shared-file prediction, but never clear a hold using an old head.
                pr_facts.remove(&entry.issue);
            }
            FlowAction::SpawnReview { pr_number, head_sha } => {
                let branch = pr_branch(matched_pr.as_ref(), entry);
                let spec = CheckoutSpec {
                    pr_number,
                    head_sha: &head_sha,
                    action_label: "review",
                    require_clean: true,
                };
                let Some(cwd) = prepare_verified_checkout(
                    &ctx,
                    worktrees,
                    entry,
                    &expected_pr,
                    &branch,
                    &spec,
                    actor,
                    &mut report,
                )?
                else {
                    continue;
                };
                let prompt = format!(
                    "Review PR #{pr_number} for {repo_name}#{} at head `{head_sha}`.\n{}\n{}\nEnd your final line with exactly `VERDICT: PASS` or `VERDICT: FAIL`.\n\nDiff:\n```diff\n{}\n```",
                    entry.issue,
                    review_guidance(entry.round, cfg.max_rounds),
                    ctx.conventions("rev", &cwd),
                    diff_excerpt(host, pr_number),
                );
                let req = SpawnRequest {
                    expected_stage: loaded_stage,
                    target_stage: IssueStage::Review,
                    expected_pr: expected_pr.clone(),
                    role: "review",
                    cwd,
                    prompt,
                    reviewer: true,
                    actor,
                };
                if let Some(lane_name) = ctx.claim_and_spawn(
                    entry,
                    req,
                    &done_issues,
                    |e| {
                        e.head_sha = Some(head_sha.clone());
                        e.waiting = None;
                        e.workflow.heavy_bypasses = 0;
                    },
                    |lane_name| {
                        Some((
                            "spawn-review".into(),
                            json!({"pr": pr_number, "head_sha": head_sha, "lane": lane_name, "branch": branch}),
                        ))
                    },
                )? {
                    turn.record_spawn(&mut in_flight, loaded_stage, had_pr);
                    report.actions.push(format!(
                        "{repo_name}#{}: spawned review lane {lane_name} for PR #{pr_number}",
                        entry.issue
                    ));
                }
            }
            FlowAction::SpawnVerify { pr_number, head_sha } => {
                let branch = pr_branch(matched_pr.as_ref(), entry);
                let spec = CheckoutSpec {
                    pr_number,
                    head_sha: &head_sha,
                    action_label: "verify",
                    require_clean: true,
                };
                let Some(cwd) = prepare_verified_checkout(
                    &ctx,
                    worktrees,
                    entry,
                    &expected_pr,
                    &branch,
                    &spec,
                    actor,
                    &mut report,
                )?
                else {
                    continue;
                };
                let body = host.get_issue(entry.issue).map_or_default(|i| i.body);
                let har_dir = crate::har::resolve_verify_har_dir(&cwd);
                let har_note = format!(
                    "Network HAR captures saved to `${}` (`{}` as `<screen>.har`) are automatically scrubbed and analyzed when verify finishes.",
                    crate::har::HAR_DIR_ENV,
                    har_dir.display()
                );
                let prompt = format!(
                    "Verify PR #{pr_number} for {repo_name}#{} at head `{head_sha}` (second verdict stage, after a passing review).\nCheck each acceptance criterion of the issue, runtime behaviour, and that regression tests cover the change. Run targeted tests where practical. Do not push changes.\n{har_note}\n\nIssue description:\n{body}\n{}\nEnd your final line with exactly `VERDICT: PASS` or `VERDICT: FAIL`.\n\nDiff:\n```diff\n{}\n```",
                    entry.issue,
                    ctx.conventions("verify", &cwd),
                    diff_excerpt(host, pr_number),
                );
                let req = SpawnRequest {
                    expected_stage: loaded_stage,
                    target_stage: IssueStage::Verify,
                    expected_pr: expected_pr.clone(),
                    role: "verify",
                    cwd,
                    prompt,
                    reviewer: true,
                    actor,
                };
                if let Some(lane_name) = ctx.claim_and_spawn(
                    entry,
                    req,
                    &done_issues,
                    |e| {
                        e.workflow.verify = None;
                        e.waiting = None;
                        e.workflow.heavy_bypasses = 0;
                    },
                    |lane_name| {
                        Some((
                            "spawn-verify".into(),
                            json!({"pr": pr_number, "head_sha": head_sha, "lane": lane_name, "branch": branch}),
                        ))
                    },
                )? {
                    turn.record_spawn(&mut in_flight, loaded_stage, had_pr);
                    report.actions.push(format!(
                        "{repo_name}#{}: spawned verify lane {lane_name} for PR #{pr_number}",
                        entry.issue
                    ));
                }
            }
            FlowAction::SpawnFix {
                pr_number,
                head_sha,
                next_round,
                reason,
            } => {
                let branch = pr_branch(matched_pr.as_ref(), entry);
                let spec = CheckoutSpec {
                    pr_number,
                    head_sha: &head_sha,
                    action_label: "fix",
                    require_clean: false,
                };
                let Some(cwd) = prepare_verified_checkout(
                    &ctx,
                    worktrees,
                    entry,
                    &expected_pr,
                    &branch,
                    &spec,
                    actor,
                    &mut report,
                )?
                else {
                    continue;
                };
                if let Err(err) = repair::verify_dispatch(store, entry, cfg, ctx.lanes, &cwd, matched_pr.as_ref()) {
                    entry.waiting = Some(format!("refused fix: {err}"));
                    entry.updated_at = Store::now_ts();
                    store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                    continue;
                }
                let failure_notes = findings_section(entry, &head_sha);
                let prompt = format!(
                    "Fix PR #{pr_number} for {repo_name}#{} (round {next_round}) on branch `{branch}`.\nReason: {reason}\nHead: {head_sha}\n{failure_notes}{}{}\nFix the issue and run tests. {}",
                    entry.issue,
                    owner_notes_section(entry),
                    ctx.conventions("fix", &cwd),
                    fix_handoff(&branch, &cfg.integration),
                );
                let req = SpawnRequest {
                    expected_stage: loaded_stage,
                    target_stage: IssueStage::Fix,
                    expected_pr: expected_pr.clone(),
                    role: "fix",
                    cwd,
                    prompt,
                    reviewer: false,
                    actor,
                };
                if let Some(lane_name) = ctx.claim_and_spawn(
                    entry,
                    req,
                    &done_issues,
                    |e| {
                        record_failed_head(e, &head_sha);
                        e.round = next_round;
                        e.head_sha = Some(head_sha);
                        e.last_verdict = None;
                        e.workflow.verify = None;
                        e.workflow.update_conflict = None;
                        e.workflow.heavy_bypasses = 0;
                        e.waiting = Some(reason.clone());
                    },
                    |lane_name| {
                        Some((
                            "spawn-fix".into(),
                            json!({"pr": pr_number, "round": next_round, "reason": reason, "lane": lane_name, "branch": branch}),
                        ))
                    },
                )? {
                    hold_slot(heavy.as_deref_mut(), repo_name, &lane_name, "fix", entry.issue);
                    heavy_tracker.repairs_since_impl = heavy_tracker.repairs_since_impl.saturating_add(1);
                    if fast_path_pr {
                        heavy_tracker.record_fast_build(entry);
                    }
                    turn.record_spawn(&mut in_flight, loaded_stage, had_pr);
                    report.actions.push(format!(
                        "{repo_name}#{}: spawned fix round {next_round} ({reason})",
                        entry.issue
                    ));
                }
            }
            FlowAction::Merge { pr_number, grant } => {
                let sha_str = grant.head().to_string();
                let pre_merge = store.with(|s| {
                    if let Some(hold) = s.land_hold_for(repo_name)? {
                        return Ok(PreMerge::Hold(hold));
                    }
                    let Some((fresh, open_ask_now)) = s.queue_get_with_open_ask(repo_name, entry.issue)? else {
                        return Ok(PreMerge::Abort);
                    };
                    if pre_merge_aborted(
                        &fresh,
                        loaded_stage,
                        pr_number,
                        &expected_pr,
                        &sha_str,
                        open_ask_now,
                        &done_issues,
                    ) {
                        return Ok(PreMerge::Abort);
                    }
                    if let Some(reason) =
                        crate::ratchet::invariants::merge_law_refusal(s, repo_name, entry.issue, &sha_str)?
                    {
                        return Ok(PreMerge::LawRefused(reason));
                    }
                    Ok(PreMerge::Proceed)
                })?;
                match pre_merge {
                    PreMerge::Hold(hold) => {
                        // `drover land pause`: the PR is ready, only the merge waits. The grant is re-earned at the
                        // then-current head once landing resumes.
                        let reason = land_hold_wait_reason(&hold);
                        if entry.waiting.as_deref() != Some(reason.as_str()) {
                            entry.waiting = Some(reason);
                            entry.updated_at = Store::now_ts();
                            store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                        }
                        continue;
                    }
                    PreMerge::LawRefused(reason) => {
                        if entry.waiting.as_deref() != Some(reason.as_str()) {
                            entry.waiting = Some(reason.clone());
                            entry.updated_at = Store::now_ts();
                            let saved = store.with(|s| {
                                if s.queue_save_drive_expected(entry, &expected_pr)? {
                                    s.append_event(
                                        repo_name,
                                        Some(entry.issue),
                                        "merge-refused",
                                        actor,
                                        &json!({"pr": pr_number, "head_sha": sha_str, "reason": reason}),
                                    )?;
                                    Ok(true)
                                } else {
                                    Ok(false)
                                }
                            })?;
                            if saved {
                                report.actions.push(format!("{repo_name}#{}: {reason}", entry.issue));
                            }
                        }
                        continue;
                    }
                    PreMerge::Abort => continue,
                    PreMerge::Proceed => {}
                }
                if let Err(err) = host.merge_pr(pr_number, &grant) {
                    // A merge already failed and is waiting for a slot: the retry each tick is not news, so it
                    // logs nothing until the issue moves on.
                    let wait = if turn.serial_busy {
                        turn.waiting.serial = true;
                        Some(SERIAL_WAIT.to_string())
                    } else if heavy.as_deref().is_some_and(|slots| !slots.free()) {
                        turn.waiting.heavy = true;
                        Some(HEAVY_WAIT.to_string())
                    } else if heavy.is_some() {
                        disk_wait()
                    } else {
                        None
                    };
                    let already_waiting = entry.waiting.as_deref().is_some_and(|reason| {
                        matches!(reason, HEAVY_WAIT | SERIAL_WAIT) || crate::disk::is_disk_wait(reason)
                    });
                    let msg = format!("{err:#}");
                    if !already_waiting {
                        store.with(|s| {
                            s.append_event(
                                repo_name,
                                Some(entry.issue),
                                "merge-failed",
                                actor,
                                &json!({"pr": pr_number, "head_sha": sha_str, "error": msg}),
                            )
                        })?;
                    }
                    if let Some(wait) = wait {
                        // The merge is retried next tick; the rebase lane waits for a slot like any fix lane.
                        if entry.waiting.as_ref() != Some(&wait) {
                            entry.waiting = Some(wait.clone());
                            entry.updated_at = Store::now_ts();
                            if store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))? {
                                report.actions.push(format!(
                                    "{repo_name}#{}: merge PR #{pr_number} failed; rebase lane waits ({wait})",
                                    entry.issue
                                ));
                            }
                        }
                        continue;
                    }
                    let branch = pr_branch(matched_pr.as_ref(), entry);
                    let spec = CheckoutSpec {
                        pr_number,
                        head_sha: &sha_str,
                        action_label: "fix",
                        require_clean: false,
                    };
                    let Some(cwd) = prepare_verified_checkout(
                        &ctx,
                        worktrees,
                        entry,
                        &expected_pr,
                        &branch,
                        &spec,
                        actor,
                        &mut report,
                    )?
                    else {
                        continue;
                    };
                    let prompt = format!(
                        "Rebase PR #{pr_number} for {repo_name}#{} onto `origin/{}` and resolve merge conflicts.\nMerge error: {msg}\n{}\n{}",
                        entry.issue,
                        cfg.integration,
                        ctx.conventions("fix", &cwd),
                        fix_handoff(&branch, &cfg.integration),
                    );
                    let req = SpawnRequest {
                        expected_stage: loaded_stage,
                        target_stage: IssueStage::Fix,
                        expected_pr: expected_pr.clone(),
                        role: "fix",
                        cwd,
                        prompt,
                        reviewer: false,
                        actor,
                    };
                    if let Some(lane_name) = ctx.claim_and_spawn(
                        entry,
                        req,
                        &done_issues,
                        |e| {
                            e.round += 1;
                            e.waiting = Some("merge conflict — rebasing".into());
                            e.last_verdict = None;
                            e.workflow.heavy_bypasses = 0;
                        },
                        |_| None,
                    )? {
                        hold_slot(heavy.as_deref_mut(), repo_name, &lane_name, "fix", entry.issue);
                        turn.record_spawn(&mut in_flight, loaded_stage, had_pr);
                        report.actions.push(format!(
                            "{repo_name}#{}: merge PR #{pr_number} failed; spawned rebase fix lane {lane_name}",
                            entry.issue
                        ));
                    }
                    continue;
                }
                pr_snapshot.prs.retain(|p| p.number != pr_number);
                drop(host.comment_issue(
                    entry.issue,
                    &format!("Merged PR #{pr_number} (`{sha_str}`) into `{}`.", cfg.integration),
                ));
                // Best-effort: hosts merging into a non-default branch do not auto-close `Fixes #N`.
                close_issue_best_effort(host, store, actor, entry, &mut report)?;
                entry.stage = IssueStage::Merged;
                entry.waiting = None;
                entry.lane = None;
                entry.workflow.heavy_bypasses = 0;
                entry.updated_at = Store::now_ts();
                let mut merged_data = json!({
                    "pr": pr_number,
                    "head_sha": sha_str,
                    "integration": cfg.integration,
                    "title": entry.title,
                });
                attach_issue_labels(host, entry.issue, &mut merged_data);
                store.with(|s| {
                    s.queue_save_drive_expected(entry, &expected_pr)?;
                    s.append_event(repo_name, Some(entry.issue), "merged", actor, &merged_data)
                })?;
                let targets = mirror_targets(cfg);
                if let Ok(ah) = AnvilHost::from_config(cfg) {
                    for (remote_url, target_branch, leak_check) in targets {
                        drop(ah.trigger_mirror(remote_url, target_branch, leak_check));
                    }
                }
                report.actions.push(format!(
                    "{repo_name}#{}: merged PR #{pr_number} ({sha_str}) into {}",
                    entry.issue, cfg.integration
                ));
                let merged_body = matched_pr.as_ref().map_or("", |p| p.body.as_str());
                match store.with(|s| {
                    crate::ratchet::store::on_merge(s, repo_name, entry.issue, pr_number, &sha_str, merged_body, actor)
                }) {
                    Ok(moved) if !moved.is_empty() => report.actions.push(format!(
                        "{repo_name}#{}: ratchet moved {}",
                        entry.issue,
                        moved.join(", ")
                    )),
                    Ok(_) => {}
                    Err(e) => report
                        .actions
                        .push(format!("{repo_name}#{}: ratchet not recorded: {e:#}", entry.issue)),
                }
                close_rethink_children(repo_name, store, host, entry, pr_number, actor, &mut report)?;
            }
            FlowAction::SpawnSpike => {
                if spike_ctx.spawn(entry, loaded_stage, &done_issues, &mut report)? {
                    turn.record_spawn(&mut in_flight, loaded_stage, false);
                }
            }
            FlowAction::FinishSpike => {
                spike_ctx.finish(entry, None, "the spike lane disappeared", &mut report)?;
            }
            FlowAction::PromoteSpike => spike_ctx.promote(entry, &mut report)?,
            FlowAction::DropSpike => spike_ctx.drop_spike(entry, &mut report)?,
            FlowAction::EscalateAsk { question, options } => {
                entry.updated_at = Store::now_ts();
                let pending = PendingDriveAsk::Standard {
                    kind: "escalate",
                    question: &question,
                    options: &options,
                    waiting: None,
                };
                if let Some((ask, created)) = store.with(|s| {
                    s.queue_save_drive_with_ask_expected(entry, &expected_pr, Some(pending), None, &[], actor)
                })? {
                    if created {
                        opened_asks.push(ask.clone());
                    }
                    report
                        .actions
                        .push(format!("{repo_name}#{}: escalated ask {}", entry.issue, ask.id));
                }
            }
        }
    }

    record_open_prs_snapshot(open_prs_out, pr_snapshot.prs);
    report.in_flight = in_flight;
    Ok(Some(report))
}

/// Scrub verify and explore HAR folders for `cwd`, run HAR safety/pathology analysis, and file deduped findings.
/// Errors are logged to `report.actions` so one bad HAR or host failure never aborts a drive pass.
pub(crate) fn harvest_verify_hars(
    repo_name: &str,
    cfg: &RepoConfig,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    cwd: &Path,
    actor: &str,
    report: &mut DriveReport,
) {
    let dirs = crate::har::har_dirs_for_worktree(cwd);
    let analysis_cfg = match crate::ratchet::recipe::resolve(&crate::ratchet::recipe::Dir(cwd), "speed-app") {
        Ok(crate::ratchet::recipe::Resolved::Recipe { network: Some(net), .. }) => net.analysis_config(),
        _ => crate::har::AnalysisConfig::default(),
    };
    let mut findings = Vec::new();
    for dir in dirs {
        if !crate::har::is_non_symlink_dir(&dir) {
            continue;
        }
        match crate::har::scrub_dir_with_errors(&dir, true) {
            Ok((scrubbed, errs)) => {
                for err in errs {
                    report
                        .actions
                        .push(format!("{repo_name}: HAR scrub in `{}` failed: {err:#}", dir.display()));
                }
                for finding in crate::har::findings(&scrubbed, &analysis_cfg) {
                    findings.push((finding, None));
                }
            }
            Err(err) => {
                report
                    .actions
                    .push(format!("{repo_name}: HAR scrub in `{}` failed: {err:#}", dir.display()));
            }
        }
    }
    if !findings.is_empty() {
        drop(file_har_findings_for_drive(
            repo_name, cfg, store, host, &findings, actor, report,
        ));
    }
}

/// File deduped HAR findings, record human-readable action notes (and any errors) in `report`, and return
/// the dedupe keys of findings that were successfully delivered (filed, deduped, or held locally).
fn file_har_findings_for_drive(
    repo_name: &str,
    cfg: &RepoConfig,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    findings: &[(crate::har::HarFinding, Option<String>)],
    actor: &str,
    report: &mut DriveReport,
) -> Vec<String> {
    let res = crate::har::file_findings_best_effort_detailed(repo_name, cfg, store, host, findings, actor);
    for err in res.errors {
        report.actions.push(format!("{repo_name}: {err}"));
    }
    for f in res.filed {
        if f.held_public && !f.deduped {
            report.actions.push(format!(
                "{repo_name}: held public security HAR finding ({}) on `{}`",
                f.kind, f.screen
            ));
        } else if let Some(issue) = f.issue {
            if !f.deduped {
                report
                    .actions
                    .push(format!("{repo_name}: filed HAR finding #{issue} ({})", f.kind));
            }
        }
    }
    res.delivered_keys
}

pub(crate) mod checks;
mod pr_body;
pub(crate) use pr_body::GATE_DIR as GATE_PR_BODY_DIR;
pub(crate) mod repair;
pub(crate) use pr_body::LANE_BODY as LANE_PR_BODY;
#[cfg(test)]
mod tests;
