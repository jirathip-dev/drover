use crate::ask_images::{self, DESIGN_IMAGES_DIR};
use crate::check_runner::{Need, Offers, Pick};
use crate::cloud::{self, CloudPrompt, Miss};
use crate::config::{HostToolConfig, ProviderKind, RepoConfig};
use crate::db::{ExpectedPrState, PendingDriveAsk, SpawnClaim, Store, StoreAccess};
use crate::flow::{
    decide, effective_in_flight_cap, find_overlap, is_dependency_of_occupied, next_pre_impl_stage, overlap_wait_reason,
    stage_feedback_key, unresolved_blockers, FlowAction, IssueFacts, PreImplStage,
};
use crate::heavy::{
    action_needs_slot, classify_heavy_action, is_fast_path_small_pr, order_heavy_dispatch, DispatchCandidate,
    DispatchClass, HeavyHolder, HeavySlots, HEAVY_WAIT,
};
use crate::host::RepoHost;
use crate::liveness::{watch_lanes, LaneAccounts, Watch};
use crate::model::{
    adopt_pr_option, allocate_fresh_branch, is_forbidden_head_branch, AskRecord, CheckState, HostPr, IssueStage,
    LandHold, LaneInfo, QueueEntry, StageVerdict, UpdateConflict, FLEET_SCOPE, PARK_OPTION, RETRY_IMPL_OPTION,
    RETRY_MERGE_OPTION, START_FRESH_PR_OPTION,
};
use crate::repo_ctx::{host_tools_prompt_section, policy_prompt_section, RepoConventions};
use crate::shed::{close_paused_lane, default_lane_name, lane_mcp_servers, paused_candidate, LaneRunner, SpawnSpec};
use crate::spike::{Fleet, SpikeCtx};
use crate::worktree::{
    branch_facts, ensure_job_worktree, prepare_issue, resolve::Prepared, run_check_command, update_branch,
    update_prepared, BranchFacts, Change, UpdateOutcome,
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
    #[serde(skip)]
    pub(crate) merged: Vec<Merged>,
}

#[derive(Debug, Clone)]
pub(crate) struct Merged {
    pub(crate) issue: u64,
    pub(crate) summary: String,
}

impl DriveReport {
    fn landed(&mut self, issue: u64, summary: String) {
        self.actions.push(summary.clone());
        self.merged.push(Merged { issue, summary });
    }
}

