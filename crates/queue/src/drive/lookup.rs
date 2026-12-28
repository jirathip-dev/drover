use super::{
    auto_adopt_candidates_trusted, is_first_impl_candidate, match_default_branch_pr, match_eligible_pr_for_entry,
};
use super::{checks, is_open_ready_same_repo_pr, pr_body, DriveReport, ExpectedPrState, HeavyPlanCtx, PrSnapshot};
use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::flow::next_pre_impl_stage;
use crate::model::{CheckState, HostPr, IssueStage, QueueEntry};
use crate::records::pr_match::default_impl_branch;
use anyhow::Result;
use std::collections::HashSet;

impl HeavyPlanCtx<'_> {
    pub(super) fn checks(&self, entry: &QueueEntry, pr: Option<&HostPr>) -> Result<CheckState> {
        let Some(pr) = pr.filter(|pr| is_open_ready_same_repo_pr(pr)) else {
            return Ok(CheckState::None);
        };
        pr_body::status(self.cfg, self.host, self.worktrees, entry, pr, !self.lanes_known)
    }
}

pub(super) fn hands_over_to_ci(entry: &QueueEntry, pr: Option<&HostPr>) -> bool {
    matches!(entry.stage, IssueStage::Queued | IssueStage::Impl | IssueStage::Fix)
        && pr.is_some_and(|pr| is_open_ready_same_repo_pr(pr) && entry.interrupted_fix(&pr.head_sha).is_none())
}

pub(super) fn failed(
    store: StoreAccess<'_>,
    entry: &mut QueueEntry,
    expected: &ExpectedPrState,
    (pr, what): (u64, &str),
    err: &dyn std::fmt::Display,
    report: &mut DriveReport,
) -> Result<()> {
    let reason = format!("PR #{pr} {what} failed, waiting for the next tick");
    let line = format!("{}#{}: {reason}: {err:#}", entry.repo, entry.issue);
    report.actions.push(line);
    if !checks::is_errored(entry) && entry.waiting.as_deref() != Some(reason.as_str()) {
        entry.waiting = Some(reason);
        entry.updated_at = Store::now_ts();
        store.with(|s| s.queue_save_drive_expected(entry, expected))?;
    }
    Ok(())
}

pub(super) fn planned_matched_pr(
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

pub(super) fn count_in_flight(entries: &[QueueEntry]) -> usize {
    entries
        .iter()
        .filter(|e| {
            e.stage.is_in_flight() || e.stopping().is_some() || (!e.stage.is_terminal() && e.pr_number.is_some())
        })
        .count()
}

pub(super) fn record_new_in_flight(in_flight: &mut usize, loaded_stage: IssueStage, had_pr: bool) -> bool {
    let new = !loaded_stage.is_in_flight() && !had_pr;
    *in_flight += usize::from(new);
    new
}

impl PrSnapshot<'_> {
    pub(super) fn found(&self, entries: &[QueueEntry], pre_impl: bool) -> HashSet<u64> {
        let (cfg, trusted) = (self.cfg, self.trusted_authors);
        let starts_with_notes = |e: &QueueEntry| {
            pre_impl
                && is_first_impl_candidate(e)
                && self.host.get_issue(e.issue).is_ok_and(|issue| {
                    next_pre_impl_stage(&cfg.roles, &cfg.role_labels, &issue.labels, &e.workflow.done).is_some()
                })
        };
        let uncounted = |e: &&QueueEntry| {
            e.pr_number.is_none() && e.stopping().is_none() && !e.stage.is_terminal() && !e.stage.is_in_flight()
        };
        entries
            .iter()
            .filter(uncounted)
            .filter(|e| !e.has_claim())
            .filter(|e| {
                planned_matched_pr(e, cfg, &self.prs, entries, trusted)
                    .is_some_and(|pr| pr.issue.is_none_or(|n| n == e.issue))
                    && !starts_with_notes(e)
            })
            .map(|e| e.issue)
            .collect()
    }
}

#[cfg(test)]
pub(super) mod tests;
