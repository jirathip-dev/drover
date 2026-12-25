use super::{
    auto_adopt_candidates_trusted, default_impl_branch, is_first_impl_candidate, linked_pr, match_default_branch_pr,
    match_eligible_pr_for_entry, match_pr_for_issue, sync_snapshot_entry, DriveReport, LaneCtx, PrSnapshot,
};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store};
use crate::flow::next_pre_impl_stage;
use crate::host::RepoHost;
use crate::model::{claim_wait_reason, HostPr, IssueStage, QueueEntry};
use anyhow::{anyhow, Result};
use serde_json::json;

pub(super) const LOOKUP_FAILED: &str = "claim expired; the host lookup failed, waiting for the next tick";
const OPEN_HOLD: &str = "claim expired with open PR #";
const MERGED_HOLD: &str = "claim expired with merged PR #";
pub(super) const ISSUE_CLOSED: &str = "claim expired and the issue is closed on the host; unclaim to continue it";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Expiry {
    Release,
    Settle,
    Hold(String),
}

fn is_open(pr: &HostPr) -> bool {
    pr.state.eq_ignore_ascii_case("open")
}

fn is_merged(pr: &HostPr) -> bool {
    pr.state.eq_ignore_ascii_case("merged")
}

pub(crate) fn open_pr_reason(pr: &HostPr) -> String {
    let next = if pr.same_repo {
        "hand off with --from-pr, or finish it on the host"
    } else {
        "it is from a fork, so merge or close it on the host, or unclaim with --force"
    };
    format!("{OPEN_HOLD}{}; {next}", pr.number)
}

pub(crate) fn merged_pr_reason(number: u64) -> String {
    format!("{MERGED_HOLD}{number}; close the issue if it is done, or unclaim with --force")
}

pub(crate) fn expired_next_command(repo: &str, issue: u64, reason: &str) -> String {
    if reason.ends_with("--force") {
        return format!("drover queue unclaim {repo} {issue} --force");
    }
    match reason.strip_prefix(OPEN_HOLD).and_then(|r| r.split_once(';')) {
        Some((pr, _)) => format!("drover queue add {repo} {issue} --from-pr {pr}"),
        None => format!("drover queue unclaim {repo} {issue}"),
    }
}

fn adopts_once_released(
    entry: &QueueEntry,
    cfg: &RepoConfig,
    issue_labels: &[String],
    prs: &[HostPr],
    entries: &[QueueEntry],
    trusted: &[String],
) -> bool {
    let mut released = entry.clone();
    released.claimed_by = None;
    released.claimed_until = None;
    if released.lane.is_none() {
        released.stage = IssueStage::Queued;
    }
    if released.workflow.spike.is_some() {
        return false;
    }
    if !is_first_impl_candidate(&released) {
        return match_eligible_pr_for_entry(&released, cfg, prs, entries, trusted).is_some();
    }
    next_pre_impl_stage(&cfg.roles, &cfg.role_labels, issue_labels, &released.workflow.done).is_none()
        && (!auto_adopt_candidates_trusted(&released, cfg, prs, entries, trusted).is_empty()
            || match_default_branch_pr(&released, cfg, prs, entries, &default_impl_branch(&released), trusted)
                .is_some())
}

