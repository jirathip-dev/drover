use super::batch::BatchCheck;
use super::{
    file_har_findings_for_drive, record_failed_head, record_findings, DriveReport, ExpectedPrState, RepoHost, Store,
    StoreAccess, WorktreeManager,
};
use crate::config::RepoConfig;
use crate::model::{AskRecord, HostPr, IssueStage, QueueEntry};
use crate::ratchet::check::{Outcome, Pr};
use anyhow::{ensure, Result};
use serde_json::json;
use std::path::{Path, PathBuf};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Reservation {
    pub(crate) repo: String,
    pub(crate) issue: u64,
    pr: u64,
    branch: String,
    head: String,
    heavy: bool,
    overflow: bool,
    #[serde(default)]
    batch: bool,
}

impl Reservation {
    pub(crate) fn new(check: &Check, cfg: &RepoConfig) -> Self {
        Self {
            repo: check.entry.repo.clone(),
            issue: check.entry.issue,
            pr: check.pr,
            branch: check.branch.clone(),
            head: check.head.clone(),
            heavy: cfg.heavy && cfg.command_pool.is_none(),
            overflow: check.overflow,
            batch: false,
        }
    }

    pub(crate) fn batch(check: &BatchCheck, cfg: &RepoConfig) -> Self {
        Self {
            repo: check.repo.clone(),
            issue: check.lead,
            pr: 0,
            branch: String::new(),
            head: check.head.clone(),
            heavy: cfg.heavy && cfg.command_pool.is_none(),
            overflow: check.overflow,
            batch: true,
        }
    }

    pub(super) fn holds(&self, repo: &str, issue: u64) -> bool {
        !self.batch && self.repo == repo && self.issue == issue
    }

    pub(super) fn runs_batch(&self, repo: &str, batch: &super::batch::Batch) -> bool {
        self.batch && self.repo == repo && batch.members.iter().any(|m| m.commit == self.head)
    }

    pub(crate) fn checkout(&self, work_dir: &Path) -> PathBuf {
        let repo = work_dir.join(&self.repo);
        if self.batch {
            repo.join(super::batch::DIR)
        } else {
            repo.join(format!("issue-{}", self.issue))
        }
    }

    pub(super) fn owns(&self, entry: &QueueEntry, pr: Option<&crate::model::HostPr>) -> bool {
        !self.batch
            && self.repo == entry.repo
            && (entry.issue == self.issue
                || entry.pr_number == Some(self.pr)
                || pr.is_some_and(|p| p.head_branch == self.branch || p.head_sha == self.head))
    }

    pub(crate) fn account(&self, slots: &mut crate::heavy::HeavySlots) {
        if self.heavy && !self.overflow {
            slots.take(crate::heavy::HeavyHolder {
                repo: self.repo.clone(),
                issue: Some(self.issue),
                lane: format!("check-{}-{}", self.repo, self.issue),
                role: "check".into(),
            });
        }
    }
}

const RUNNING: &str = "checks running";
pub(super) const WORKER_WAIT: &str = "waiting for local check worker";

pub(crate) const ERROR_WAIT: &str = "checks error, retrying after other ready checks";

pub(super) fn is_errored(entry: &QueueEntry) -> bool {
    entry.stage == IssueStage::Checking && entry.waiting.as_deref().is_some_and(|w| w.starts_with(ERROR_WAIT))
}

fn local_branch(branch: &str) -> &str {
    branch.strip_prefix("origin/").unwrap_or(branch)
}

pub(super) fn base_refusal(cfg: &RepoConfig, pr_number: u64, pr: Option<&HostPr>) -> Option<String> {
    let pr = pr?;
    (pr.base_branch != cfg.integration).then(|| {
        format!(
            "refused checks: PR #{pr_number} targets `{}`, not `{}`",
            pr.base_branch, cfg.integration
        )
    })
}