pub trait WorktreeManager: Send + Sync {
    fn prepare(&self, repo_name: &str, cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf>;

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
    fn run_checks(&self, cwd: &Path, check_cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)>;

    fn run_checks_limited(
        &self,
        cwd: &Path,
        check_cmd: &str,
        env: &BTreeMap<String, String>,
        _lease: Option<&std::fs::File>,
        _limit: Option<std::time::Duration>,
    ) -> Result<(bool, String)> {
        self.run_checks(cwd, check_cmd, env)
    }

    fn prepare_job(&self, repo_name: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf>;

    fn branch_facts(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _heads: &[String],
    ) -> Result<HashMap<String, BranchFacts>> {
        Ok(HashMap::new())
    }

    fn heads_merge_cleanly(&self, _repo_name: &str, _earlier: &str, _later: &str) -> bool {
        false
    }

    fn conflicts_with_integration(&self, _repo_name: &str, _cfg: &RepoConfig, _head: &str) -> Result<bool> {
        Ok(false)
    }

    fn changed_lines(&self, _repo_name: &str, _cfg: &RepoConfig, _head: &str) -> Result<Option<usize>> {
        Ok(None)
    }

    fn law_list_change(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _head: &str,
    ) -> Result<Option<crate::ratchet::invariants::LawListChange>> {
        Ok(None)
    }

    fn ratchet_lab(
        &self,
        _cfg: &RepoConfig,
        _cwd: &Path,
        _fixed_bugs: BTreeSet<u64>,
    ) -> Option<Box<dyn crate::ratchet::check::Lab>> {
        None
    }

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

    fn update_prepared(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        issue: u64,
        update: &Prepared<'_>,
    ) -> Result<UpdateOutcome> {
        self.update(repo_name, cfg, issue, update.branch, update.head)
    }

    fn remote_head(&self, _repo_name: &str, _cfg: &RepoConfig, _branch: &str) -> Result<Option<String>> {
        Ok(None)
    }

    fn batch_tree(&self) -> Option<&dyn batch::BatchTree> {
        None
    }

    fn issue_worktree(&self, _repo_name: &str, _cfg: &RepoConfig, _issue: u64) -> Option<PathBuf> {
        None
    }

    fn delete_branch(&self, _repo_name: &str, _cfg: &RepoConfig, _branch: &str) -> Result<()> {
        Ok(())
    }

    fn checked_out_head(&self, _cfg: &RepoConfig, _cwd: &Path) -> Result<Option<String>> {
        Ok(None)
    }

    fn checked_out_branch(&self, _cfg: &RepoConfig, _cwd: &Path) -> Result<Option<String>> {
        Ok(None)
    }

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
        let (paths, _) = prepare_issue(&self.work_dir, repo_name, cfg, issue, branch, |_, change| {
            anyhow::ensure!(change != Change::Repair, "worktree repair requires a live lane check");
            Ok(())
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
        let (paths, saved) = prepare_issue(&self.work_dir, repo_name, cfg, issue, branch, |wt, change| {
            let what = match change {
                Change::Repair => "repair",
                Change::Move => "move",
                Change::Create => "creation",
            };
            for lane in lanes.list_lanes(None)? {
                if lane_blocks_worktree_repair(&lane, repo_name, issue, wt) {
                    anyhow::bail!("worktree {what} deferred while {} is active", lane.name);
                }
            }
            Ok(())
        })?;
        Ok((paths.worktree, saved))
    }

    fn batch_tree(&self) -> Option<&dyn batch::BatchTree> {
        Some(self)
    }

    fn issue_worktree(&self, repo_name: &str, _cfg: &RepoConfig, issue: u64) -> Option<PathBuf> {
        Some(self.work_dir.join(repo_name).join(format!("issue-{issue}")))
    }

    fn run_checks(&self, cwd: &Path, check_cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        run_check_command(cwd, check_cmd, env)
    }

    fn run_checks_limited(
        &self,
        cwd: &Path,
        check_cmd: &str,
        env: &BTreeMap<String, String>,
        lease: Option<&std::fs::File>,
        limit: Option<std::time::Duration>,
    ) -> Result<(bool, String)> {
        crate::worktree::run_check_command_leased(cwd, check_cmd, env, lease, limit)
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

    fn conflicts_with_integration(&self, repo_name: &str, cfg: &RepoConfig, head: &str) -> Result<bool> {
        crate::worktree::conflicts_with_integration(&self.work_dir, repo_name, cfg, head)
    }

    fn changed_lines(&self, repo_name: &str, cfg: &RepoConfig, head: &str) -> Result<Option<usize>> {
        crate::worktree::changed_lines(&self.work_dir, repo_name, cfg, head).map(Some)
    }

    fn law_list_change(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        head: &str,
    ) -> Result<Option<crate::ratchet::invariants::LawListChange>> {
        crate::worktree::law_list_change(&self.work_dir, repo_name, cfg, head)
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
        update: &Prepared<'_>,
    ) -> Result<UpdateOutcome> {
        update_prepared(cfg, update)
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

/// Strictly match an OPEN same-repo PR to an issue: 1.
#[must_use]
pub fn match_pr_for_issue(issue: u64, integration: &str, prs: &[HostPr]) -> Option<HostPr> {
    find_pr_for_issue(issue, prs, |p| {
        p.state.eq_ignore_ascii_case("open") && p.same_repo && !is_forbidden_head_branch(&p.head_branch, integration)
    })
}

#[must_use]
pub(crate) fn linked_pr(issue: u64, prs: &[HostPr], wanted: impl Fn(&HostPr) -> bool) -> Option<HostPr> {
    find_pr_for_issue(issue, prs, &wanted)
        .or_else(|| prs.iter().find(|p| wanted(p) && pr_links_issue(p, issue)).cloned())
}

pub(crate) fn unrecorded_pr(entry: &QueueEntry, prs: &[HostPr]) -> Option<HostPr> {
    let wanted = |p: &HostPr| {
        p.state.eq_ignore_ascii_case("open")
            && p.same_repo
            && !is_forbidden_head_branch(&p.head_branch, "")
            && !entry.workflow.declined_prs.contains(&p.number)
    };
    let own = default_impl_branch(entry);
    prs.iter()
        .find(|p| wanted(p) && p.head_branch == own)
        .cloned()
        .or_else(|| linked_pr(entry.issue, prs, wanted))
}

fn find_pr_for_issue(issue: u64, prs: &[HostPr], wanted: impl Fn(&HostPr) -> bool) -> Option<HostPr> {
    let found: Vec<&HostPr> = prs.iter().filter(|p| wanted(p)).collect();

    if let Some(pr) = found.iter().find(|p| p.issue == Some(issue)) {
        return Some((*pr).clone());
    }

    let unowned: Vec<&HostPr> = found.into_iter().filter(|p| p.issue.is_none()).collect();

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

pub(crate) const CLOSING_KEYWORDS: [&str; 9] = [
    "closes", "closed", "close", "fixes", "fixed", "fix", "resolves", "resolved", "resolve",
];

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

#[must_use]
pub(crate) fn pr_linked_issue(pr: &HostPr) -> Option<u64> {
    pr.issue.or_else(|| closing_issues(&pr.body).into_iter().next())
}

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
    }) || crate::bundle::building(issue, pr, entries).is_some()
}

fn is_own_impl_branch(entry: &QueueEntry, pr: &HostPr) -> bool {
    pr.head_branch == default_impl_branch(entry)
}

fn is_pr_eligible_for_entry_trusted(
    entry: &QueueEntry,
    cfg: &RepoConfig,
    pr: &HostPr,
    entries: &[QueueEntry],
    extra_trusted: &[String],
) -> bool {
    let explicitly_tracked = entry.pr_number == Some(pr.number);
    pr.state.eq_ignore_ascii_case("open")
        && pr.same_repo
        && pr.base_branch == cfg.integration
        && !is_forbidden_head_branch(&pr.head_branch, &cfg.integration)
        && !pr.head_branch.starts_with(crate::spike::SPIKE_BRANCH_PREFIX)
        && !batch::is_batch_leftover(pr)
        && crate::trust::is_pr_author_trusted(
            cfg,
            pr,
            explicitly_tracked || is_own_impl_branch(entry, pr),
            extra_trusted,
        )
        && (is_own_impl_branch(entry, pr) || is_auto_adopt_eligible(pr, cfg))
        && !entry.workflow.declined_prs.contains(&pr.number)
        && !is_pr_tracked_by_other(entry.issue, pr, entries)
}

fn auto_adopt_candidates_trusted<'a>(
    entry: &QueueEntry,
    cfg: &RepoConfig,
    prs: &'a [HostPr],
    entries: &[QueueEntry],
    extra_trusted: &[String],
) -> Vec<&'a HostPr> {
    let mut out: Vec<&HostPr> = prs
        .iter()
        .filter(|pr| {
            is_pr_eligible_for_entry_trusted(entry, cfg, pr, entries, extra_trusted) && pr_links_issue(pr, entry.issue)
        })
        .collect();
    out.sort_by_key(|pr| pr.number);
    out
}

fn match_eligible_pr_for_entry(
    entry: &QueueEntry,
    cfg: &RepoConfig,
    prs: &[HostPr],
    entries: &[QueueEntry],
    extra_trusted: &[String],
) -> Option<HostPr> {
    let eligible: Vec<HostPr> = prs
        .iter()
        .filter(|pr| is_pr_eligible_for_entry_trusted(entry, cfg, pr, entries, extra_trusted))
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
    match_pr_for_issue(entry.issue, &cfg.integration, &eligible)
}

fn sync_snapshot_entry(snapshot_entries: &mut [QueueEntry], updated: &QueueEntry) {
    if let Some(slot) = snapshot_entries.iter_mut().find(|e| e.issue == updated.issue) {
        let bundle = slot.bundle.take();
        *slot = updated.clone();
        slot.bundle = bundle;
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

const STAGE_NOTES_MAX_CHARS: usize = 12_000;

pub(crate) const ARCHITECT_NOT_FIXED_NOTE: &str = "architect_not_fixed";

pub(crate) const LAST_FAILURE_NOTE: &str = "last_failure";

pub(crate) const LAST_FAILURE_HEAD_NOTE: &str = "last_failure_head";

const FINDINGS_MAX_CHARS: usize = 3000;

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

pub(crate) struct LaneCtx<'a> {
    pub(crate) repo_name: &'a str,
    pub(crate) cfg: &'a RepoConfig,
    pub(crate) lanes: &'a dyn LaneRunner,
    host_tools: &'a [HostToolConfig],
    policy_file: Option<&'a Path>,
    pub(crate) store: StoreAccess<'a>,
    accounts: LaneAccounts<'a>,
    slots: Option<std::sync::Arc<crate::service::ci::Slot>>,
    cloud: bool,
    trusted_authors: &'a [String],
}

pub(crate) struct SpawnRequest<'a> {
    pub(crate) expected_stage: IssueStage,
    pub(crate) target_stage: IssueStage,
    pub(crate) expected_pr: ExpectedPrState,
    pub(crate) role: &'a str,
    pub(crate) cwd: PathBuf,
    pub(crate) prompt: String,
    pub(crate) cloud_prompt: Option<CloudPrompt<'a>>,
    pub(crate) reviewer: bool,
    pub(crate) actor: &'a str,
}

struct Started {
    lane: String,
    cloud: bool,
    stayed: Option<String>,
}

enum Start {
    Lane(Started),
    Held { lane: String, reason: String, miss: Miss },
}

fn mark_cloud(mut data: serde_json::Value, cloud: bool) -> serde_json::Value {
    if let Some(fields) = data.as_object_mut().filter(|_| cloud) {
        fields.insert("cloud".into(), json!(true));
    }
    data
}

fn agent_choice(cfg: &RepoConfig, reviewer: bool) -> (String, Option<String>, Option<String>) {
    if reviewer {
        (
            cfg.review_agent.clone().unwrap_or_else(|| cfg.agent.clone()),
            cfg.review_model.clone().or_else(|| cfg.model.clone()),
            cfg.review_effort.clone().or_else(|| cfg.effort.clone()),
        )
    } else {
        (cfg.agent.clone(), cfg.model.clone(), cfg.effort.clone())
    }
}

impl LaneCtx<'_> {
    fn closing<'b>(&'b self, actor: &'b str) -> cloud::close::Closing<'b> {
        cloud::close::Closing {
            repo_name: self.repo_name,
            cfg: self.cfg,
            store: self.store,
            lanes: self.lanes,
            actor,
        }
    }

    fn stopping(&self) -> bool {
        self.slots.as_ref().is_some_and(|slots| slots.stopping())
    }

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

    fn conventions_with(&self, host_tools: &str, cwd: &Path) -> String {
        format!(
            "{}{host_tools}{}",
            RepoConventions::load(cwd).prompt_section(),
            policy_prompt_section(self.policy_file),
        )
    }

    pub(crate) fn conventions(&self, role: &str, cwd: &Path) -> String {
        let tools = host_tools_prompt_section(self.host_tools, self.repo_name, role, &self.cfg.host_tools_skip, cwd);
        self.conventions_with(&tools, cwd)
    }

    fn goes_to_cloud(&self, entry: &QueueEntry, last_miss: Option<Miss>) -> bool {
        self.cloud && !last_miss.is_some_and(Miss::ends_tries) && cloud::fits("impl", self.cfg, entry)
    }

    fn expect_late_lane(&self, entry: &mut QueueEntry) -> Result<()> {
        entry.workflow.cloud_late = true;
        self.store
            .with(|s| s.queue_expect_late_cloud_lane(self.repo_name, entry.issue))
    }

    fn lost_name_to_late_lane(&self, entry: &QueueEntry, role: &str) -> bool {
        let name = default_lane_name(self.repo_name, entry.issue, role);
        entry.workflow.cloud_late
            && cloud::close::has_cloud_lane(self.lanes, self.repo_name, &name).is_ok_and(|late| late)
    }

    fn spawn(
        &self,
        entry: &mut QueueEntry,
        role: &str,
        cwd: PathBuf,
        prompt: String,
        cloud_prompt: Option<CloudPrompt<'_>>,
        reviewer: bool,
    ) -> Result<Start> {
        let cfg = self.cfg;
        let issue = entry.issue;
        let (agent, model, effort) = agent_choice(cfg, reviewer);
        let name = default_lane_name(self.repo_name, issue, role);
        let mcp_servers = lane_mcp_servers(&cwd, &cfg.mcp)?;
        let account = self.accounts.for_spawn(self.store, &agent, cfg.account.as_deref())?;
        let mut env = cfg.agent_env(role, Some(issue))?;
        if role == "verify" {
            crate::har::clear_har_files(&cwd);
            env.insert(
                crate::har::HAR_DIR_ENV.to_string(),
                crate::har::resolve_verify_har_dir(&cwd).display().to_string(),
            );
        }
        let spec = SpawnSpec {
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
        };
        let mut stayed = None;
        if let Some(there) = cloud_prompt {
            let may_fall_back = there.may_fall_back;
            let Some((miss, reason)) = there.start(self.lanes, cfg, &spec) else {
                return Ok(Start::Lane(Started {
                    lane: name,
                    cloud: true,
                    stayed,
                }));
            };
            if miss == Miss::NotStarted {
                self.expect_late_lane(entry)?;
            }
            if !may_fall_back {
                let lane = name;
                return Ok(Start::Held { lane, reason, miss });
            }
            stayed = Some(reason);
        }
        self.lanes.spawn_lane(&spec)?;
        Ok(Start::Lane(Started {
            lane: name,
            cloud: false,
            stayed,
        }))
    }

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
        let stages = (req.target_stage, req.expected_stage);
        let started = self.spawn(entry, req.role, req.cwd, req.prompt, req.cloud_prompt, req.reviewer);
        let (lane_name, cloud, stayed) = match started {
            Ok(Start::Lane(started)) => (started.lane, started.cloud, started.stayed),
            Ok(Start::Held { lane, reason, miss }) => {
                if miss == Miss::NoFreeVm {
                    self.release(entry.issue, stages, &claim)?;
                } else {
                    self.hold_fallback(entry, stages, &lane, &reason, req.actor)?;
                }
                return Ok(None);
            }
            Err(err) => {
                let released = self.release(entry.issue, stages, &claim);
                if self.lost_name_to_late_lane(entry, req.role) {
                    return released.map(|()| None);
                }
                return Err(err);
            }
        };
        entry.stage = req.target_stage;
        entry.lane = Some(lane_name.clone());
        entry.workflow.lane_started(cloud);
        entry.updated_at = Store::now_ts();
        prepare_commit(entry);
        let ev = make_event(&lane_name).map(|(kind, data)| (kind, mark_cloud(data, cloud)));
        let commit_res = self.store.with(|s| {
            let ev_ref = ev.as_ref().map(|(k, v)| (k.as_str(), v));
            s.queue_commit_spawn(entry, &req.expected_pr, ev_ref, req.actor)
        });
        if !matches!(commit_res, Ok(true)) {
            drop(self.lanes.close_lane(&lane_name));
            if let Some(cwd) = cwd_for_cleanup {
                crate::har::clear_har_files(&cwd);
            }
        }
        if !commit_res? {
            return Ok(None);
        }
        self.record_fallback(entry.issue, &lane_name, stayed, req.actor)?;
        Ok(Some(lane_name))
    }