pub(crate) fn closed_on_release(
    host: &dyn RepoHost,
    cfg: &RepoConfig,
    entry: &QueueEntry,
    entries: &[QueueEntry],
    trusted: &[String],
    force: bool,
) -> Result<bool> {
    let name = format!("{}#{}", entry.repo, entry.issue);
    if let Some(n) = entry.pr_number {
        let pr = host
            .get_pr(n)
            .map_err(|e| anyhow!("{name}: can't read PR #{n} to release the claim ({e:#})"))?;
        if is_open(&pr) || is_merged(&pr) {
            return Ok(false);
        }
    }
    let issue = host
        .get_issue(entry.issue)
        .map_err(|e| anyhow!("{name}: can't read the issue to release the claim ({e:#})"))?;
    if issue.state.eq_ignore_ascii_case("closed") {
        return Ok(true);
    }
    if force {
        return Ok(false);
    }
    let prs = host
        .list_prs(false)
        .map_err(|e| anyhow!("{name}: can't list PRs to release the claim ({e:#})"))?;
    if adopts_once_released(entry, cfg, &issue.labels, &prs, entries, trusted) {
        return Ok(false);
    }
    if let Some(pr) = linked_pr(entry.issue, &prs, is_open) {
        return Err(anyhow!(
            "{name} has open PR #{} that Drover won't adopt by itself, so releasing the claim would start a second lane; hand it off with `queue add --from-pr`, finish it, or pass --force to release anyway",
            pr.number
        ));
    }
    if let Some(pr) = linked_pr(entry.issue, &prs, is_merged) {
        return Err(anyhow!(
            "{name} has merged PR #{} but the issue is still open, so releasing the claim would start a second lane; close the issue if it is done, or pass --force to release anyway",
            pr.number
        ));
    }
    Ok(false)
}

impl QueueEntry {
    pub(crate) fn check_unclaim(&self, by: Option<&str>, force: bool) -> Result<()> {
        let name = format!("{}#{}", self.repo, self.issue);
        if !self.has_claim() {
            return Err(anyhow!("{name} is not claimed"));
        }
        let holder = self.claimed_by.as_deref();
        match by {
            Some(req) if !force && holder != Some(req) => Err(anyhow!(
                "{name} is claimed by {}, not {req}; pass --force to override",
                holder.unwrap_or("unknown")
            )),
            _ => Ok(()),
        }
    }

    pub(crate) fn yield_to_claim(&mut self) -> bool {
        if !self.has_claim()
            || self.pr_number.is_some()
            || self.stage.is_terminal()
            || matches!(self.stage, IssueStage::Parked | IssueStage::WaitingAsk)
        {
            return false;
        }
        self.stage = IssueStage::Queued;
        self.lane = None;
        self.workflow.impl_started_at = None;
        self.workflow.impl_retry_after = None;
        if let Some(spike) = self.workflow.spike.as_mut().filter(|s| s.findings.is_none()) {
            spike.started_at = None;
            spike.wrapup_at = None;
        }
        true
    }
}

impl PrSnapshot<'_> {
    fn landed_merge(&mut self, entry: &QueueEntry) -> Option<HostPr> {
        let pending = entry.workflow.pending_merge.as_ref()?;
        let pr = self.lookup_tracked_pr(pending.pr).ok()?;
        (pr.same_repo && entry.pr_number == Some(pr.number) && is_merged(&pr)).then_some(pr)
    }

    fn open_pr_reason(&self, entry: &QueueEntry) -> Option<String> {
        let tracked = |p: &&HostPr| Some(p.number) == entry.pr_number && is_open(p);
        self.prs
            .iter()
            .find(tracked)
            .cloned()
            .or_else(|| match_pr_for_issue(entry.issue, &self.cfg.integration, &self.prs))
            .or_else(|| linked_pr(entry.issue, &self.prs, is_open))
            .map(|pr| open_pr_reason(&pr))
    }

    fn issue_closed(&self, entry: &QueueEntry) -> Result<bool> {
        Ok(self.host.get_issue(entry.issue)?.state.eq_ignore_ascii_case("closed"))
    }

    pub(super) fn expiry(&mut self, entry: &QueueEntry, open_ask: bool) -> Result<Expiry> {
        if let Some(reason) = self.open_pr_reason(entry) {
            return Ok(Expiry::Hold(reason));
        }
        if let Some(held) = entry.waiting.as_deref().filter(|w| w.starts_with(MERGED_HOLD)) {
            if !self.issue_closed(entry)? {
                return Ok(Expiry::Hold(held.to_string()));
            }
        }
        self.refresh()?;
        if let Some(reason) = self.open_pr_reason(entry) {
            return Ok(Expiry::Hold(reason));
        }
        if let Some(n) = entry.pr_number {
            let pr = self.lookup_tracked_pr(n).map_err(|e| anyhow!("PR #{n}: {e}"))?;
            if is_open(&pr) {
                return Ok(Expiry::Hold(open_pr_reason(&pr)));
            }
            if is_merged(&pr) {
                return Ok(Expiry::Release);
            }
        }
        if self.issue_closed(entry)? {
            let busy =
                open_ask || entry.lane.is_some() || matches!(entry.stage, IssueStage::Parked | IssueStage::WaitingAsk);
            return Ok(if busy {
                Expiry::Hold(ISSUE_CLOSED.into())
            } else {
                Expiry::Settle
            });
        }
        let all = self.host.list_prs(false)?;
        let merged = linked_pr(entry.issue, &all, is_merged);
        Ok(merged.map_or(Expiry::Release, |pr| Expiry::Hold(merged_pr_reason(pr.number))))
    }
}