pub(super) fn branch_refusal(
    cfg: &RepoConfig,
    worktrees: &dyn WorktreeManager,
    cwd: &Path,
    pr_number: u64,
    branch: &str,
) -> Option<String> {
    let expected = local_branch(branch);
    match worktrees.checked_out_branch(cfg, cwd) {
        Ok(None) => None,
        Ok(Some(actual)) if actual == expected => None,
        Ok(Some(actual)) if actual.is_empty() => Some(format!(
            "refused checks: worktree is detached, expected branch `{expected}` for PR #{pr_number}"
        )),
        Ok(Some(actual)) => Some(format!(
            "refused checks: worktree is on `{actual}`, expected branch `{expected}` for PR #{pr_number}"
        )),
        Err(err) => Some(format!(
            "refused checks: failed to verify worktree branch for PR #{pr_number}: {err:#}"
        )),
    }
}

pub(super) fn wait(
    store: StoreAccess<'_>,
    entry: &mut QueueEntry,
    expected: &ExpectedPrState,
    reason: &str,
    tracker: &super::HeavyTickTracker,
) -> Result<()> {
    let bypassed = tracker.bypassed_by_check(entry);
    if bypassed {
        entry.workflow.heavy_bypasses = entry.workflow.heavy_bypasses.saturating_add(1);
    }
    let errored = is_errored(entry);
    if bypassed || (!errored && (entry.waiting.as_deref() != Some(reason) || !expected.matches(entry))) {
        if !errored {
            entry.waiting = Some(reason.into());
        }
        entry.updated_at = Store::now_ts();
        store.with(|s| s.queue_save_drive_expected(entry, expected))?;
    }
    Ok(())
}

pub(super) fn gate_invocation(
    cfg: &RepoConfig,
    configured: &str,
    head: &str,
    body_file: impl FnOnce() -> &'static str,
) -> String {
    let command = super::pr_body::gate_command(cfg, configured);
    let wrapper = crate::needs::gatekeeper_check_cmd();
    let gate = command.starts_with(&wrapper) || command.starts_with("gatekeeper check");
    if !gate || command.contains("--pr-body") {
        return command;
    }
    let body = body_file();
    let head = head.replace('\'', "");
    let base = if command.contains("--base") {
        String::new()
    } else {
        format!(" --base 'origin/{}'", cfg.integration.replace('\'', ""))
    };
    format!("GATEKEEPER_HEAD='{head}' {command}{base} --pr-body {body}")
}

pub(crate) enum Work {
    Pr(Box<Check>),
    Batch(BatchCheck),
}

impl Work {
    pub(crate) fn reservation(&self, cfg: &RepoConfig) -> Reservation {
        match self {
            Self::Pr(check) => Reservation::new(check, cfg),
            Self::Batch(check) => Reservation::batch(check, cfg),
        }
    }
}

pub(crate) struct Check {
    pub(crate) entry: QueueEntry,
    pub(crate) pr: u64,
    pub(crate) head: String,
    pub(crate) branch: String,
    pub(crate) cwd: PathBuf,
    pub(crate) body: String,
    pub(crate) refused: Vec<String>,
    pub(crate) command: String,
    pub(crate) overflow: bool,
    pub(crate) retry: bool,
}

pub(crate) struct ErrorMarker {
    repo: String,
    issue: u64,
    expected: ExpectedPrState,
}

impl ErrorMarker {
    pub(crate) fn record_error(&self, store: StoreAccess<'_>, error: &str) -> Result<bool> {
        let reason = format!("{ERROR_WAIT}: {error}");
        store.with(|s| s.queue_replace_check_wait(&self.repo, self.issue, &self.expected, RUNNING, &reason))
    }
}

pub(crate) struct ResultAtHead {
    ok: bool,
    tail: String,
    ratchet: Option<Outcome>,
}