    fn release(&self, issue: u64, (claimed, back_to): (IssueStage, IssueStage), claim: &SpawnClaim) -> Result<()> {
        let waiting = claim.prev_waiting.as_deref();
        self.store
            .with(|s| s.queue_release_spawn(self.repo_name, issue, claimed, back_to, waiting))
    }

    fn hold_fallback(
        &self,
        entry: &mut QueueEntry,
        (claimed, back_to): (IssueStage, IssueStage),
        lane: &str,
        reason: &str,
        actor: &str,
    ) -> Result<()> {
        let data = json!({"lane": lane, "reason": reason, "waiting": HEAVY_WAIT});
        self.store
            .with(|s| s.queue_hold_cloud_fallback(entry, claimed, back_to, HEAVY_WAIT, &data, actor))
    }

    fn wait_for_vm(
        &self,
        entry: &mut QueueEntry,
        stage: IssueStage,
        expected_pr: &ExpectedPrState,
        bypasses: u32,
    ) -> Result<Option<String>> {
        let known = entry.waiting.as_deref() == Some(cloud::FULL_WAIT);
        if known && entry.workflow.heavy_bypasses == bypasses {
            return Ok(None);
        }
        entry.waiting = Some(cloud::FULL_WAIT.into());
        entry.updated_at = Store::now_ts();
        self.store
            .with(|s| s.queue_save_drive_wait(entry, stage, expected_pr, false, false))?;
        Ok((!known).then(|| format!("waiting for a cloud VM or a build slot here: {}", cloud::FULL_WAIT)))
    }

    fn record_fallback(&self, issue: u64, lane: &str, stayed: Option<String>, actor: &str) -> Result<()> {
        let Some(reason) = stayed else { return Ok(()) };
        let data = json!({"lane": lane, "reason": reason});
        self.store
            .with(|s| s.append_event(self.repo_name, Some(issue), "cloud-fallback", actor, &data))?;
        Ok(())
    }
}

fn anvil_prs_url(cfg: &RepoConfig) -> String {
    let base = cfg
        .api_url
        .as_deref()
        .unwrap_or("http://127.0.0.1:7781")
        .trim_end_matches('/');
    let repo = cfg.slug.rsplit('/').next().unwrap_or(&cfg.slug);
    format!("{base}/api/v1/repos/{repo}/prs")
}

pub(crate) fn anvil_pr_howto(cfg: &RepoConfig, branch: &str, title: &str, issue: u64) -> String {
    let api = anvil_prs_url(cfg);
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
        "When finished, run tests, commit and `git push -u origin {branch}`, then open the PR on Anvil with `anvil prs create` (head `{branch}`, base `{}`, `--issue {issue}`) or its API:\n`curl -sS -X POST {api} -H 'Content-Type: application/json' -d '{body}'`\nKeep `\"issue\": {issue}` so Anvil links the PR to the issue. Exit cleanly once the PR is created.",
        cfg.integration
    )
}

fn impl_pr_howto(cfg: &RepoConfig, cwd: &Path, branch: &str, title: &str, issue: u64) -> String {
    if let Some(howto) = body_gate::impl_howto(cfg, cwd, branch, title, issue) {
        howto
    } else if cfg.drover_pushes() {
        format!(
            "When finished, run tests and commit your changes on `{branch}`. \
             Do NOT run `git push` or open a PR yourself: Drover will leak-scan your commits, push `{branch}`, and open the PR targeting `{}` referencing `Fixes #{issue}`.",
            cfg.integration
        )
    } else if cfg.provider == ProviderKind::Anvil {
        anvil_pr_howto(cfg, branch, title, issue)
    } else {
        format!(
            "When finished, run tests, push `{branch}`, and open a pull request targeting `{}` referencing `Fixes #{issue}`.",
            cfg.integration
        )
    }
}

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

const FINISH_TURN: &str =
    "Before ending your turn, wait for every check in the foreground and push. If a check outlasts one \
     command's time limit, poll it until it finishes. Never end the turn to wait for a background task: Drover treats \
     an ended turn as finished work and may close the lane before you push.";

const FINISH_TURN_NO_PUSH: &str =
    "Before ending your turn, wait for every check in the foreground and commit on your branch. If a check outlasts one \
     command's time limit, poll it until it finishes. Never end the turn to wait for a background task: Drover treats \
     an ended turn as finished work and may close the lane before you finish committing.";

fn finish_turn(cfg: &RepoConfig) -> &'static str {
    if cfg.drover_pushes() {
        FINISH_TURN_NO_PUSH
    } else {
        FINISH_TURN
    }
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

fn tail_chars(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    let skip = trimmed.chars().count().saturating_sub(max);
    trimmed.chars().skip(skip).collect()
}

pub(crate) const LAND_HOLD_WAIT: &str = "landing paused";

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

pub(crate) fn owner_notes_section(entry: &QueueEntry) -> String {
    entry
        .workflow
        .notes
        .get(crate::amend::OWNER_NOTES_KEY)
        .map(|n| n.trim())
        .filter(|n| !n.is_empty())
        .map_or_default(|n| format!("\n## Owner amendments (these override the issue text)\n{n}\n"))
}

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

fn attach_issue_labels(host: &dyn RepoHost, issue: u64, data: &mut serde_json::Value) {
    if let Ok(hi) = host.get_issue(issue) {
        if !hi.labels.is_empty() {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("labels".into(), json!(hi.labels));
            }
        }
    }
}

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
    if entry.has_claim() {
        let ended = json!({"lane": lane_name, "stage": stage, "note": why, "claimed_by": entry.claimed_by});
        let ended = ("lane-ended", ended);
        store.with(|s| s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[ended], actor))?;
        return Ok(());
    }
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
        images: &[],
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

const APPROVAL_SUMMARY_MAX_CHARS: usize = 2_000;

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

pub(crate) const IMPL_FAST_EXIT_SECS: i64 = 120;

pub(crate) const IMPL_RETRY_BACKOFF_SECS: [i64; 4] = [30, 60, 120, 300];

#[must_use]
pub(crate) fn impl_retry_backoff_secs(attempts: u32, elapsed_secs: Option<i64>) -> Option<i64> {
    if attempts == 0 || elapsed_secs.is_some_and(|e| e >= IMPL_FAST_EXIT_SECS) {
        return None;
    }
    let last = IMPL_RETRY_BACKOFF_SECS.len().saturating_sub(1);
    let idx = usize::try_from(attempts.saturating_sub(1)).unwrap_or(last).min(last);
    IMPL_RETRY_BACKOFF_SECS.get(idx).copied()
}

#[must_use]
fn impl_terminal_ts(lane: &LaneInfo) -> Option<i64> {
    match lane.state.as_str() {
        "done" => lane.since,
        "exited" | "gone" if lane.exit.is_some() => lane.since,
        _ => None,
    }
}

struct PrSnapshot<'a> {
    host: &'a dyn RepoHost,
    cfg: &'a RepoConfig,
    trusted_authors: &'a [String],
    prs: Vec<HostPr>,
    failed_lookups: HashMap<u64, String>,
    refreshed_after_lanes: bool,
    pushed: Vec<(u64, String)>,
}

