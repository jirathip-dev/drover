use crate::config::{HostToolConfig, ProviderKind, RepoConfig};
use crate::db::{PendingDriveAsk, Store, StoreAccess};
use crate::flow::{
    decide, effective_in_flight_cap, find_overlap, is_dependency_of_occupied, next_pre_impl_stage, overlap_wait_reason,
    stage_feedback_key, FlowAction, IssueFacts, PreImplStage,
};
use crate::heavy::{HeavyHolder, HeavySlots, HEAVY_WAIT};
use crate::host::anvil::AnvilHost;
use crate::host::RepoHost;
use crate::liveness::{watch_lanes, LaneAccounts, Watch};
use crate::model::{
    AskRecord, CheckState, HostPr, IssueStage, LandHold, LaneInfo, QueueEntry, StageVerdict, UpdateConflict,
    FLEET_SCOPE, PARK_OPTION, RETRY_IMPL_OPTION,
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
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
}

pub struct GitWorktreeManager {
    pub work_dir: PathBuf,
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
                let same_issue = lane.repo.as_deref() == Some(repo_name) && lane.issue == Some(issue);
                let inside = !lane.cwd.is_empty() && crate::ops::path_eq_or_inside(Path::new(&lane.cwd), wt);
                if (same_issue || inside) && !crate::shed::is_reapable_lane_state(&lane.state) {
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

/// Strictly match an OPEN PR to an issue:
/// 1. Authoritative `pr.issue == Some(issue)` (e.g. Anvil).
/// 2. Reject any PR explicitly belonging to another issue (`pr.issue == Some(other)`).
/// 3. Exact branch marker (`issue-<N>`, `drover/<N>`, `fix/<N>`, `feat/<N>`).
/// 4. Exact `#<N>` token in title (word-bounded; never arbitrary PR body mentions).
#[must_use]
pub fn match_pr_for_issue(issue: u64, prs: &[HostPr]) -> Option<HostPr> {
    let open_prs: Vec<&HostPr> = prs.iter().filter(|p| p.state.eq_ignore_ascii_case("open")).collect();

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
    /// - Returns `Ok(None)` without calling Shed if `entry` was concurrently parked, removed, changed stage, given
    ///   an open ask, given an unresolved blocker, or already has a lane.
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
            s.queue_commit_spawn(entry, ev_ref, req.actor)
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

fn pr_branch(matched_pr: Option<&HostPr>, issue: u64) -> String {
    matched_pr.map_or_else(|| format!("drover/issue-{issue}"), |p| p.head_branch.clone())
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
/// failure or escalation is recorded against potentially stale PR data.
struct PrSnapshot<'a> {
    host: &'a dyn RepoHost,
    prs: Vec<HostPr>,
    refreshed_after_lanes: bool,
}

impl PrSnapshot<'_> {
    fn has_open_pr(&self, entry: &QueueEntry) -> bool {
        entry
            .pr_number
            .and_then(|n| {
                self.prs
                    .iter()
                    .find(|p| p.number == n && p.state.eq_ignore_ascii_case("open"))
            })
            .is_some()
            || match_pr_for_issue(entry.issue, &self.prs).is_some()
    }

    /// Check whether `entry` has an open PR, refreshing from the host once after `list_lanes` before treating an
    /// `impl` lane as having ended without opening a PR.
    fn has_open_pr_for_impl_harvest(&mut self, entry: &QueueEntry) -> Result<bool> {
        if self.has_open_pr(entry) {
            return Ok(true);
        }
        if entry.stage == IssueStage::Impl && !self.refreshed_after_lanes {
            self.prs = self.host.list_prs(false)?;
            self.refreshed_after_lanes = true;
            return Ok(self.has_open_pr(entry));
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
    max_rounds: u32,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let has_open_pr = pr_snapshot.has_open_pr_for_impl_harvest(entry)?;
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

/// [`BranchFacts`] per issue for every queued issue with an open PR, when an update or overlap rule is on.
fn open_pr_facts(
    repo_name: &str,
    cfg: &RepoConfig,
    entries: &[QueueEntry],
    all_prs: &[HostPr],
    worktrees: &dyn WorktreeManager,
) -> HashMap<u64, BranchFacts> {
    if !cfg.update_before_review && !cfg.serialize_overlaps {
        return HashMap::new();
    }
    let heads: Vec<(u64, String)> = entries
        .iter()
        .filter(|e| !e.stage.is_terminal())
        .filter_map(|e| {
            let pr = e
                .pr_number
                .and_then(|n| all_prs.iter().find(|p| p.number == n).cloned())
                .or_else(|| match_pr_for_issue(e.issue, all_prs))?;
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
        .filter_map(|(issue, head)| by_head.get(&head).cloned().map(|f| (issue, f)))
        .collect()
}

/// Run a [`FlowAction::Update`]: move the entry to the pushed merge, or record the conflict the next fix round resolves.
#[allow(
    clippy::too_many_arguments,
    reason = "update helper threads lane context, store, worktrees, entry and report"
)]
fn run_update(
    ctx: &LaneCtx,
    store: StoreAccess<'_>,
    worktrees: &dyn WorktreeManager,
    actor: &str,
    entry: &mut QueueEntry,
    branch: &str,
    (pr_number, head_sha): (u64, String),
    report: &mut DriveReport,
) -> Result<()> {
    let (repo_name, base) = (ctx.repo_name, format!("origin/{}", ctx.cfg.integration));
    let update = ctx
        .prepare(worktrees, entry.issue, branch, actor)
        .and_then(|cwd| worktrees.update_prepared(repo_name, ctx.cfg, entry.issue, &cwd, branch, &head_sha));
    let (kind, note) = match update {
        Ok(UpdateOutcome::Updated { head, files }) => {
            entry.workflow.update_conflict = None;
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
                head: head_sha.clone(),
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
    };
    entry.updated_at = Store::now_ts();
    store.with(|s| {
        s.queue_save_drive(entry)?;
        s.append_event(repo_name, Some(entry.issue), kind, actor, &note)
    })?;
    report.actions.push(format!(
        "{repo_name}#{}: PR #{pr_number} {kind} with {base}",
        entry.issue
    ));
    Ok(())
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
        None,
        &mut opened_asks,
    )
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

/// Drive `repo_name`, acquiring `store` only around SQLite operations so slow checks, git, shed, and host HTTP calls
/// never block concurrent API writes. Newly opened asks are appended to `opened_asks` so the caller can push them
/// without diffing `list_asks` across concurrent writes.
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
    mut heavy: Option<&mut HeavySlots>,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<DriveReport> {
    let mut report = DriveReport {
        repo: repo_name.to_string(),
        ..DriveReport::default()
    };

    let mut entries = store.with(|s| s.queue_list(Some(repo_name), true))?;
    let initial_prs = if cfg.paused { Vec::new() } else { host.list_prs(false)? };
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
        prs: initial_prs,
        refreshed_after_lanes: false,
    };
    if cfg.paused {
        paused_entries(repo_name, cfg, lanes, &live_lanes, &mut entries, store, actor)?;
        if entries.is_empty() {
            return Ok(report);
        }
        if entries
            .iter()
            .any(|e| matches!(e.stage, IssueStage::Impl | IssueStage::Fix))
        {
            pr_snapshot.prs = host.list_prs(false)?;
            pr_snapshot.refreshed_after_lanes = true;
        }
    }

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

    let mut lane_by_name: HashMap<String, LaneInfo> = HashMap::new();
    for l in &live_lanes {
        lane_by_name.insert(l.name.clone(), l.clone());
    }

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
                    &mut report,
                    opened_asks,
                )?;
            }
            continue;
        };
        if lane.is_live() {
            continue;
        }
        let tail_lines = if matches!(entry.stage, IssueStage::Design | IssueStage::Architect) {
            400
        } else if entry.stage == IssueStage::Spike {
            crate::spike::FINDINGS_TAIL_LINES
        } else {
            120
        };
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
            pr_snapshot.has_open_pr_for_impl_harvest(entry)?;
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
        if entry.stage == IssueStage::Spike && entry.workflow.spike.is_some() {
            let (out, why) = match &read {
                Ok(out) => (
                    Some(out.as_str()),
                    "the spike lane ended without a findings note".to_string(),
                ),
                Err(e) => (None, format!("the spike lane's output was unreadable: {e:#}")),
            };
            spike_ctx.finish(entry, out, &why, &mut report)?;
            store.with(|s| s.lane_watch_forget(&lane_name))?;
        } else if matches!(entry.stage, IssueStage::Review | IssueStage::Verify) {
            if entry.stage == IssueStage::Verify || lane.role.as_deref() == Some("verify") {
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
        } else if matches!(entry.stage, IssueStage::Design | IssueStage::Architect) {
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
        } else if entry.stage == IssueStage::Impl || entry.stage == IssueStage::Fix {
            harvest_impl_or_fix(
                store,
                repo_name,
                actor,
                entry,
                &lane_name,
                impl_terminal_ts(lane),
                &mut pr_snapshot,
                cfg.max_rounds,
                &mut report,
                opened_asks,
            )?;
        } else {
            if lane.role.as_deref() == Some("verify") || lane_name.ends_with("-verify") {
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

    // Keep completed verdicts and stage notes, but never nudge, spawn, check or land while paused.
    if cfg.paused {
        return Ok(report);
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
    let done_issues: HashSet<u64> = entries
        .iter()
        .filter(|e| e.stage.is_terminal() && !follow_through_pending(e))
        .map(|e| e.issue)
        .collect();

    let (effective_cap, recovery_active) =
        effective_in_flight_cap(cfg.max_in_flight, cfg.auto_recovery, cfg.paused, &entries);
    report.effective_cap = effective_cap;
    report.recovery_active = recovery_active;

    let mut in_flight = entries
        .iter()
        .filter(|e| e.stage.is_in_flight() || (!e.stage.is_terminal() && e.pr_number.is_some()))
        .count();

    let all_prs = pr_snapshot.prs;
    let snapshot_entries = entries.clone();
    let pr_facts = open_pr_facts(repo_name, cfg, &entries, &all_prs, worktrees);
    let pr_files: HashMap<u64, Vec<String>> = pr_facts.iter().map(|(i, f)| (*i, f.files.clone())).collect();
    let asked: HashSet<u64> = open_asks.iter().filter_map(|a| a.issue).collect();

    for entry in &mut entries {
        // Reload fresh entry and open-ask flag from one SQLite snapshot so a concurrent `answer_ask` can never
        // split the two reads (stale `entry` with `open_ask = false`), and concurrent edits or rethink
        // follow-through on earlier entries are never clobbered.
        let Some((fresh, open_ask)) = store.with(|s| s.queue_get_with_open_ask(repo_name, entry.issue))? else {
            continue;
        };
        *entry = fresh;
        let loaded_stage = entry.stage;
        let had_pr = entry.pr_number.is_some();
        if entry.stage.is_terminal() {
            continue;
        }

        let is_spike = entry.workflow.spike.is_some();
        // A spike never has a PR: one that mentions the issue is not its own, and must not move it on.
        let mut matched_pr = if is_spike {
            None
        } else {
            entry
                .pr_number
                .and_then(|n| all_prs.iter().find(|p| p.number == n).cloned())
                .or_else(|| match_pr_for_issue(entry.issue, &all_prs))
        };

        if let Some(pr) = &matched_pr {
            let foreign_issue = pr.issue.is_some_and(|n| n != entry.issue);
            if pr.state.eq_ignore_ascii_case("closed") || foreign_issue {
                entry.pr_number = None;
                entry.pr_url = None;
                entry.head_sha = None;
                matched_pr = match_pr_for_issue(entry.issue, &all_prs);
            }
        }

        let mut pr_just_opened = false;
        if let Some(pr) = &matched_pr {
            if entry.pr_number.is_none() && pr.state.eq_ignore_ascii_case("open") {
                pr_just_opened = true;
                entry.round = 0;
                entry.workflow.clear_impl_retry();
            }
            entry.pr_number = Some(pr.number);
            entry.pr_url = Some(pr.url.clone());
            if entry.head_sha.as_deref() != Some(pr.head_sha.as_str()) && entry.stage != IssueStage::Review {
                // Head moved — invalidate old verdict.
                entry.last_verdict = None;
            }
        }

        // Parked issues and issues with an open ask always resolve to `FlowAction::Wait`; skip host lookups so we
        // don't hold a stale snapshot across network I/O.
        let hold_wait = entry.stage == IssueStage::Parked || open_ask;
        let checks = match &matched_pr {
            Some(pr) if !hold_wait && pr.state.eq_ignore_ascii_case("open") => {
                host.pr_checks(pr).unwrap_or(CheckState::None)
            }
            _ => CheckState::None,
        };

        let lane_live = entry
            .lane
            .as_ref()
            .is_some_and(|name| !lanes_known || lane_by_name.get(name).is_some_and(LaneInfo::is_live));

        let dep_override = is_dependency_of_occupied(entry.issue, &snapshot_entries);
        let can_start_new = !cfg.paused && (in_flight < effective_cap || dep_override);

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

        let facts = IssueFacts {
            entry: entry.clone(),
            pr: matched_pr.clone(),
            checks,
            lane_live,
            open_ask,
            integration: cfg.integration.clone(),
            max_rounds: cfg.max_rounds,
            pre_impl,
            verify: verify_enabled,
            behind: cfg.update_before_review && pr_facts.get(&entry.issue).is_some_and(|f| f.behind),
            overlap: if cfg.serialize_overlaps {
                find_overlap(entry, &snapshot_entries, &pr_files, &asked)
            } else {
                None
            },
            now: Store::now_ts(),
        };

        // Heavy slots are fleet-wide: a dependency override lifts this repo's cap, never the heavy one.
        let decided = decide(&facts, can_start_new, &done_issues);
        let action = match heavy.as_deref() {
            Some(slots) => slots.gate(decided),
            None => decided,
        };
        match action {
            FlowAction::Wait { reason } => {
                if pr_just_opened || entry.waiting.as_deref() != Some(reason.as_str()) {
                    entry.waiting = Some(reason.clone());
                    entry.updated_at = Store::now_ts();
                    let overlap = facts.overlap.as_ref().filter(|o| reason == overlap_wait_reason(o));
                    let require_open_ask = open_ask && reason == "waiting on owner ask";
                    store.with(|s| {
                        let saved = s.queue_save_drive_wait(entry, loaded_stage, require_open_ask, pr_just_opened)?;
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
                entry.updated_at = Store::now_ts();
                store.with(|s| {
                    s.queue_save_drive(entry)?;
                    s.append_event(repo_name, Some(entry.issue), "merged", actor, &data)
                })?;
                report
                    .actions
                    .push(format!("{repo_name}#{}: marked merged", entry.issue));
                if let Some(pr_number) = pr_number {
                    close_rethink_children(repo_name, store, host, entry, pr_number, actor, &mut report)?;
                }
            }
            FlowAction::SpawnPreImpl { stage } => {
                let role = stage.as_str();
                let branch = format!("drover/issue-{}", entry.issue);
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
                    },
                    |lane_name| Some((format!("spawn-{role}"), json!({"lane": lane_name, "branch": branch}))),
                )? {
                    if !loaded_stage.is_in_flight() && !had_pr {
                        in_flight += 1;
                    }
                    report
                        .actions
                        .push(format!("{repo_name}#{}: spawned {role} lane {lane_name}", entry.issue));
                }
            }
            FlowAction::SpawnImpl => {
                let branch = format!("drover/issue-{}", entry.issue);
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
                    },
                    |lane_name| Some(("spawn-impl".into(), json!({"lane": lane_name, "branch": branch}))),
                )? {
                    hold_slot(heavy.as_deref_mut(), repo_name, &lane_name, "impl", entry.issue);
                    if !loaded_stage.is_in_flight() && !had_pr {
                        in_flight += 1;
                    }
                    report
                        .actions
                        .push(format!("{repo_name}#{}: spawned impl lane {lane_name}", entry.issue));
                }
            }
            FlowAction::RunChecks { pr_number, head_sha } => {
                let branch = pr_branch(matched_pr.as_ref(), entry.issue);
                let cwd = ctx.prepare(worktrees, entry.issue, &branch, actor)?;
                let conv_chk = RepoConventions::load(&cwd);
                let resolved_cmd = conv_chk.resolve_check_cmd(cfg.check_cmd.as_deref(), &cwd);
                let Some(base_check_cmd) = resolved_cmd.as_deref() else {
                    // No local check_cmd configured — mark status pass so review can proceed.
                    drop(host.post_commit_status(&head_sha, "success", "drover/checks", "no check_cmd configured"));
                    entry.stage = IssueStage::Checking;
                    entry.head_sha = Some(head_sha.clone());
                    entry.updated_at = Store::now_ts();
                    store.with(|s| s.queue_save_drive(entry))?;
                    report.actions.push(format!(
                        "{repo_name}#{}: PR #{pr_number} checks passed (no check_cmd)",
                        entry.issue
                    ));
                    continue;
                };
                if heavy.as_deref().is_some_and(|slots| !slots.free()) {
                    // A check command will build: in a heavy repo it needs a free slot, which it does not keep.
                    if entry.waiting.as_deref() != Some(HEAVY_WAIT) {
                        entry.waiting = Some(HEAVY_WAIT.into());
                        entry.updated_at = Store::now_ts();
                        store.with(|s| s.queue_save_drive(entry))?;
                    }
                    continue;
                }
                let live_body = matched_pr.as_ref().map_or("", |p| p.body.as_str());
                let mut body_warnings = Vec::new();
                let body_sync = pr_body::sync(host, &cwd, pr_number, live_body, &mut body_warnings);
                pr_body::record(store, repo_name, entry.issue, actor, &body_sync, pr_number, &mut report);
                let pr_body = body_sync.body(live_body);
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
                    base_check_cmd.to_string()
                };
                for warning in body_warnings {
                    report
                        .actions
                        .push(format!("{repo_name}#{}: PR body: {warning}", entry.issue));
                }
                let check_env = cfg.lane_env();
                let (mut ok, mut tail) = worktrees.run_checks(&cwd, &effective_cmd, &check_env)?;
                if !ok && cfg.ci_flaky_retries > 0 {
                    for _ in 0..cfg.ci_flaky_retries {
                        let (retry_ok, retry_tail) = worktrees.run_checks(&cwd, &effective_cmd, &check_env)?;
                        ok = retry_ok;
                        tail = retry_tail;
                        if ok {
                            break;
                        }
                    }
                }
                let mut law_waiting = false;
                if ok {
                    // The `ratchet` part: after a green check, on the same head, so a refusal is a red check.
                    let part = crate::ratchet::check::Pr {
                        repo: repo_name,
                        issue: entry.issue,
                        head_sha: &head_sha,
                        body: pr_body,
                    };
                    let fixed_bugs = store.with(|s| crate::ratchet::store::fixed_bug_issues(s, repo_name))?;
                    let mut lab = worktrees.ratchet_lab(cfg, &cwd, fixed_bugs);
                    let outcome = crate::ratchet::check::run_with_access(store, &part, lab.as_deref_mut(), actor)?;
                    if !outcome.network_findings.is_empty() {
                        let delivered = file_har_findings_for_drive(
                            repo_name,
                            cfg,
                            store,
                            host,
                            &outcome.network_findings,
                            actor,
                            &mut report,
                        );
                        if !delivered.is_empty() {
                            if let Some(base_sha) = outcome.network_base_sha.as_deref() {
                                store.with(|s| {
                                    crate::ratchet::store::record_network_findings_delivered(
                                        s,
                                        repo_name,
                                        entry.issue,
                                        &head_sha,
                                        base_sha,
                                        &delivered,
                                        actor,
                                    )
                                })?;
                            }
                        }
                    }
                    if outcome.ran {
                        ok = outcome.ok();
                        // Green rows are already `ratchet-row` events: only a red part goes into the tail.
                        if !ok {
                            tail = format!("{tail}\n{}", outcome.report());
                        }
                    }
                    law_waiting = crate::ratchet::invariants::handle_check_law_change(
                        store,
                        &part,
                        &outcome,
                        actor,
                        opened_asks,
                        &mut report.actions,
                    )?;
                }
                let tail = cfg.scrub(&tail);
                let state = if ok { "success" } else { "failure" };
                let desc = if ok { "checks passed" } else { "checks failed" };
                drop(host.post_commit_status(&head_sha, state, "drover/checks", desc));
                if !ok {
                    record_failed_head(entry, &head_sha);
                    record_findings(
                        entry,
                        Some(&head_sha),
                        &format!("Check command `{effective_cmd}` failed:\n```\n{}\n```", tail.trim()),
                    );
                }
                entry.stage = IssueStage::Checking;
                entry.head_sha = Some(head_sha.clone());
                entry.waiting = if !ok {
                    Some("checks failed".into())
                } else if law_waiting {
                    Some("waiting on owner ask".into())
                } else {
                    None
                };
                entry.updated_at = Store::now_ts();
                store.with(|s| {
                    s.queue_save_drive(entry)?;
                    s.append_event(
                        repo_name,
                        Some(entry.issue),
                        if ok { "checks-pass" } else { "checks-fail" },
                        actor,
                        &json!({"pr": pr_number, "head_sha": head_sha, "tail": tail}),
                    )
                })?;
                report.actions.push(format!(
                    "{repo_name}#{}: PR #{pr_number} checks {}",
                    entry.issue,
                    if ok { "passed" } else { "failed" }
                ));
            }
            FlowAction::Update { pr_number, head_sha } => {
                let branch = pr_branch(matched_pr.as_ref(), entry.issue);
                run_update(
                    &ctx,
                    store,
                    worktrees,
                    actor,
                    entry,
                    &branch,
                    (pr_number, head_sha),
                    &mut report,
                )?;
            }
            FlowAction::SpawnReview { pr_number, head_sha } => {
                let branch = pr_branch(matched_pr.as_ref(), entry.issue);
                let cwd = ctx.prepare(worktrees, entry.issue, &branch, actor)?;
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
                    },
                    |lane_name| {
                        Some((
                            "spawn-review".into(),
                            json!({"pr": pr_number, "head_sha": head_sha, "lane": lane_name, "branch": branch}),
                        ))
                    },
                )? {
                    if !loaded_stage.is_in_flight() && !had_pr {
                        in_flight += 1;
                    }
                    report.actions.push(format!(
                        "{repo_name}#{}: spawned review lane {lane_name} for PR #{pr_number}",
                        entry.issue
                    ));
                }
            }
            FlowAction::SpawnVerify { pr_number, head_sha } => {
                let branch = pr_branch(matched_pr.as_ref(), entry.issue);
                let cwd = ctx.prepare(worktrees, entry.issue, &branch, actor)?;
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
                    },
                    |lane_name| {
                        Some((
                            "spawn-verify".into(),
                            json!({"pr": pr_number, "head_sha": head_sha, "lane": lane_name, "branch": branch}),
                        ))
                    },
                )? {
                    if !loaded_stage.is_in_flight() && !had_pr {
                        in_flight += 1;
                    }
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
                let branch = pr_branch(matched_pr.as_ref(), entry.issue);
                let cwd = ctx.prepare(worktrees, entry.issue, &branch, actor)?;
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
                    if !loaded_stage.is_in_flight() && !had_pr {
                        in_flight += 1;
                    }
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
                    if fresh.stage != loaded_stage
                        || open_ask_now
                        || !crate::flow::unresolved_blockers(&fresh, &done_issues).is_empty()
                    {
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
                            store.with(|s| s.queue_save_drive(entry))?;
                        }
                        continue;
                    }
                    PreMerge::LawRefused(reason) => {
                        if entry.waiting.as_deref() != Some(reason.as_str()) {
                            entry.waiting = Some(reason.clone());
                            entry.updated_at = Store::now_ts();
                            store.with(|s| {
                                s.queue_save_drive(entry)?;
                                s.append_event(
                                    repo_name,
                                    Some(entry.issue),
                                    "merge-refused",
                                    actor,
                                    &json!({"pr": pr_number, "head_sha": sha_str, "reason": reason}),
                                )
                            })?;
                            report.actions.push(format!("{repo_name}#{}: {reason}", entry.issue));
                        }
                        continue;
                    }
                    PreMerge::Abort => continue,
                    PreMerge::Proceed => {}
                }
                if let Err(err) = host.merge_pr(pr_number, &grant) {
                    // A merge already failed and is waiting for a slot: the retry each tick is not news, so it
                    // logs nothing until the issue moves on.
                    let already_waiting = entry.waiting.as_deref() == Some(HEAVY_WAIT);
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
                    if heavy.as_deref().is_some_and(|slots| !slots.free()) {
                        // The merge is retried next tick; the rebase lane waits for a slot like any fix lane.
                        if !already_waiting {
                            entry.waiting = Some(HEAVY_WAIT.into());
                            entry.updated_at = Store::now_ts();
                            store.with(|s| s.queue_save_drive(entry))?;
                            report.actions.push(format!(
                                "{repo_name}#{}: merge PR #{pr_number} failed; rebase lane waits for a heavy build slot",
                                entry.issue
                            ));
                        }
                        continue;
                    }
                    let branch = pr_branch(matched_pr.as_ref(), entry.issue);
                    let cwd = ctx.prepare(worktrees, entry.issue, &branch, actor)?;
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
                        },
                        |_| None,
                    )? {
                        hold_slot(heavy.as_deref_mut(), repo_name, &lane_name, "fix", entry.issue);
                        if !loaded_stage.is_in_flight() && !had_pr {
                            in_flight += 1;
                        }
                        report.actions.push(format!(
                            "{repo_name}#{}: merge PR #{pr_number} failed; spawned rebase fix lane {lane_name}",
                            entry.issue
                        ));
                    }
                    continue;
                }
                drop(host.comment_issue(
                    entry.issue,
                    &format!("Merged PR #{pr_number} (`{sha_str}`) into `{}`.", cfg.integration),
                ));
                // Best-effort: hosts merging into a non-default branch do not auto-close `Fixes #N`.
                close_issue_best_effort(host, store, actor, entry, &mut report)?;
                entry.stage = IssueStage::Merged;
                entry.waiting = None;
                entry.lane = None;
                entry.updated_at = Store::now_ts();
                let mut merged_data = json!({
                    "pr": pr_number,
                    "head_sha": sha_str,
                    "integration": cfg.integration,
                    "title": entry.title,
                });
                attach_issue_labels(host, entry.issue, &mut merged_data);
                store.with(|s| {
                    s.queue_save_drive(entry)?;
                    s.append_event(repo_name, Some(entry.issue), "merged", actor, &merged_data)
                })?;
                if cfg.provider == ProviderKind::Anvil && !cfg.mirror.is_empty() {
                    if let Ok(ah) = AnvilHost::from_config(cfg) {
                        for m in &cfg.mirror {
                            if m.branch == cfg.integration || m.branch == "*" {
                                let target_branch = if m.branch == "*" {
                                    cfg.integration.as_str()
                                } else {
                                    m.branch.as_str()
                                };
                                drop(ah.trigger_mirror(&m.remote_url, target_branch, m.leak_check));
                            }
                        }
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
                if spike_ctx.spawn(entry, loaded_stage, &done_issues, &mut report)? && !loaded_stage.is_in_flight() {
                    in_flight += 1;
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
                if let Some((ask, created)) =
                    store.with(|s| s.queue_save_drive_with_ask(entry, Some(pending), None, &[], actor))?
                {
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

    report.in_flight = in_flight;
    Ok(report)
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

mod pr_body;
pub(crate) use pr_body::LANE_BODY as LANE_PR_BODY;
#[cfg(test)]
mod tests;