impl Check {
    fn part(&self) -> Pr<'_> {
        Pr {
            repo: &self.entry.repo,
            issue: self.entry.issue,
            head_sha: &self.head,
            body: &self.body,
        }
    }

    pub(super) fn capacity_wait(&self) -> String {
        let wait = crate::heavy::commands::WAIT;
        if self.retry {
            format!("{ERROR_WAIT}: {wait}")
        } else {
            wait.into()
        }
    }

    pub(crate) fn defer_capacity(&self, store: StoreAccess<'_>) -> Result<()> {
        let expected = ExpectedPrState::from_entry(&self.entry);
        store.with(|s| {
            s.queue_replace_check_wait(
                &self.entry.repo,
                self.entry.issue,
                &expected,
                RUNNING,
                &self.capacity_wait(),
            )
        })?;
        Ok(())
    }

    pub(crate) fn run(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
        wait: std::time::Duration,
    ) -> Result<Option<ResultAtHead>> {
        let mut env = cfg.lane_env();
        let permit = if let Some(pool) = &cfg.command_pool {
            let Some(permit) = pool.check(self.entry.issue, wait)? else {
                return Ok(None);
            };
            permit.mark(&mut env);
            Some(permit)
        } else {
            None
        };
        let lease = permit.as_ref().map(crate::heavy::commands::Permit::lease);
        let (mut ok, mut tail) = worktrees.run_checks_leased(&self.cwd, &self.command, &env, lease)?;
        for _ in 0..cfg.ci_flaky_retries {
            if ok {
                break;
            }
            (ok, tail) = worktrees.run_checks_leased(&self.cwd, &self.command, &env, lease)?;
        }
        let ratchet = if ok {
            let bugs = store.with(|s| crate::ratchet::store::fixed_bug_issues(s, &self.entry.repo))?;
            let mut lab = worktrees.ratchet_lab(cfg, &self.cwd, bugs);
            if let (Some(lab), Some(lease)) = (lab.as_deref_mut(), lease) {
                lab.hold_lease(lease.try_clone()?);
            }
            let outcome = crate::ratchet::check::run_with_access(store, &self.part(), lab.as_deref_mut(), actor)?;
            if outcome.ran && !outcome.ok() {
                ok = false;
                tail = format!("{tail}\n{}", outcome.report());
            }
            Some(outcome)
        } else {
            None
        };
        Ok(Some(ResultAtHead {
            ok,
            tail: cfg.scrub(&tail),
            ratchet,
        }))
    }

    pub(crate) fn current(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        host: &dyn RepoHost,
        worktrees: &dyn WorktreeManager,
    ) -> Result<bool> {
        let pr = host.get_pr(self.pr)?;
        if cfg.paused
            || pr.number != self.pr
            || !pr.state.eq_ignore_ascii_case("open")
            || pr.draft
            || !pr.same_repo
            || pr.issue.is_some_and(|n| n != self.entry.issue)
            || pr.head_branch != self.branch
            || pr.head_sha != self.head
            || pr.base_branch != cfg.integration
            || pr.body != self.body
        {
            return Ok(false);
        }
        if worktrees
            .checked_out_head(cfg, &self.cwd)?
            .is_some_and(|head| head != self.head)
            || worktrees
                .checked_out_branch(cfg, &self.cwd)?
                .is_some_and(|branch| branch != local_branch(&self.branch))
            || worktrees.is_dirty(cfg, &self.cwd)? == Some(true)
        {
            return Ok(false);
        }
        store.with(|s| {
            let Some((fresh, ask)) = s.queue_get_with_open_ask(&self.entry.repo, self.entry.issue)? else {
                return Ok(false);
            };
            Ok(!ask
                && fresh.stage == IssueStage::Checking
                && fresh.lane.is_none()
                && !fresh.pr_draft
                && fresh.round == self.entry.round
                && ExpectedPrState::from_entry(&self.entry).matches(&fresh))
        })
    }

    fn deliver(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        host: &dyn RepoHost,
        outcome: &Outcome,
        actor: &str,
        opened: &mut Vec<AskRecord>,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let part = self.part();
        if !outcome.network_findings.is_empty() {
            let delivered =
                file_har_findings_for_drive(part.repo, cfg, store, host, &outcome.network_findings, actor, report);
            if let Some(base) = outcome.network_base_sha.as_deref() {
                store.with(|s| {
                    crate::ratchet::store::record_network_findings_delivered(
                        s, part.repo, part.issue, &self.head, base, &delivered, actor,
                    )
                })?;
            }
        }
        crate::ratchet::invariants::handle_check_law_change(store, &part, outcome, actor, opened, &mut report.actions)
    }

    pub(crate) fn publish(
        self,
        result: ResultAtHead,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        host: &dyn RepoHost,
        expected: &ExpectedPrState,
        actor: &str,
        opened: &mut Vec<AskRecord>,
        report: &mut DriveReport,
    ) -> Result<()> {
        let ResultAtHead { ok, tail, ratchet } = result;
        let law_waiting = match ratchet {
            Some(outcome) => self.deliver(cfg, store, host, &outcome, actor, opened, report)?,
            None => false,
        };
        let checked_input = (cfg.provider == crate::config::ProviderKind::Anvil).then(|| self.failure(cfg));
        let Self {
            mut entry,
            pr,
            head,
            command,
            ..
        } = self;
        entry.workflow.failed_input = checked_input.clone().filter(|_| !ok);
        entry.workflow.checked_input = checked_input;
        let state = if ok { "success" } else { "failure" };
        let desc = if ok { "checks passed" } else { "checks failed" };
        if !ok {
            record_failed_head(&mut entry, &head);
            let command = cfg.scrub(&command);
            let message = format!("Check command `{command}` failed:\n```\n{}\n```", tail.trim());
            record_findings(&mut entry, Some(&head), &message);
        }
        entry.stage = IssueStage::Checking;
        entry.head_sha = Some(head.clone());
        entry.workflow.heavy_bypasses = 0;
        entry.waiting = if !ok {
            Some(desc.into())
        } else if law_waiting {
            Some("waiting on owner ask".into())
        } else {
            None
        };
        entry.updated_at = Store::now_ts();
        host.post_commit_status(&head, state, "drover/checks", desc)?;
        let saved = store.with(|s| s.queue_save_drive_expected(&entry, expected))?;
        if saved {
            store.with(|s| {
                s.append_event(
                    &entry.repo,
                    Some(entry.issue),
                    if ok { "checks-pass" } else { "checks-fail" },
                    actor,
                    &json!({"pr": pr, "head_sha": head, "tail": tail}),
                )
            })?;
            report
                .actions
                .push(format!("{}#{}: PR #{pr} {desc}", entry.repo, entry.issue));
        }
        Ok(())
    }

    pub(crate) fn marker(&self) -> ErrorMarker {
        ErrorMarker {
            repo: self.entry.repo.clone(),
            issue: self.entry.issue,
            expected: ExpectedPrState::from_entry(&self.entry),
        }
    }

    fn failure(&self, cfg: &RepoConfig) -> crate::model::FailedInput {
        let mut current = crate::model::FailedInput {
            pr: self.pr,
            head: self.head.clone(),
            branch: self.branch.clone(),
            base: cfg.integration.clone(),
            body_digest: super::pr_body::digest(&self.body),
            retried_unchanged: false,
            refused: self.refused.clone(),
        };
        let old = self.entry.workflow.failed_input.as_ref().filter(|old| {
            old.pr == current.pr && old.head == current.head && old.branch == current.branch && old.base == current.base
        });
        current.retried_unchanged = old.is_some_and(|old| old.body_digest == current.body_digest);
        current
    }

    pub(crate) fn reserve(&mut self, store: StoreAccess<'_>, expected: &ExpectedPrState) -> Result<()> {
        let e = &mut self.entry;
        e.head_sha = Some(self.head.clone());
        e.stage = IssueStage::Checking;
        e.waiting = Some(RUNNING.into());
        e.updated_at = Store::now_ts();
        ensure!(
            store.with(|s| s.queue_save_drive_expected(e, expected))?,
            "PR changed before CI dispatch"
        );
        Ok(())
    }
}