impl PrSnapshot<'_> {
    fn reread_pushed(&mut self) {
        for (number, head) in std::mem::take(&mut self.pushed) {
            self.prs.retain(|p| p.number != number);
            self.failed_lookups.remove(&number);
            let Ok(pr) = self.lookup_tracked_pr(number) else {
                continue;
            };
            if pr.head_sha != head {
                self.prs.retain(|p| p.number != number);
                let shown = format!("the host still shows {} and not the pushed {head}", pr.head_sha);
                self.failed_lookups.insert(number, shown);
                self.pushed.push((number, head));
            }
        }
    }

    fn refresh(&mut self) -> Result<()> {
        self.prs = self.host.list_open_prs()?;
        self.failed_lookups.clear();
        self.refreshed_after_lanes = true;
        self.reread_pushed();
        Ok(())
    }

    fn lookup_tracked_pr(&mut self, pr_number: u64) -> std::result::Result<HostPr, String> {
        if let Some(pr) = self.prs.iter().find(|p| p.number == pr_number) {
            return Ok(pr.clone());
        }
        if let Some(err) = self.failed_lookups.get(&pr_number) {
            return Err(err.clone());
        }
        let found = self.host.get_pr(pr_number).and_then(|pr| {
            if pr.number == pr_number {
                Ok(pr)
            } else {
                Err(anyhow::anyhow!("host answered with PR #{}", pr.number))
            }
        });
        match found {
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

    fn publish_body(
        &mut self,
        ctx: &LaneCtx<'_>,
        cwd: &Path,
        entry: &QueueEntry,
        pr: &mut HostPr,
        actor: &str,
        report: &mut DriveReport,
    ) -> (pr_body::Sync, Vec<String>) {
        let mut warnings = Vec::new();
        let failed = entry.workflow.failed_input.as_ref();
        let retry = body_gate::Gate::find(ctx.cfg, cwd).is_some();
        let (sync, refused) = pr_body::sync_for_check(ctx.cfg, self.host, cwd, pr, failed, retry, &mut warnings);
        pr_body::record(ctx.store, ctx.repo_name, entry.issue, actor, &sync, pr.number, report);
        pr_body::report_warnings(ctx.repo_name, entry.issue, warnings, report);
        pr.body = sync.body(&pr.body).to_string();
        for cached in self.prs.iter_mut().filter(|p| p.number == pr.number) {
            cached.body.clone_from(&pr.body);
        }
        (sync, refused)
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
        Ok(match_eligible_pr_for_entry(entry, self.cfg, &self.prs, entries, self.trusted_authors).is_some())
    }

    fn has_open_pr_for_impl_harvest(&mut self, entry: &QueueEntry, entries: &[QueueEntry]) -> Result<bool> {
        if self.has_open_pr(entry, entries)? {
            return Ok(true);
        }
        if entry.stage == IssueStage::Impl && !self.refreshed_after_lanes {
            self.refresh()?;
            return self.has_open_pr(entry, entries);
        }
        Ok(false)
    }
}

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
            cloud::close::forget_left(entry);
        }
        (None, None)
    };
    let pending = prompt.as_deref().map(|question| PendingDriveAsk::Standard {
        kind: "owner",
        question,
        options: &options,
        images: &[],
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
    if entry.stage == IssueStage::Verify || lane_name.ends_with("-verify") {
        if let Some(cwd) = worktrees.issue_worktree(repo_name, cfg, entry.issue) {
            harvest_verify_hars(repo_name, cfg, store, host, &cwd, actor, report, opened_asks);
        }
    }
    entry.lane = None;
    entry.updated_at = Store::now_ts();
    if entry.stage == IssueStage::Impl || entry.stage == IssueStage::Fix {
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

#[allow(
    clippy::too_many_arguments,
    reason = "drive-loop helper threads the store, host and report it updates"
)]
pub(crate) fn follow_through_merge(
    repo_name: &str,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    entry: &mut QueueEntry,
    pr_number: u64,
    actor: &str,
    report: &mut DriveReport,
) -> Result<()> {
    crate::bundle::on_merged(repo_name, store, host, entry.issue, pr_number, actor, report)?;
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

pub(crate) fn mirror_targets(cfg: &RepoConfig) -> Vec<(&str, &str, bool)> {
    if cfg.batch_mirrors || cfg.provider != ProviderKind::Anvil {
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

fn open_pr_facts(
    repo_name: &str,
    cfg: &RepoConfig,
    entries: &[QueueEntry],
    all_prs: &[HostPr],
    extra_trusted: &[String],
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
                .or_else(|| match_eligible_pr_for_entry(e, cfg, all_prs, entries, extra_trusted))?;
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
    heavy: Option<&mut HeavySlots>,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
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
        Ok(Some(UpdateOutcome::NoCapacity)) => {
            return hold_update(store, entry, expected_pr, crate::heavy::commands::WAIT);
        }
        Err(err) if err.is::<crate::process::Stopped>() => {
            return hold_update(store, entry, expected_pr, "update stopped with drover, starting over");
        }
        Ok(Some(outcome)) => Ok(outcome),
        Err(err) => Err(err),
    };
    if update.as_ref().is_ok_and(UpdateOutcome::ran_resolve_cmd) {
        heavy.map(HeavySlots::record_check_run);
    }
    let question = update
        .as_ref()
        .err()
        .and_then(|err| repair::owner_question(ctx, worktrees, entry, pr_number, err));
    let (kind, note) = update_result(entry, &base, pr_number, &head_sha, update);
    let recorded =
        kind == "update-failed" && store.with(|s| s.update_failure_recorded(repo_name, entry.issue, &note))?;
    if !recorded {
        entry.updated_at = Store::now_ts();
    }
    if let Some(question) = question {
        let events = if recorded { Vec::new() } else { vec![(kind, note)] };
        ask_about_merge(ctx, actor, entry, expected_pr, &question, &events, report, opened_asks)?;
        return Ok(());
    }
    let saved = store.with(|s| {
        if s.queue_save_drive_expected(entry, expected_pr)? {
            if !recorded {
                s.append_event(repo_name, Some(entry.issue), kind, actor, &note)?;
            }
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

#[allow(
    clippy::too_many_arguments,
    reason = "ask helper threads lane context, actor, entry, expected PR, question, events, report and opened asks"
)]
fn ask_about_merge(
    ctx: &LaneCtx,
    actor: &str,
    entry: &mut QueueEntry,
    expected_pr: &ExpectedPrState,
    question: &str,
    events: &[(&str, serde_json::Value)],
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let options = [RETRY_MERGE_OPTION.into(), PARK_OPTION.into()];
    let pending = PendingDriveAsk::Standard {
        kind: "escalate",
        question,
        options: &options,
        images: &[],
        waiting: None,
    };
    let opened = ctx
        .store
        .with(|s| s.queue_save_drive_with_ask_expected(entry, expected_pr, Some(pending), None, events, actor))?;
    if let Some((ask, created)) = opened {
        report.actions.push(format!(
            "{}#{}: escalated ask {} for an interrupted merge",
            ctx.repo_name, entry.issue, ask.id
        ));
        if created {
            opened_asks.push(ask);
        }
    }
    Ok(())
}

fn hold_update(
    store: StoreAccess<'_>,
    entry: &mut QueueEntry,
    expected_pr: &ExpectedPrState,
    waiting: &str,
) -> Result<()> {
    entry.waiting = Some(waiting.into());
    entry.updated_at = Store::now_ts();
    store.with(|s| s.queue_save_drive_expected(entry, expected_pr))?;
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
        Ok(UpdateOutcome::Updated { head, files, rebuilt }) => {
            entry.workflow.update_conflict = None;
            entry.workflow.verify = None;
            entry.workflow.heavy_bypasses = 0;
            stuck_merge::refreshed(entry, head_sha, &head);
            entry.stage = IssueStage::Checking;
            entry.head_sha = Some(head.clone());
            entry.last_verdict = None;
            entry.waiting = None;
            let mut note = json!({"pr": pr_number, "from": head_sha, "to": head, "files": files});
            if let Some(fields) = note.as_object_mut().filter(|_| !rebuilt.is_empty()) {
                fields.insert("rebuilt".into(), json!(rebuilt));
            }
            ("pure-update", note)
        }
        Ok(UpdateOutcome::NoCapacity) => ("update-noop", json!({"pr": pr_number, "head_sha": head_sha})),
        Ok(UpdateOutcome::UpToDate) => {
            stuck_merge::refreshed(entry, head_sha, head_sha);
            ("update-noop", json!({"pr": pr_number, "head_sha": head_sha}))
        }
        Ok(UpdateOutcome::Conflict { files, refused }) => {
            entry.waiting = Some(format!("merging {base} conflicts in {}", files.join(", ")));
            entry.workflow.merge_retry = None;
            entry.workflow.update_conflict = Some(UpdateConflict {
                head: head_sha.to_string(),
                files: files.clone(),
                extra: Vec::new(),
            });
            let mut note = json!({"pr": pr_number, "head_sha": head_sha, "files": files});
            if let (Some(fields), Some(why)) = (note.as_object_mut(), refused) {
                fields.insert("resolve_error".into(), json!(why));
            }
            ("update-conflict", note)
        }
        Err(err) => {
            entry.waiting = Some(format!("update with {base} failed: {err}"));
            stuck_merge::refresh_failed(entry, head_sha, &err.to_string());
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
        images: &[],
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
    let candidates = auto_adopt_candidates_trusted(entry, ctx.cfg, prs, snapshot_entries, ctx.trusted_authors);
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
        let fallback = match_default_branch_pr(
            entry,
            ctx.cfg,
            prs,
            snapshot_entries,
            &expected_branch,
            ctx.trusted_authors,
        );
        return Ok(fallback.map_or(FirstImplAdoption::None, |p| FirstImplAdoption::Matched(Box::new(p))));
    }
    Ok(FirstImplAdoption::None)
}

fn is_first_impl_candidate(entry: &QueueEntry) -> bool {
    entry.workflow.spike.is_none()
        && !entry.has_claim()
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
    extra_trusted: &[String],
) -> Option<HostPr> {
    prs.iter()
        .find(|p| {
            is_pr_eligible_for_entry_trusted(entry, cfg, p, snapshot_entries, extra_trusted)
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

fn harvest_tail_lines(stage: IssueStage, cloud: bool) -> usize {
    match stage {
        _ if cloud => 400,
        IssueStage::Design | IssueStage::Architect => 400,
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
    if !entry.stage.is_terminal()
        && entry.stage != IssueStage::Parked
        && !entry.has_claim()
        && !asked.contains(&entry.issue)
    {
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
        || fresh.workflow.still_holds().is_some()
        || !crate::flow::unresolved_blockers(fresh, done_issues).is_empty()
}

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
    trusted_authors: &'a [String],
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
    extra_trusted: &[String],
) -> Option<HostPr> {
    if entry.workflow.spike.is_some() {
        return None;
    }
    if let Some(n) = entry.pr_number {
        return prs.iter().find(|p| p.number == n).cloned();
    }
    if is_first_impl_candidate(entry) {
        let expected_branch = default_impl_branch(entry);
        let candidates = auto_adopt_candidates_trusted(entry, cfg, prs, snapshot_entries, extra_trusted);
        if candidates.len() == 1 && candidates.first().is_some_and(|c| c.head_branch == expected_branch) {
            return candidates.first().copied().cloned();
        }
        if candidates.is_empty() {
            return match_default_branch_pr(entry, cfg, prs, snapshot_entries, &expected_branch, extra_trusted);
        }
        return None;
    }
    match_eligible_pr_for_entry(entry, cfg, prs, snapshot_entries, extra_trusted)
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
    let hold_wait = entry.stage == IssueStage::Parked || open_ask || entry.is_claimed_at(plan.now);
    let lane_live = is_lane_live_for_entry(entry, plan.lanes_known, plan.lane_by_name);
    if hold_wait || lane_live || !unresolved_blockers(entry, plan.done_issues).is_empty() {
        return DispatchClass::NonHeavy;
    }
    let matched_pr = planned_matched_pr(entry, plan.cfg, plan.prs, plan.snapshot_entries, plan.trusted_authors);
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
        review_first: plan.cfg.batch_limit().is_some(),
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
    let mut turn = DriveTurn::default();
    for _ in 0..2 {
        let done = drive_repo_with_context(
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
            &mut turn,
            None,
            &mut || None,
            &mut opened_asks,
            None,
            Fleet::default(),
        )?;
        if let Some(report) = done {
            return Ok(report);
        }
    }
    anyhow::bail!("single-repo drive yielded without a fleet budget")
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
        } else if !tracked.contains(name) {
            let closed = match close_paused_lane(lanes, repo, lane) {
                Err(_) if lane.cloud => None,
                closed => closed?,
            };
            let Some(closed) = closed else { continue };
            let left = closed.note.map(|n| cfg.scrub(&n));
            store.with(|s| {
                s.lane_watch_forget(name)?;
                if let Some(left) = left.as_deref().filter(|_| closed.partial) {
                    s.queue_remember_cloud_left(repo, lane.issue, left)?;
                }
                s.append_event(
                    repo,
                    lane.issue,
                    "lane-ended",
                    actor,
                    &json!({"lane": name, "state": lane.state, "reason": "paused", "left_behind": left}),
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

#[derive(Default)]
pub(crate) struct DriveTurn {
    pub(crate) background: bool,
    pub(crate) checking: Vec<checks::Reservation>,
    pub(crate) offers: Offers,
    pub(crate) slots: Option<std::sync::Arc<crate::service::ci::Slot>>,
    pub(crate) cloud: bool,
    cloud_miss: Option<Miss>,
    pub(crate) retry_cursor: Option<u64>,
    pub(crate) request: Option<checks::Work>,
    batching: bool,
    batch_tried: bool,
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

struct PendingDrive {
    remaining: VecDeque<u64>,
    prs: Vec<HostPr>,
    failed_lookups: HashMap<u64, String>,
    pushed: Vec<(u64, String)>,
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
    fleet: Fleet<'_>,
) -> Result<Option<DriveReport>> {
    let trusted_authors = store.with(|s| s.list_trusted_authors(repo_name)).unwrap_or_default();
    let ctx = LaneCtx {
        repo_name,
        cfg,
        lanes,
        host_tools,
        policy_file,
        store,
        accounts,
        slots: turn.slots.clone(),
        cloud: turn.cloud,
        trusted_authors: &trusted_authors,
    };
    let verify_enabled = cfg.role_enabled("verify");
    let pre_impl_enabled = PreImplStage::ALL
        .iter()
        .any(|s| cfg.roles.iter().any(|r| r.eq_ignore_ascii_case(s.as_str())));

    let spike_ctx = SpikeCtx {
        lane: &ctx,
        host,
        worktrees,
        actor,
        fleet,
    };

    let early = body_gate::Early {
        ctx: &ctx,
        worktrees,
        actor,
    };

    let batch_ctx = batch::BatchCtx {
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

        if !cfg.paused {
            turn.batching = batch_ctx.advance(&turn.checking, &mut report)? || cfg.batch_limit().is_some();
            crate::bundle::settle(repo_name, store, host, actor, &mut report)?;
        }
        let mut entries = store.with(|s| {
            let mut listed = s.queue_list_drive_candidates(repo_name, crate::rethink::FOLLOW_THROUGH_PENDING)?;
            s.show_bundles(Some(repo_name), &mut listed)?;
            Ok(listed)
        })?;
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
            trusted_authors: &trusted_authors,
            prs: initial_prs,
            failed_lookups: HashMap::new(),
            refreshed_after_lanes: false,
            pushed: Vec::new(),
        };
        let mut lane_by_name: HashMap<String, LaneInfo> = HashMap::new();
        for l in &live_lanes {
            lane_by_name.insert(l.name.clone(), l.clone());
        }
        ctx.closing(actor)
            .sweep_late(&entries, &mut lane_by_name, &mut report)?;
        if cfg.paused {
            paused_entries(repo_name, cfg, lanes, &live_lanes, &mut entries, store, actor)?;
            if entries.is_empty() {
                return Ok(Some(report));
            }
            if entries
                .iter()
                .any(|e| matches!(e.stage, IssueStage::Impl | IssueStage::Fix))
            {
                pr_snapshot.refresh()?;
            }
        }

        let harvest_entries = entries.clone();
        let mut asked_lanes = Vec::new();
        let mut unclosed_lanes = Vec::new();
        let closing = ctx.closing(actor);
        for entry in &mut entries {
            let Some(lane_name) = entry.lane.clone() else {
                continue;
            };
            let Some(lane) = lane_by_name.get(&lane_name) else {
                if lanes_known && closing.settle_missing(entry, &lane_name, &mut report, opened_asks)? {
                    continue;
                }
                if lanes_known && !ctx.end_claimed_lane(entry, &lane_name, actor, &mut report)? {
                    let push = lane_push::LanePush { ctx: &ctx, host, actor };
                    if push.harvest_missing(entry, &lane_name, worktrees, &mut pr_snapshot, &mut report, opened_asks)? {
                        continue;
                    }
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
            if early.keeps_lane(entry, lane, &mut pr_snapshot, &harvest_entries, &mut report)? {
                asked_lanes.push(lane_name);
                continue;
            }
            let mut found = None;
            let read = if entry.workflow.spike.is_some() {
                crate::spike::read_findings(lanes, &lane_name, cfg).map(|f| found.insert(f).tail.clone())
            } else {
                lanes
                    .read_lane(&lane_name, harvest_tail_lines(entry.stage, lane.cloud))
                    .map(|out| cfg.scrub(&out))
            };
            let text = read.as_deref().ok();
            let cloud_body = lane
                .cloud
                .then(|| cloud::read_pr_body(lanes, &lane_name, cfg, text))
                .flatten();
            let images = if matches!(entry.stage, IssueStage::Design | IssueStage::Architect) {
                ask_images::list(Path::new(&lane.cwd), DESIGN_IMAGES_DIR)
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect()
            } else {
                Vec::new()
            };
            if entry.stage == IssueStage::Impl {
                pr_snapshot.has_open_pr_for_impl_harvest(entry, &harvest_entries)?;
            }
            let keeps_unread = cfg.paused && !matches!(entry.stage, IssueStage::Impl | IssueStage::Fix);
            if keeps_unread && read.is_err() && lane.state != "gone" {
                continue;
            }
            let Some(ended) = closing.close(entry, lane, false, &mut report)? else {
                unclosed_lanes.push(lane_name);
                continue;
            };
            if closing.settle(entry, &lane_name, &ended, &mut report, opened_asks)? {
                continue;
            }
            if let Some(body) = cloud_body {
                let mut warnings = Vec::new();
                pr_body::keep(Path::new(&lane.cwd), &body, &mut warnings);
                pr_body::report_warnings(repo_name, entry.issue, warnings, &mut report);
            }
            entry.lane = None;
            entry.updated_at = Store::now_ts();
            let has_findings = found.as_ref().is_some_and(|f| f.note.is_some());
            if !has_findings && ctx.end_claimed_lane(entry, &lane_name, actor, &mut report)? {
                continue;
            }
            match harvest_kind(entry.stage, entry.workflow.spike.is_some()) {
                HarvestKind::Spike => {
                    let why = match &read {
                        Ok(_) => "the spike lane ended without a findings note".to_string(),
                        Err(e) => format!("the spike lane's output was unreadable: {e:#}"),
                    };
                    spike_ctx.finish(entry, found, &why, &mut report)?;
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
                            opened_asks,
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
                    let push = lane_push::LanePush { ctx: &ctx, host, actor };
                    let cwd = Path::new(&lane.cwd);
                    if push.harvest(entry, &lane_name, cwd, &mut pr_snapshot, &mut report, opened_asks)? {
                        continue;
                    }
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
                            opened_asks,
                        );
                    }
                    store.with(|s| s.queue_save_drive_with_ask(entry, None, Some(&lane_name), &[], actor))?;
                }
            }
        }

        if cfg.paused {
            return Ok(Some(report));
        }
        pr_snapshot.reread_pushed();

        for name in asked_lanes.iter().chain(&unclosed_lanes) {
            if let Some(lane) = lane_by_name.get_mut(name) {
                lane.state = "working".into();
                lane.background |= unclosed_lanes.contains(name);
            }
        }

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
        let open_asks = store.with(|s| s.list_asks(Some(repo_name), true))?;

        for entry in entries.iter_mut().filter(|e| follow_through_pending(e)) {
            if let Some(pr_number) = entry.pr_number {
                follow_through_merge(repo_name, store, host, entry, pr_number, actor, &mut report)?;
            }
        }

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
        for entry in &entries {
            if let Some(n) = tracked_pr_to_hydrate(entry, &asked) {
                drop(pr_snapshot.lookup_tracked_pr(n));
            }
        }
        let snapshot_entries = entries.clone();
        let pr_facts = open_pr_facts(repo_name, cfg, &entries, &pr_snapshot.prs, &trusted_authors, worktrees);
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
                trusted_authors: &trusted_authors,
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
            pushed: pr_snapshot.pushed,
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
        pushed,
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
        trusted_authors: &trusted_authors,
        prs,
        failed_lookups,
        refreshed_after_lanes: true,
        pushed,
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
                pushed: pr_snapshot.pushed,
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
        if turn.checking.iter().any(|c| c.holds(repo_name, issue)) {
            continue;
        }
        if turn.batching {
            if let Some(held) = batch_ctx.holding(issue)? {
                match batch_ctx.admit(&held, issue, turn, heavy.as_deref_mut(), disk_wait, &mut report)? {
                    batch::Admit::Run(overflow) => {
                        yield_after_check = heavy.as_deref().is_some_and(HeavySlots::allows_overflow);
                        if batch_ctx.dispatch(&held, overflow, turn, &mut report)? {
                            held.requeue(&mut remaining);
                        }
                    }
                    batch::Admit::Requeue => held.requeue(&mut remaining),
                    batch::Admit::Wait => {}
                }
                continue;
            }
        }
        let Some((mut fresh, open_ask)) = store.with(|s| s.queue_get_with_open_ask(repo_name, issue))? else {
            continue;
        };
        let entry = &mut fresh;
        turn.serial_busy |= turn.spawned && !cfg.serial.is_empty();
        if entry.stage.is_terminal()
            || ctx.claim_holds(
                entry,
                open_ask,
                &mut pr_snapshot,
                &mut snapshot_entries,
                actor,
                &mut report,
            )?
        {
            continue;
        }
        let loaded_stage = entry.stage;
        let loaded_pr_draft = entry.pr_draft;
        let loaded_heavy_bypasses = entry.workflow.heavy_bypasses;
        let mut expected_pr = ExpectedPrState::from_entry(entry);
        let mut had_pr = entry.pr_number.is_some();

        let is_spike = entry.workflow.spike.is_some();
        let hold_wait = entry.stage == IssueStage::Parked || open_ask;
        let lane_live = is_lane_live_for_entry(entry, lanes_known, &lane_by_name);

        let dep_override = is_dependency_of_occupied(entry.issue, &snapshot_entries);
        let can_start_new = !cfg.paused && (in_flight < effective_cap || dep_override);

        let first_impl_candidate = is_first_impl_candidate(entry);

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
            match_eligible_pr_for_entry(entry, cfg, &pr_snapshot.prs, &snapshot_entries, &trusted_authors)
        };

        let pre_impl = if !hold_wait && pre_impl_enabled && !is_spike && matched_pr.is_none() && !lane_live {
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
                heavy.as_deref().filter(|_| !ctx.goes_to_cloud(entry, turn.cloud_miss)),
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
            let forbidden_head =
                pr.state.eq_ignore_ascii_case("open") && is_forbidden_head_branch(&pr.head_branch, &cfg.integration);
            if forbidden_head {
                report.actions.push(format!(
                    "{repo_name}#{}: dropped PR #{}, its head `{}` is a protected branch",
                    entry.issue, pr.number, pr.head_branch
                ));
            }
            if pr.state.eq_ignore_ascii_case("closed") || foreign_issue || forbidden_head {
                entry.pr_number = None;
                entry.pr_url = None;
                entry.pr_draft = false;
                entry.head_sha = None;
                entry.last_verdict = None;
                entry.workflow.verify = None;
                entry.workflow.update_conflict = None;
                entry.workflow.pr_head_branch = None;
                clear_findings(entry);
                matched_pr =
                    match_eligible_pr_for_entry(entry, cfg, &pr_snapshot.prs, &snapshot_entries, &trusted_authors);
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
            review_first: cfg.batch_limit().is_some(),
            now: Store::now_ts(),
        };

        if cfg.serialize_overlaps
            && (checks == CheckState::Pass || facts.reviews_first())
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
        if turn.checking.iter().any(|c| c.owns(entry, facts.pr.as_ref())) {
            continue;
        }
        let decided = decide(&facts, can_start_new, &done_issues);
        let decided = stuck_merge::route(&facts, decided);
        let decided = lane_push::fix_leak(&facts, decided);
        let decided = crate::bundle::limit_size(&ctx, worktrees, &facts, decided)?;
        let decided = crate::bundle::hold_closed(&ctx, host, entry.issue, decided)?;
        let escalation = matches!(decided, FlowAction::EscalateAsk { .. }).then(|| decided.clone());
        let decided = repair::route_interrupted(&ctx, worktrees, entry, matched_pr.as_ref(), lane_live, decided);
        let decided = repair::dirty::route(&ctx, worktrees, &facts, decided);
        let decided = repair::keep_escalation(escalation, decided);
        let decided = repair::dirty::ask_again(&ctx, worktrees, &facts, decided)?;
        let share_with_repairs = cfg.prefer_open_prs() && matches!(decided, FlowAction::SpawnImpl);
        let to_cloud = matches!(decided, FlowAction::SpawnImpl) && ctx.goes_to_cloud(entry, turn.cloud_miss);
        let build_slots = heavy.as_deref().filter(|_| !to_cloud);
        let gated_by_heavy_build = is_gated_by_heavy_build(build_slots, &decided);
        let action = match build_slots {
            Some(slots) => crate::heavy::gate(slots, decided),
            None => decided,
        };
        turn.waiting.heavy |= gated_by_heavy_build;
        let action = turn.serial_gate(action);
        let action = if heavy.is_some() && action_needs_slot(&action) {
            disk_wait().map_or(action, |reason| FlowAction::Wait {
                reason: crate::disk::hold_lane(&reason),
            })
        } else {
            action
        };
        match action {
            FlowAction::Wait { reason } => {
                if cfg.uses_host_ci()
                    && checks == CheckState::Pending
                    && !lane_live
                    && matches!(loaded_stage, IssueStage::Queued | IssueStage::Impl | IssueStage::Fix)
                    && matched_pr.as_ref().is_some_and(is_open_ready_same_repo_pr)
                {
                    entry.stage = IssueStage::Checking;
                    entry.head_sha = matched_pr.as_ref().map(|p| p.head_sha.clone());
                    entry.waiting = Some(reason.clone());
                    entry.updated_at = Store::now_ts();
                    store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                    continue;
                }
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
                            if reason.starts_with(repair::dirty::WAIT) {
                                s.append_event(repo_name, Some(entry.issue), "update-blocked", actor,
                                    &json!({"pr": entry.pr_number, "head_sha": facts.pr.as_ref().map(|pr| &pr.head_sha), "reason": reason}))?;
                            }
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
                if let Some(pr) = matched_pr.as_ref() {
                    ctx.complete_merge(host, entry, &expected_pr, pr, actor, &mut report)?;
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
                    cloud_prompt: None,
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
                if ctx
                    .closing(actor)
                    .holds_leftover(entry, &lane_by_name, &mut report, opened_asks)?
                {
                    continue;
                }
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
                let push = lane_push::LanePush { ctx: &ctx, host, actor };
                if push.opens_missing_pr(entry, &cwd, &branch, &expected_pr, &mut pr_snapshot, &mut report)? {
                    continue;
                }
                let issue_obj = host.get_issue(entry.issue).ok();
                let title = issue_obj
                    .as_ref()
                    .map(|i| i.title.clone())
                    .or_else(|| entry.title.clone())
                    .unwrap_or_else(|| format!("Issue #{}", entry.issue));
                let body = issue_obj.as_ref().map_or_default(|i| i.body.clone());
                let notes = format!(
                    "{}{}{}{}",
                    stage_notes_section(entry),
                    cloud::close::left_section(entry),
                    crate::bundle::builder_note(&ctx, entry)?,
                    lane_push::leak_section(entry, cfg)
                );
                let pr_howto = impl_pr_howto(cfg, &cwd, &branch, &title, entry.issue);
                let pr_body_note = pr_body_howto();
                let finish_turn = finish_turn(cfg);
                let ask = |conventions: &str, how: &str| {
                    format!(
                        "Implement {repo_name}#{} ({title}) on branch `{branch}` targeting `{}`.\n\nIssue description:\n{body}\n{conventions}{notes}\n{how}",
                        entry.issue, cfg.integration
                    )
                };
                let prompt = ask(
                    &ctx.conventions("impl", &cwd),
                    &format!("{pr_howto}\n{finish_turn}\n{pr_body_note}"),
                );
                if to_cloud {
                    turn.cloud_miss = None;
                }
                let cloud_prompt = to_cloud.then(|| {
                    let rules = body_gate::cloud_rules(cfg, &cwd, entry.issue);
                    let howto = cloud::howto(rules.as_deref(), &branch, &cfg.integration, entry.issue);
                    CloudPrompt {
                        text: ask(
                            &ctx.conventions_with("", &cwd),
                            &format!("{howto}\n{FINISH_TURN_NO_PUSH}"),
                        ),
                        may_fall_back: heavy.as_deref().is_none_or(HeavySlots::free),
                        miss: &mut turn.cloud_miss,
                    }
                });
                let req = SpawnRequest {
                    expected_stage: loaded_stage,
                    target_stage: IssueStage::Impl,
                    expected_pr: expected_pr.clone(),
                    role: "impl",
                    cwd,
                    prompt,
                    cloud_prompt,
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
                        e.workflow.told_to_take_out();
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
                    if !entry.workflow.cloud_lane {
                        hold_slot(heavy.as_deref_mut(), repo_name, &lane_name, "impl", entry.issue);
                        heavy_tracker.repairs_since_impl = 0;
                    }
                    turn.record_spawn(&mut in_flight, loaded_stage, had_pr);
                    report
                        .actions
                        .push(format!("{repo_name}#{}: spawned impl lane {lane_name}", entry.issue));
                } else if let Some(miss) = turn.cloud_miss.filter(|_| to_cloud && entry.lane.is_none()) {
                    turn.waiting.heavy = true;
                    let told = if miss == Miss::NoFreeVm {
                        update_wait_heavy_bypasses(
                            entry,
                            true,
                            cloud::FULL_WAIT,
                            &mut heavy_tracker,
                            share_with_repairs,
                        );
                        ctx.wait_for_vm(entry, loaded_stage, &expected_pr, loaded_heavy_bypasses)?
                    } else {
                        Some(format!("could not go to a cloud VM, waiting to run here: {HEAVY_WAIT}"))
                    };
                    report
                        .actions
                        .extend(told.map(|t| format!("{repo_name}#{}: {t}", entry.issue)));
                }
            }
            FlowAction::RunChecks { pr_number, head_sha } => {
                if turn.background && !turn.retry_pass && checks::is_errored(entry) {
                    turn.retry_checks.push_back(entry.issue);
                    continue;
                }
                if let Some(reason) = checks::base_refusal(cfg, pr_number, matched_pr.as_ref()) {
                    record_refusal(repo_name, store, entry, &expected_pr, &reason, &mut report)?;
                    continue;
                }
                let finishing = matched_pr
                    .as_ref()
                    .is_some_and(|pr| checks::finishes(entry, &head_sha, &cfg.integration, &pr.body));
                if cfg.check_cmd.is_some() && turn.offers.all_busy(finishing) {
                    let reason = turn.offers.wait_reason(finishing);
                    checks::wait(store, entry, &expected_pr, &reason, &heavy_tracker)?;
                    continue;
                }
                if turn.batching && batch_ctx.holds_worker()? {
                    checks::wait(store, entry, &expected_pr, checks::WORKER_WAIT, &heavy_tracker)?;
                    continue;
                }
                let batch_limit = cfg
                    .batch_limit()
                    .filter(|_| !turn.retry_pass && !turn.offers.local_busy());
                if !turn.check_pass
                    && (batch_limit.is_some()
                        || turn.background && heavy.as_deref().is_none_or(HeavySlots::allows_overflow))
                {
                    turn.deferred_checks.push_back(entry.issue);
                    continue;
                }
                if let Some(limit) = batch_limit.filter(|_| !turn.batch_tried) {
                    let pool = batch::Pool {
                        limit,
                        lanes_known,
                        lanes: &lane_by_name,
                        done: &done_issues,
                        verify: verify_enabled,
                    };
                    turn.batch_tried = batch_ctx.try_form(issue, &remaining, &pool, &mut pr_snapshot, &mut report);
                    if turn.batch_tried {
                        remaining.push_front(issue);
                        continue;
                    }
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
                    if let Err(err) =
                        host.post_commit_status(&head_sha, "success", "drover/checks", "no check_cmd configured")
                    {
                        report.actions.push(format!(
                            "{repo_name}#{}: failed to post drover/checks status on PR #{pr_number}, retrying next tick: {err:#}",
                            entry.issue
                        ));
                        continue;
                    }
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
                let base_check_cmd = pr_body::gate_command(cfg, base_check_cmd);
                let plain_gate = base_check_cmd == crate::needs::gatekeeper_check_cmd();
                let finishing = finishing && plain_gate;
                if !plain_gate {
                    entry.workflow.remote_pass = None;
                }
                let need = Need {
                    head: &head_sha,
                    plain_gate,
                    finishing,
                    heavy_full: heavy.as_deref().is_some_and(|slots| !slots.can_run_check()),
                };
                let runner = match turn.offers.pick(entry, &need, Store::now_ts()) {
                    Pick::Run(runner) => runner,
                    Pick::Busy => {
                        let reason = turn.offers.wait_reason(finishing);
                        checks::wait(store, entry, &expected_pr, &reason, &heavy_tracker)?;
                        continue;
                    }
                    Pick::HeavyFull => {
                        turn.waiting.heavy = true;
                        checks::wait(store, entry, &expected_pr, HEAVY_WAIT, &heavy_tracker)?;
                        continue;
                    }
                    Pick::Nowhere(reason) => {
                        checks::wait(store, entry, &expected_pr, &reason, &heavy_tracker)?;
                        continue;
                    }
                };
                let mut slots = heavy.as_deref_mut().filter(|_| runner.is_local());
                if slots.is_some() {
                    if let Some(reason) = disk_wait() {
                        if !checks::is_errored(entry) && entry.waiting.as_ref() != Some(&reason) {
                            entry.waiting = Some(reason);
                            entry.updated_at = Store::now_ts();
                            store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                        }
                        continue;
                    }
                }
                let Some(pr) = matched_pr.as_mut() else {
                    continue;
                };
                if let Some(reason) = body_gate::holds_push(entry, pr, &cwd) {
                    checks::wait(store, entry, &expected_pr, &reason, &heavy_tracker)?;
                    continue;
                }
                let (body_sync, refused) = pr_snapshot.publish_body(&ctx, &cwd, entry, pr, actor, &mut report);
                let finished = finishing && checks::finishes(entry, &head_sha, &cfg.integration, &pr.body);
                match early.before_check(
                    entry,
                    &expected_pr,
                    pr,
                    &cwd,
                    &body_sync,
                    finished,
                    &mut report,
                    opened_asks,
                )? {
                    body_gate::Step::Check => {}
                    body_gate::Step::Wait => continue,
                    body_gate::Step::Fix(output) => {
                        let fix = body_gate::fix_action(entry, pr);
                        let gated = match heavy.as_deref() {
                            Some(slots) => crate::heavy::gate(slots, fix),
                            None => fix,
                        };
                        turn.waiting.heavy |= matches!(gated, FlowAction::Wait { .. });
                        if let FlowAction::Wait { reason } = turn.serial_gate(gated) {
                            checks::wait(store, entry, &expected_pr, &reason, &heavy_tracker)?;
                            continue;
                        }
                        let spawned =
                            early.spawn_fix(entry, &expected_pr, pr, &cwd, &output, &done_issues, &mut report)?;
                        if let Some(lane_name) = spawned {
                            hold_slot(heavy.as_deref_mut(), repo_name, &lane_name, "fix", entry.issue);
                            turn.record_spawn(&mut in_flight, loaded_stage, had_pr);
                        }
                        continue;
                    }
                }
                if finishing && !finished {
                    remaining.push_front(issue);
                    continue;
                }
                yield_after_check = slots.as_deref().is_some_and(HeavySlots::allows_overflow);
                let consumed_overflow_check = slots.as_deref_mut().is_some_and(HeavySlots::record_check_run);
                record_heavy_fast_check(&mut heavy_tracker, fast_path_pr && slots.is_some(), entry);
                let mut body_warnings = Vec::new();
                let effective_cmd = checks::gate_invocation(cfg, &base_check_cmd, &head_sha, || {
                    body_sync.write_gate_file(&cwd, &pr.body, &mut body_warnings)
                });
                pr_body::report_warnings(repo_name, entry.issue, body_warnings, &mut report);
                let mut check = checks::Check {
                    entry: entry.clone(),
                    pr: pr_number,
                    head: head_sha,
                    branch,
                    cwd,
                    body: pr.body.clone(),
                    refused,
                    command: effective_cmd,
                    overflow: consumed_overflow_check,
                    retry: checks::is_errored(entry) || entry.workflow.failed_own_check(pr),
                    runner,
                };
                if turn.background {
                    check.reserve(store, &expected_pr)?;
                    turn.request = Some(checks::Work::Pr(Box::new(check)));
                    report.actions.push(format!(
                        "{repo_name}#{}: queued checks for PR #{pr_number}",
                        entry.issue
                    ));
                } else {
                    match check.run_inline(turn.slots.as_ref(), cfg, store, worktrees, actor)? {
                        checks::Ran::Done(result) => {
                            check.publish(*result, cfg, store, host, &expected_pr, actor, opened_asks, &mut report)?;
                        }
                        checks::Ran::NoCapacity => {
                            entry.waiting = Some(check.capacity_wait());
                            entry.updated_at = Store::now_ts();
                            store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                        }
                        checks::Ran::Held(held) => {
                            let (kind, data) = check.hold(held, entry);
                            if store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))? {
                                store.with(|s| s.append_event(repo_name, Some(entry.issue), kind, actor, &data))?;
                                pr_snapshot.prs.retain(|p| p.number != pr_number);
                                turn.deferred_checks.push_back(entry.issue);
                            }
                        }
                    }
                }
            }
            FlowAction::Update { pr_number, head_sha } => {
                let may_build = cfg.resolve_cmd.is_none() || heavy.as_deref().is_none_or(HeavySlots::can_run_check);
                if !may_build {
                    turn.waiting.heavy = true;
                    checks::wait(store, entry, &expected_pr, HEAVY_WAIT, &heavy_tracker)?;
                    continue;
                }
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
                    heavy.as_deref_mut(),
                    &mut report,
                    opened_asks,
                )?;
                host.invalidate_cache();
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
                if let Some(pr) = matched_pr
                    .as_mut()
                    .filter(|_| facts.review_first && checks == CheckState::None)
                {
                    pr_snapshot.publish_body(&ctx, &cwd, entry, pr, actor, &mut report);
                }
                let prompt = format!(
                    "Review PR #{pr_number} for {repo_name}#{} at head `{head_sha}`.\n{}\n{}{}\nEnd your final line with exactly `VERDICT: PASS` or `VERDICT: FAIL`.\n\nDiff:\n```diff\n{}\n```",
                    entry.issue,
                    review_guidance(entry.round, cfg.max_rounds),
                    ctx.conventions("rev", &cwd),
                    crate::bundle::reviewer_note(&ctx, host, entry.issue)?,
                    diff_excerpt(host, pr_number),
                );
                let req = SpawnRequest {
                    expected_stage: loaded_stage,
                    target_stage: IssueStage::Review,
                    expected_pr: expected_pr.clone(),
                    role: "review",
                    cwd,
                    prompt,
                    cloud_prompt: None,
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
                    "Verify PR #{pr_number} for {repo_name}#{} at head `{head_sha}` (second verdict stage, after a passing review).\nCheck each acceptance criterion of the issue, runtime behaviour, and that regression tests cover the change. Run targeted tests where practical. Do not push changes.\n{har_note}\n\nIssue description:\n{body}\n{}{}\nEnd your final line with exactly `VERDICT: PASS` or `VERDICT: FAIL`.\n\nDiff:\n```diff\n{}\n```",
                    entry.issue,
                    ctx.conventions("verify", &cwd),
                    crate::bundle::reviewer_note(&ctx, host, entry.issue)?,
                    diff_excerpt(host, pr_number),
                );
                let req = SpawnRequest {
                    expected_stage: loaded_stage,
                    target_stage: IssueStage::Verify,
                    expected_pr: expected_pr.clone(),
                    role: "verify",
                    cwd,
                    prompt,
                    cloud_prompt: None,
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
                let Some(cwd) = repair::dirty::fix_checkout(
                    &ctx,
                    worktrees,
                    entry,
                    &expected_pr,
                    &branch,
                    &spec,
                    matched_pr.as_ref(),
                    &reason,
                    actor,
                    &mut report,
                )?
                else {
                    continue;
                };
                let failure_notes = format!(
                    "{}{}",
                    findings_section(entry, &head_sha),
                    lane_push::leak_section(entry, cfg)
                );
                let prompt = format!(
                    "Fix PR #{pr_number} for {repo_name}#{} (round {next_round}) on branch `{branch}`.\nReason: {reason}\nHead: {head_sha}\n{failure_notes}{}{}{}\nFix the issue and run tests. {}",
                    entry.issue,
                    owner_notes_section(entry),
                    crate::bundle::builder_note(&ctx, entry)?,
                    ctx.conventions("fix", &cwd),
                    fix_check::handoff(cfg, entry, pr_number, &branch, &cwd),
                );
                let req = SpawnRequest {
                    expected_stage: loaded_stage,
                    target_stage: IssueStage::Fix,
                    expected_pr: expected_pr.clone(),
                    role: "fix",
                    cwd,
                    prompt,
                    cloud_prompt: None,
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
                        e.head_sha = Some(head_sha.clone());
                        e.last_verdict = None;
                        e.workflow.verify = None;
                        e.workflow.start_fix_round();
                        e.workflow.update_conflict = None;
                        if let Some(mark) = e.workflow.batch_mark.as_mut() {
                            mark.failed = None;
                        }
                        e.workflow.told_to_take_out();
                        e.workflow.heavy_bypasses = 0;
                        e.waiting = Some(reason.clone());
                    },
                    |lane_name| {
                        Some((
                            "spawn-fix".into(),
                            json!({"pr": pr_number, "head_sha": head_sha, "round": next_round, "reason": reason, "lane": lane_name, "branch": branch}),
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
                let Some(pr) = matched_pr
                    .as_ref()
                    .filter(|p| p.number == pr_number && p.head_sha == sha_str && p.base_branch == cfg.integration)
                else {
                    continue;
                };
                let batch_wait = if turn.batching {
                    batch_ctx.holds_merges(&turn.checking)?
                } else {
                    None
                };
                if let Some(reason) = batch_wait {
                    checks::wait(store, entry, &expected_pr, &reason, &heavy_tracker)?;
                    continue;
                }
                let merging = stuck_merge::Merging {
                    ctx: &ctx,
                    host,
                    worktrees,
                    actor,
                    pr,
                };
                match merging.gate(entry, &expected_pr, &mut report, opened_asks)? {
                    stuck_merge::Gate::Go => {}
                    stuck_merge::Gate::Wait => continue,
                    stuck_merge::Gate::Landed(landed) => {
                        pr_snapshot.prs.retain(|p| p.number != pr_number);
                        ctx.complete_merge(host, entry, &expected_pr, &landed, actor, &mut report)?;
                        continue;
                    }
                }
                if let Some(reason) = crate::ci_guard::ensure_law_digest_before_merge(
                    store,
                    worktrees,
                    cfg,
                    repo_name,
                    entry.issue,
                    &sha_str,
                    actor,
                    opened_asks,
                    &mut report.actions,
                )? {
                    merging.law_refused(entry, &expected_pr, &reason, &mut report)?;
                    continue;
                }
                let guard_cwd = worktrees.issue_worktree(repo_name, cfg, entry.issue);
                if let Some(reason) = crate::ci_guard::check_ci_file_edit_guard(
                    store,
                    cfg,
                    guard_cwd.as_deref(),
                    host,
                    repo_name,
                    entry.issue,
                    pr,
                    actor,
                    opened_asks,
                    &mut report.actions,
                )? {
                    checks::wait(store, entry, &expected_pr, &reason, &heavy_tracker)?;
                    continue;
                }
                let target = crate::model::PendingMerge::reviewed(pr);
                let pre_merge = store.with(|store| {
                    store.in_immediate_tx(|s| {
                        if let Some(hold) = s.land_hold_for(repo_name)? {
                            return Ok(PreMerge::Hold(hold));
                        }
                        let Some(fresh) = s.queue_get(repo_name, entry.issue)? else {
                            return Ok(PreMerge::Abort);
                        };
                        if pre_merge_aborted(
                            &fresh,
                            loaded_stage,
                            pr_number,
                            &expected_pr,
                            &sha_str,
                            s.has_open_ask(repo_name, entry.issue)?,
                            &done_issues,
                        ) {
                            return Ok(PreMerge::Abort);
                        }
                        if let Some(reason) =
                            crate::ratchet::invariants::merge_law_refusal(s, repo_name, entry.issue, &sha_str)?
                        {
                            return Ok(PreMerge::LawRefused(reason));
                        }
                        entry.workflow.pending_merge = Some(target.clone());
                        if !s.queue_save_drive_in_tx(&fresh, entry, &expected_pr, false)? {
                            return Ok(PreMerge::Abort);
                        }
                        Ok(PreMerge::Proceed)
                    })
                })?;
                let merge = match pre_merge {
                    PreMerge::Hold(hold) => {
                        let reason = land_hold_wait_reason(&hold);
                        if entry.waiting.as_deref() != Some(reason.as_str()) {
                            entry.waiting = Some(reason);
                            entry.updated_at = Store::now_ts();
                            store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                        }
                        continue;
                    }
                    PreMerge::LawRefused(reason) => {
                        merging.law_refused(entry, &expected_pr, &reason, &mut report)?;
                        continue;
                    }
                    PreMerge::Abort => continue,
                    PreMerge::Proceed => {
                        expected_pr = ExpectedPrState::from_entry(entry);
                        host.merge_pr(&target, &grant)
                    }
                };
                if let Err(err) = merge {
                    if merging.failed(entry, &expected_pr, &err, &mut report)? {
                        continue;
                    }
                    if entry.workflow.pending_merge.take().is_some() {
                        store.with(|s| s.queue_save_drive_expected(entry, &expected_pr))?;
                    }
                    let wait = if turn.serial_busy {
                        turn.waiting.serial = true;
                        Some(SERIAL_WAIT.to_string())
                    } else if heavy.as_deref().is_some_and(|slots| !slots.free()) {
                        turn.waiting.heavy = true;
                        Some(HEAVY_WAIT.to_string())
                    } else if heavy.is_some() {
                        disk_wait().map(|reason| crate::disk::hold_lane(&reason))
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
                        "Rebase PR #{pr_number} for {repo_name}#{} onto `origin/{}` and resolve merge conflicts.\nMerge error: {msg}\n{}{}\n{}",
                        entry.issue,
                        cfg.integration,
                        lane_push::leak_section(entry, cfg),
                        ctx.conventions("fix", &cwd),
                        fix_check::handoff(cfg, entry, pr_number, &branch, &cwd),
                    );
                    let req = SpawnRequest {
                        expected_stage: loaded_stage,
                        target_stage: IssueStage::Fix,
                        expected_pr: expected_pr.clone(),
                        role: "fix",
                        cwd,
                        prompt,
                        cloud_prompt: None,
                        reviewer: false,
                        actor,
                    };
                    if let Some(lane_name) = ctx.claim_and_spawn(
                        entry,
                        req,
                        &done_issues,
                        |e| {
                            e.round += 1;
                            e.workflow.start_fix_round();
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
                ctx.complete_merge(host, entry, &expected_pr, pr, actor, &mut report)?;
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
                let images = entry.workflow.spike.as_ref().map_or_default(|s| s.images.clone());
                let pending = PendingDriveAsk::Standard {
                    kind: "escalate",
                    question: &question,
                    options: &options,
                    images: &images,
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

pub(crate) fn harvest_verify_hars(
    repo_name: &str,
    cfg: &RepoConfig,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    cwd: &Path,
    actor: &str,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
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
            repo_name,
            cfg,
            store,
            host,
            &findings,
            actor,
            report,
            opened_asks,
        ));
    }
}

fn file_har_findings_for_drive(
    repo_name: &str,
    cfg: &RepoConfig,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    findings: &[(crate::har::HarFinding, Option<String>)],
    actor: &str,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Vec<String> {
    let res = crate::har::file_findings_best_effort_detailed(repo_name, cfg, store, host, findings, actor);
    opened_asks.extend(res.opened);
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

pub(crate) mod batch;
pub(crate) mod body_gate;
pub(crate) mod checks;
pub(crate) mod claim;
mod fix_check;
mod landing;
mod lane_push;
mod pr_body;
mod remote;
pub(crate) mod stuck_merge;
pub(crate) use pr_body::GATE_DIR as GATE_PR_BODY_DIR;
pub(crate) mod repair;
pub(crate) use pr_body::LANE_BODY as LANE_PR_BODY;
#[cfg(test)]
pub(crate) fn auto_adopt_candidates<'a>(
    entry: &QueueEntry,
    cfg: &RepoConfig,
    prs: &'a [HostPr],
    entries: &[QueueEntry],
) -> Vec<&'a HostPr> {
    auto_adopt_candidates_trusted(entry, cfg, prs, entries, &[])
}

#[cfg(test)]
mod tests;
