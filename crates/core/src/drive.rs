use crate::config::{HostToolConfig, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::flow::{decide, effective_in_flight_cap, is_dependency_of_occupied, FlowAction, IssueFacts};
use crate::host::anvil::AnvilHost;
use crate::host::RepoHost;
use crate::model::{CheckState, HostPr, IssueStage, LaneInfo, QueueEntry};
use crate::repo_ctx::{host_tools_prompt_section, policy_prompt_section, RepoConventions};
use crate::shed::{default_lane_name, LaneRunner, SpawnSpec};
use crate::worktree::{ensure_issue_worktree, run_check_command};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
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
    fn run_checks(&self, cwd: &Path, check_cmd: &str) -> Result<(bool, String)>;
}

pub struct GitWorktreeManager {
    pub work_dir: PathBuf,
}

impl WorktreeManager for GitWorktreeManager {
    fn prepare(&self, repo_name: &str, cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf> {
        let paths = ensure_issue_worktree(&self.work_dir, repo_name, cfg, issue, branch)?;
        Ok(paths.worktree)
    }

    fn run_checks(&self, cwd: &Path, check_cmd: &str) -> Result<(bool, String)> {
        run_check_command(cwd, check_cmd)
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

pub fn drive_repo(
    repo_name: &str,
    cfg: &RepoConfig,
    store: &Store,
    host: &dyn RepoHost,
    lanes: &dyn LaneRunner,
    worktrees: &dyn WorktreeManager,
    actor: &str,
) -> Result<DriveReport> {
    drive_repo_with_context(repo_name, cfg, store, host, lanes, worktrees, actor, &[], None, None)
}

#[allow(
    clippy::too_many_arguments,
    reason = "pure orchestration entrypoint passes host_tools and policy alongside store/host/lanes"
)]
pub fn drive_repo_with_context(
    repo_name: &str,
    cfg: &RepoConfig,
    store: &Store,
    host: &dyn RepoHost,
    lanes: &dyn LaneRunner,
    worktrees: &dyn WorktreeManager,
    actor: &str,
    host_tools: &[HostToolConfig],
    policy_file: Option<&Path>,
    default_account: Option<&str>,
) -> Result<DriveReport> {
    let mut report = DriveReport {
        repo: repo_name.to_string(),
        ..DriveReport::default()
    };

    if cfg.paused {
        return Ok(report);
    }

    let mut entries = store.queue_list(Some(repo_name), true)?;
    let all_prs = host.list_prs(false)?;
    let live_lanes = lanes.list_lanes(Some(repo_name)).unwrap_or_default();
    let open_asks = store.list_asks(Some(repo_name), true)?;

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
            // Lane disappeared from shed — clear stale reference so flow can recover.
            entry.lane = None;
            entry.updated_at = Store::now_ts();
            store.queue_upsert(entry)?;
            continue;
        };
        if lane.is_live() {
            continue;
        }
        let out = lanes.read_lane(&lane_name, 120).unwrap_or_default();
        if entry.stage == IssueStage::Review {
            if let Some(v) = parse_review_verdict(&out) {
                entry.last_verdict = Some(v.to_string());
                if v == "FAIL" {
                    if let Some(sha) = entry.head_sha.clone() {
                        record_failed_head(entry, &sha);
                    }
                }
                store.append_event(
                    repo_name,
                    Some(entry.issue),
                    "review-verdict",
                    actor,
                    &json!({"verdict": v, "head_sha": entry.head_sha}),
                )?;
                report
                    .actions
                    .push(format!("{repo_name}#{}: harvested review verdict {v}", entry.issue));
            } else {
                store.append_event(
                    repo_name,
                    Some(entry.issue),
                    "lane-ended",
                    actor,
                    &json!({"lane": lane_name, "stage": "review", "note": "no verdict emitted"}),
                )?;
            }
        } else if entry.stage == IssueStage::Impl || entry.stage == IssueStage::Fix {
            let has_open_pr = entry
                .pr_number
                .and_then(|n| {
                    all_prs
                        .iter()
                        .find(|p| p.number == n && p.state.eq_ignore_ascii_case("open"))
                })
                .is_some()
                || match_pr_for_issue(entry.issue, &all_prs).is_some();
            if entry.stage == IssueStage::Impl && !has_open_pr {
                entry.round += 1;
                if entry.round >= cfg.max_rounds {
                    drop(store.create_ask(
                        repo_name,
                        Some(entry.issue),
                        "owner",
                        &format!(
                            "{repo_name}#{} impl lane `{lane_name}` ended without opening a PR after {} attempt(s) — how should we proceed?",
                            entry.issue, entry.round
                        ),
                        &["Retry impl lane".into(), "Park issue".into()],
                        actor,
                    ));
                    entry.stage = IssueStage::WaitingAsk;
                    entry.waiting = Some("waiting on owner ask".into());
                }
            }
            store.append_event(
                repo_name,
                Some(entry.issue),
                "lane-ended",
                actor,
                &json!({"lane": lane_name, "stage": entry.stage.as_str(), "has_open_pr": has_open_pr}),
            )?;
        }
        drop(lanes.close_lane(&lane_name));
        entry.lane = None;
        entry.updated_at = Store::now_ts();
        store.queue_upsert(entry)?;
    }

    let done_issues: HashSet<u64> = entries
        .iter()
        .filter(|e| e.stage.is_terminal())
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

    let snapshot_entries = entries.clone();

    for entry in &mut entries {
        if entry.stage.is_terminal() {
            continue;
        }

        let mut matched_pr = entry
            .pr_number
            .and_then(|n| all_prs.iter().find(|p| p.number == n).cloned())
            .or_else(|| match_pr_for_issue(entry.issue, &all_prs));

        if let Some(pr) = &matched_pr {
            let foreign_issue = pr.issue.is_some_and(|n| n != entry.issue);
            if pr.state.eq_ignore_ascii_case("closed") || foreign_issue {
                entry.pr_number = None;
                entry.pr_url = None;
                entry.head_sha = None;
                matched_pr = match_pr_for_issue(entry.issue, &all_prs);
            }
        }

        if let Some(pr) = &matched_pr {
            entry.pr_number = Some(pr.number);
            entry.pr_url = Some(pr.url.clone());
            if entry.head_sha.as_deref() != Some(pr.head_sha.as_str()) && entry.stage != IssueStage::Review {
                // Head moved — invalidate old verdict.
                entry.last_verdict = None;
            }
        }

        let checks = match &matched_pr {
            Some(pr) if pr.state.eq_ignore_ascii_case("open") => host.pr_checks(pr).unwrap_or(CheckState::None),
            _ => CheckState::None,
        };

        let lane_live = entry
            .lane
            .as_ref()
            .and_then(|name| lane_by_name.get(name))
            .is_some_and(LaneInfo::is_live);

        let open_ask = open_asks.iter().any(|a| a.issue == Some(entry.issue));

        let dep_override = is_dependency_of_occupied(entry.issue, &snapshot_entries);
        let can_start_new = !cfg.paused && (in_flight < effective_cap || dep_override);

        let facts = IssueFacts {
            entry: entry.clone(),
            pr: matched_pr.clone(),
            checks,
            lane_live,
            open_ask,
            integration: cfg.integration.clone(),
            max_rounds: cfg.max_rounds,
        };

        let action = decide(&facts, can_start_new, &done_issues);
        match action {
            FlowAction::Wait { reason } => {
                if entry.waiting.as_deref() != Some(reason.as_str()) {
                    entry.waiting = Some(reason);
                    entry.updated_at = Store::now_ts();
                    store.queue_upsert(entry)?;
                }
            }
            FlowAction::MarkMerged => {
                entry.stage = IssueStage::Merged;
                entry.waiting = None;
                entry.lane = None;
                entry.updated_at = Store::now_ts();
                store.queue_upsert(entry)?;
                store.append_event(
                    repo_name,
                    Some(entry.issue),
                    "merged",
                    actor,
                    &json!({"pr": entry.pr_number}),
                )?;
                report
                    .actions
                    .push(format!("{repo_name}#{}: marked merged", entry.issue));
            }
            FlowAction::SpawnImpl => {
                let branch = format!("drover/issue-{}", entry.issue);
                let cwd = worktrees.prepare(repo_name, cfg, entry.issue, &branch)?;
                let lane_name = default_lane_name(repo_name, entry.issue, "impl");
                let issue_obj = host.get_issue(entry.issue).ok();
                let title = issue_obj
                    .as_ref()
                    .map(|i| i.title.clone())
                    .or_else(|| entry.title.clone())
                    .unwrap_or_else(|| format!("Issue #{}", entry.issue));
                let body = issue_obj.as_ref().map_or_default(|i| i.body.clone());
                let conv_section = format!(
                    "{}{}{}",
                    RepoConventions::load(&cwd).prompt_section(),
                    host_tools_prompt_section(host_tools, repo_name, "impl", &cfg.host_tools_skip, &cwd),
                    policy_prompt_section(policy_file),
                );
                let pr_howto = if cfg.provider == ProviderKind::Anvil {
                    format!(
                        "When finished, run tests, commit and `git push -u origin {branch}`, then open the PR on Anvil with:\n`anvil pr create --repo {repo_name} --head {branch} --base {} --title \"{title}\" --body \"Fixes #{}\" --issue {}`\nExit cleanly once the PR is created.",
                        cfg.integration, entry.issue, entry.issue
                    )
                } else {
                    format!(
                        "When finished, run tests, push `{branch}`, and open a pull request targeting `{}` referencing `Fixes #{}`.",
                        cfg.integration, entry.issue
                    )
                };
                let prompt = format!(
                    "Implement {repo_name}#{} ({title}) on branch `{branch}` targeting `{}`.\n\nIssue description:\n{body}\n{conv_section}\n{pr_howto}",
                    entry.issue, cfg.integration
                );
                lanes.spawn_lane(&SpawnSpec {
                    name: lane_name.clone(),
                    repo: repo_name.to_string(),
                    issue: entry.issue,
                    role: "impl".into(),
                    cwd,
                    agent: cfg.agent.clone(),
                    model: cfg.model.clone(),
                    account: cfg.account.clone().or_else(|| default_account.map(ToString::to_string)),
                    prompt,
                    env: BTreeMap::new(),
                })?;
                if !entry.stage.is_in_flight() {
                    in_flight += 1;
                }
                entry.stage = IssueStage::Impl;
                entry.lane = Some(lane_name.clone());
                entry.waiting = None;
                entry.title = Some(title);
                entry.updated_at = Store::now_ts();
                store.queue_upsert(entry)?;
                store.append_event(
                    repo_name,
                    Some(entry.issue),
                    "spawn-impl",
                    actor,
                    &json!({"lane": lane_name, "branch": branch}),
                )?;
                report
                    .actions
                    .push(format!("{repo_name}#{}: spawned impl lane {lane_name}", entry.issue));
            }
            FlowAction::RunChecks { pr_number, head_sha } => {
                let branch = matched_pr
                    .as_ref()
                    .map_or_else(|| format!("drover/issue-{}", entry.issue), |p| p.head_branch.clone());
                let cwd = worktrees.prepare(repo_name, cfg, entry.issue, &branch)?;
                let conv_chk = RepoConventions::load(&cwd);
                let resolved_cmd = conv_chk.resolve_check_cmd(cfg.check_cmd.as_deref(), &cwd);
                let Some(base_check_cmd) = resolved_cmd.as_deref() else {
                    // No local check_cmd configured — mark status pass so review can proceed.
                    drop(host.post_commit_status(&head_sha, "success", "drover/checks", "no check_cmd configured"));
                    entry.stage = IssueStage::Checking;
                    entry.head_sha = Some(head_sha.clone());
                    entry.updated_at = Store::now_ts();
                    store.queue_upsert(entry)?;
                    report.actions.push(format!(
                        "{repo_name}#{}: PR #{pr_number} checks passed (no check_cmd)",
                        entry.issue
                    ));
                    continue;
                };
                let effective_cmd = if (base_check_cmd.starts_with("./.gatekeeper/run check")
                    || base_check_cmd.starts_with("gatekeeper check"))
                    && !base_check_cmd.contains("--pr-body")
                {
                    let body_rel = "target/gatekeeper/pr-body.md";
                    let body_path = cwd.join(body_rel);
                    if let Some(parent) = body_path.parent() {
                        drop(std::fs::create_dir_all(parent));
                    }
                    let pr_body = matched_pr.as_ref().map_or("", |p| p.body.as_str());
                    drop(std::fs::write(&body_path, pr_body));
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
                let (mut ok, mut tail) = worktrees.run_checks(&cwd, &effective_cmd)?;
                if !ok && cfg.ci_flaky_retries > 0 {
                    for _ in 0..cfg.ci_flaky_retries {
                        let (retry_ok, retry_tail) = worktrees.run_checks(&cwd, &effective_cmd)?;
                        ok = retry_ok;
                        tail = retry_tail;
                        if ok {
                            break;
                        }
                    }
                }
                let state = if ok { "success" } else { "failure" };
                let desc = if ok { "checks passed" } else { "checks failed" };
                drop(host.post_commit_status(&head_sha, state, "drover/checks", desc));
                if !ok {
                    record_failed_head(entry, &head_sha);
                }
                entry.stage = IssueStage::Checking;
                entry.head_sha = Some(head_sha.clone());
                entry.waiting = if ok { None } else { Some("checks failed".into()) };
                entry.updated_at = Store::now_ts();
                store.queue_upsert(entry)?;
                store.append_event(
                    repo_name,
                    Some(entry.issue),
                    if ok { "checks-pass" } else { "checks-fail" },
                    actor,
                    &json!({"pr": pr_number, "head_sha": head_sha, "tail": tail}),
                )?;
                report.actions.push(format!(
                    "{repo_name}#{}: PR #{pr_number} checks {}",
                    entry.issue,
                    if ok { "passed" } else { "failed" }
                ));
            }
            FlowAction::SpawnReview { pr_number, head_sha } => {
                let branch = matched_pr
                    .as_ref()
                    .map_or_else(|| format!("drover/issue-{}", entry.issue), |p| p.head_branch.clone());
                let cwd = worktrees.prepare(repo_name, cfg, entry.issue, &branch)?;
                let lane_name = default_lane_name(repo_name, entry.issue, "review");
                let diff = host.pr_diff(pr_number).unwrap_or_default();
                let diff_excerpt: String = diff.chars().take(12_000).collect();
                let extra_verify = if cfg.roles.iter().any(|r| r == "verify") {
                    "\n## Verification role\nAlso verify acceptance criteria, runtime behaviour, and regression tests before issuing a verdict.\n"
                } else {
                    ""
                };
                let conv_section = format!(
                    "{}{}{}{}",
                    RepoConventions::load(&cwd).prompt_section(),
                    host_tools_prompt_section(host_tools, repo_name, "rev", &cfg.host_tools_skip, &cwd),
                    policy_prompt_section(policy_file),
                    extra_verify,
                );
                let prompt = format!(
                    "Review PR #{pr_number} for {repo_name}#{} at head `{head_sha}`.\nCheck correctness, invariants, tests, and edge cases.\n{conv_section}\nEnd your final line with exactly `VERDICT: PASS` or `VERDICT: FAIL`.\n\nDiff:\n```diff\n{diff_excerpt}\n```",
                    entry.issue
                );
                let agent = cfg.review_agent.clone().unwrap_or_else(|| cfg.agent.clone());
                let model = cfg.review_model.clone().or_else(|| cfg.model.clone());
                lanes.spawn_lane(&SpawnSpec {
                    name: lane_name.clone(),
                    repo: repo_name.to_string(),
                    issue: entry.issue,
                    role: "review".into(),
                    cwd,
                    agent,
                    model,
                    account: cfg.account.clone().or_else(|| default_account.map(ToString::to_string)),
                    prompt,
                    env: BTreeMap::new(),
                })?;
                entry.stage = IssueStage::Review;
                entry.head_sha = Some(head_sha.clone());
                entry.lane = Some(lane_name.clone());
                entry.waiting = None;
                entry.updated_at = Store::now_ts();
                store.queue_upsert(entry)?;
                store.append_event(
                    repo_name,
                    Some(entry.issue),
                    "spawn-review",
                    actor,
                    &json!({"pr": pr_number, "head_sha": head_sha, "lane": lane_name}),
                )?;
                report.actions.push(format!(
                    "{repo_name}#{}: spawned review lane {lane_name} for PR #{pr_number}",
                    entry.issue
                ));
            }
            FlowAction::SpawnFix {
                pr_number,
                head_sha,
                next_round,
                reason,
            } => {
                let branch = matched_pr
                    .as_ref()
                    .map_or_else(|| format!("drover/issue-{}", entry.issue), |p| p.head_branch.clone());
                let cwd = worktrees.prepare(repo_name, cfg, entry.issue, &branch)?;
                let lane_name = default_lane_name(repo_name, entry.issue, "fix");
                let conv_section = format!(
                    "{}{}{}",
                    RepoConventions::load(&cwd).prompt_section(),
                    host_tools_prompt_section(host_tools, repo_name, "fix", &cfg.host_tools_skip, &cwd),
                    policy_prompt_section(policy_file),
                );
                let prompt = format!(
                    "Fix PR #{pr_number} for {repo_name}#{} (round {next_round}) on branch `{branch}`.\nReason: {reason}\nHead: {head_sha}\n{conv_section}\nFix the issue, run tests, and push to `{branch}`.",
                    entry.issue
                );
                lanes.spawn_lane(&SpawnSpec {
                    name: lane_name.clone(),
                    repo: repo_name.to_string(),
                    issue: entry.issue,
                    role: "fix".into(),
                    cwd,
                    agent: cfg.agent.clone(),
                    model: cfg.model.clone(),
                    account: cfg.account.clone().or_else(|| default_account.map(ToString::to_string)),
                    prompt,
                    env: BTreeMap::new(),
                })?;
                record_failed_head(entry, &head_sha);
                entry.stage = IssueStage::Fix;
                entry.round = next_round;
                entry.head_sha = Some(head_sha);
                entry.last_verdict = None;
                entry.lane = Some(lane_name.clone());
                entry.waiting = Some(reason.clone());
                entry.updated_at = Store::now_ts();
                store.queue_upsert(entry)?;
                store.append_event(
                    repo_name,
                    Some(entry.issue),
                    "spawn-fix",
                    actor,
                    &json!({"pr": pr_number, "round": next_round, "reason": reason, "lane": lane_name}),
                )?;
                report.actions.push(format!(
                    "{repo_name}#{}: spawned fix round {next_round} ({reason})",
                    entry.issue
                ));
            }
            FlowAction::Merge { pr_number, grant } => {
                let sha_str = grant.head().to_string();
                host.merge_pr(pr_number, &grant)?;
                drop(host.comment_issue(
                    entry.issue,
                    &format!("Merged PR #{pr_number} (`{sha_str}`) into `{}`.", cfg.integration),
                ));
                entry.stage = IssueStage::Merged;
                entry.waiting = None;
                entry.lane = None;
                entry.updated_at = Store::now_ts();
                store.queue_upsert(entry)?;
                store.append_event(
                    repo_name,
                    Some(entry.issue),
                    "merged",
                    actor,
                    &json!({"pr": pr_number, "head_sha": sha_str, "integration": cfg.integration}),
                )?;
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
            }
            FlowAction::EscalateAsk { question, options } => {
                let ask = store.create_ask(repo_name, Some(entry.issue), "escalate", &question, &options, actor)?;
                entry.stage = IssueStage::WaitingAsk;
                entry.waiting = Some(format!("ask {}", ask.id));
                entry.updated_at = Store::now_ts();
                store.queue_upsert(entry)?;
                report
                    .actions
                    .push(format!("{repo_name}#{}: escalated ask {}", entry.issue, ask.id));
            }
        }
    }

    report.in_flight = in_flight;
    Ok(report)
}