impl LaneCtx<'_> {
    pub(super) fn end_claimed_lane(
        &self,
        entry: &mut QueueEntry,
        lane: &str,
        actor: &str,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let stage = entry.stage.as_str();
        if !entry.yield_to_claim() {
            return Ok(false);
        }
        entry.updated_at = Store::now_ts();
        let ended = json!({"lane": lane, "stage": stage, "claimed_by": entry.claimed_by});
        self.store
            .with(|s| s.queue_save_drive_with_ask(entry, None, Some(lane), &[("lane-ended", ended)], actor))?;
        report.actions.push(format!(
            "{}#{}: {stage} lane {lane} ended on a claimed issue, returned to queued",
            self.repo_name, entry.issue
        ));
        Ok(true)
    }

    pub(super) fn claim_holds(
        &self,
        entry: &mut QueueEntry,
        open_ask: bool,
        prs: &mut PrSnapshot<'_>,
        snapshot_entries: &mut [QueueEntry],
        actor: &str,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let (Some(by), Some(until)) = (entry.claimed_by.clone(), entry.claimed_until) else {
            return Ok(false);
        };
        let now = Store::now_ts();
        if entry.is_claimed_at(now) {
            let may_land = !open_ask && entry.stage != IssueStage::Parked;
            if let Some(pr) = may_land.then(|| prs.landed_merge(entry)).flatten() {
                let expected = ExpectedPrState::from_entry(entry);
                self.complete_merge(prs.host, entry, &expected, &pr, actor, report)?;
                sync_snapshot_entry(snapshot_entries, entry);
                return Ok(true);
            }
            self.save_claim_wait(entry, claim_wait_reason(&by, until), now)?;
            return Ok(true);
        }
        let name = format!("{}#{}", self.repo_name, entry.issue);
        let settle = match prs.expiry(entry, open_ask) {
            Ok(Expiry::Release) => false,
            Ok(Expiry::Settle) => true,
            Ok(Expiry::Hold(reason)) => {
                if self.save_claim_wait(entry, reason.clone(), now)? {
                    report.actions.push(format!("{name}: {reason}"));
                }
                return Ok(true);
            }
            Err(err) => {
                self.save_claim_wait(entry, LOOKUP_FAILED.into(), now)?;
                let why = self.cfg.scrub(&format!("{err:#}"));
                report.actions.push(format!("{name}: {LOOKUP_FAILED}: {why}"));
                return Ok(true);
            }
        };
        let expired = self
            .store
            .with(|s| s.queue_expire_claim(self.repo_name, entry.issue, &by, until, now, settle, actor))?;
        let Some(updated) = expired else {
            return Ok(true);
        };
        *entry = updated;
        sync_snapshot_entry(snapshot_entries, entry);
        let outcome = if settle {
            "the issue is closed on the host"
        } else {
            "returned to queued"
        };
        report.actions.push(format!("{name}: claim by {by} expired, {outcome}"));
        Ok(settle)
    }

    fn save_claim_wait(&self, entry: &mut QueueEntry, reason: String, now: i64) -> Result<bool> {
        if entry.waiting.as_deref() == Some(reason.as_str()) {
            return Ok(false);
        }
        entry.waiting = Some(reason);
        entry.updated_at = now;
        let expected = ExpectedPrState::from_entry(entry);
        self.store
            .with(|s| s.queue_save_drive_wait(entry, entry.stage, &expected, false, false))
    }
}
