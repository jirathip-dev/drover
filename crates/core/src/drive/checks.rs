use super::batch::BatchCheck;
use super::fix_check::Report;
use super::remote::{one_gate, where_ran, Finished, ReadingLab, Remote, Request};
use super::{
    file_har_findings_for_drive, record_failed_head, DriveReport, ExpectedPrState, RepoHost, Store, StoreAccess,
    WorktreeManager,
};
use crate::check_runner::Runner;
use crate::config::runners::RunnerName;
use crate::config::RepoConfig;
use crate::drive::slot::Slot;
use crate::model::notes::record_findings;
use crate::model::{AskRecord, HostPr, IssueStage, QueueEntry, RemotePass, RunnerSkip, RunningCheck};
use crate::process::{is_timeout, Clock, Stopped, TimedOut};
use crate::ratchet::check::{Outcome, Pr};
use anyhow::{ensure, Result};
use serde_json::json;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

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
    pub(crate) runner: RunnerName,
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
            heavy: cfg.heavy && cfg.command_pool.is_none() && check.runner.is_local(),
            overflow: check.overflow,
            runner: check.runner.name,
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
            runner: check.runner.name,
            batch: true,
        }
    }

    pub(super) fn holds(&self, repo: &str, issue: u64) -> bool {
        !self.batch && self.repo == repo && self.issue == issue
    }

    pub(super) fn runs_batch(&self, repo: &str, batch: &crate::records::batch::Batch) -> bool {
        self.batch && self.repo == repo && batch.members.iter().any(|m| m.commit == self.head)
    }

    pub(crate) fn shown(&self) -> RunningCheck {
        RunningCheck {
            repo: self.repo.clone(),
            issue: self.issue,
            pr: (!self.batch).then_some(self.pr),
            head_sha: self.head.clone(),
            runner: self.runner,
        }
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
const SKIP_SECS: i64 = 900;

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

pub(super) fn gatekeeper_in(command: &str) -> Option<String> {
    [crate::needs::gatekeeper_check_cmd(), "gatekeeper check".into()]
        .into_iter()
        .find(|tool| command.starts_with(tool))
}

pub(super) fn gate_invocation(
    cfg: &RepoConfig,
    configured: &str,
    head: &str,
    body_file: impl FnOnce() -> &'static str,
) -> String {
    let command = super::pr_body::gate_command(cfg, configured);
    if gatekeeper_in(&command).is_none() || command.contains("--pr-body") {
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
    Batch(Box<BatchCheck>),
}

impl Work {
    pub(crate) fn reservation(&self, cfg: &RepoConfig) -> Reservation {
        match self {
            Self::Pr(check) => Reservation::new(check, cfg),
            Self::Batch(check) => Reservation::batch(check, cfg),
        }
    }

    pub(crate) fn slots(&self) -> usize {
        match self {
            Self::Pr(check) => check.runner.settings.slots(),
            Self::Batch(check) => check.runner.settings.slots(),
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
    pub(crate) runner: Runner,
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
    failed_gates: Vec<String>,
    ratchet: Option<Outcome>,
    remote: Option<RemotePass>,
}

pub(crate) enum Ran {
    Done(Box<ResultAtHead>),
    NoCapacity,
    Held(Held),
}

pub(crate) enum Held {
    NotRun(String),
    Stopped,
    Here(RemotePass),
}

pub(crate) struct Watch<'a> {
    pub(crate) slot: Option<&'a File>,
    pub(crate) stop: &'a dyn Fn() -> bool,
}

pub(super) fn finishes(entry: &QueueEntry, head: &str, base: &str, body: &str) -> bool {
    let pass = entry.workflow.remote_pass.as_ref();
    pass.is_some_and(|p| p.head == head && p.base == base && p.body_digest == crate::check_runner::digest(body))
}

fn with_ratchet(outcome: &Outcome, tail: String) -> (bool, String) {
    if outcome.ran && !outcome.ok() {
        (false, format!("{tail}\n{}", outcome.report()))
    } else {
        (true, tail)
    }
}

fn gates(pass: &RemotePass) -> serde_json::Value {
    let here: Vec<_> = pass.here.iter().chain(&pass.left).collect();
    json!({"remote": pass.passed, "here": here})
}

fn verdict(
    pr: u64,
    head: &str,
    tail: &str,
    runner: RunnerName,
    remote: Option<&RemotePass>,
    failed_gates: Option<&[String]>,
) -> serde_json::Value {
    let mut data = match remote {
        Some(pass) => json!({
            "pr": pr, "head_sha": head, "tail": tail,
            "runner": pass.runner, "machine": pass.machine, "gates": gates(pass),
        }),
        None => json!({"pr": pr, "head_sha": head, "tail": tail, "runner": runner}),
    };
    if let (Some(fields), Some(failed)) = (data.as_object_mut(), failed_gates) {
        fields.insert("failed_gates".into(), json!(failed));
    }
    data
}

fn failure_message(cfg: &RepoConfig, command: &str, tail: &str) -> String {
    let command = cfg.scrub(command);
    format!("Check command `{command}` failed:\n```\n{}\n```", tail.trim())
}

pub(super) fn record_failure(entry: &mut QueueEntry, pr: u64, head: &str, message: &str, gates: &[String]) {
    record_failed_head(entry, head);
    record_findings(entry, Some(head), message);
    let round = entry.round;
    entry.workflow.record_failed_check(pr, round, gates);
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
        self.retry_wait(crate::heavy::commands::WAIT.into())
    }

    fn retry_wait(&self, wait: String) -> String {
        if self.retry {
            format!("{ERROR_WAIT}: {wait}")
        } else {
            wait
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

    fn finishing(&self, cfg: &RepoConfig) -> Option<&RemotePass> {
        let pass = self.entry.workflow.remote_pass.as_ref();
        pass.filter(|_| finishes(&self.entry, &self.head, &cfg.integration, &self.body))
    }

    pub(super) fn run_inline(
        &self,
        slots: Option<&Arc<Slot>>,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
    ) -> Result<Ran> {
        let slots = slots.filter(|_| !self.runner.is_local());
        let held = slots
            .map(|s| s.claim(Reservation::new(self, cfg), self.runner.settings.slots()))
            .transpose()?;
        let stop = || slots.is_some_and(|s| s.stopping());
        let watch = held.as_ref().map_or(
            Watch {
                slot: None,
                stop: &stop,
            },
            |held| held.watch(&stop),
        );
        self.run(cfg, store, worktrees, actor, Duration::ZERO, &watch)
    }

    pub(crate) fn run(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
        wait: Duration,
        watch: &Watch<'_>,
    ) -> Result<Ran> {
        if self.runner.is_local() {
            return match (self.run_here(cfg, store, worktrees, actor, wait), self.runner.limit()) {
                (Err(err), Some(limit)) if is_timeout(&err) => Ok(Ran::Held(Held::NotRun(TimedOut(limit).to_string()))),
                (ran, _) => ran,
            };
        }
        let limit = self.runner.limit().unwrap_or(Duration::MAX);
        let remote = Remote {
            request: Request {
                cwd: &self.cwd,
                head: &self.head,
                body: &self.body,
                command: &self.command,
            },
            runner: &self.runner,
            cfg,
            worktrees,
            slot: watch.slot,
            stop: watch.stop,
            clock: Clock::start(limit),
        };
        match remote.run() {
            Ok(Finished::Red(tail, failed, ran)) => Ok(Self::done(cfg, false, &tail, failed, None, ran)),
            Ok(Finished::Passed(pass, tail)) => self.after_remote(cfg, store, worktrees, actor, pass, &tail),
            Err(err) if err.downcast_ref::<Stopped>().is_some() => Ok(Ran::Held(Held::Stopped)),
            Err(err) if is_timeout(&err) => Ok(Ran::Held(Held::NotRun(TimedOut(limit).to_string()))),
            Err(err) => {
                let why: String = cfg.scrub(&format!("{err:#}")).chars().take(300).collect();
                Ok(Ran::Held(Held::NotRun(why)))
            }
        }
    }

    fn done(
        cfg: &RepoConfig,
        ok: bool,
        tail: &str,
        failed_gates: Vec<String>,
        ratchet: Option<Outcome>,
        remote: Option<RemotePass>,
    ) -> Ran {
        let mut tail = tail.to_string();
        if let Some(pass) = &remote {
            tail = format!("{tail}\n{}", where_ran(pass));
        }
        Ran::Done(Box::new(ResultAtHead {
            ok,
            tail: cfg.scrub(&tail),
            failed_gates,
            ratchet,
            remote,
        }))
    }

    fn after_remote(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
        pass: RemotePass,
        tail: &str,
    ) -> Result<Ran> {
        if !pass.left.is_empty() {
            return Ok(Ran::Held(Held::Here(pass)));
        }
        let bugs = store.with(|s| crate::ratchet::store::fixed_bug_issues(s, &self.entry.repo))?;
        let mut lab = worktrees.ratchet_lab(cfg, &self.cwd, bugs).map(|lab| ReadingLab {
            lab,
            must_measure: false,
        });
        let reading = lab.as_mut().map(ReadingLab::as_lab);
        let outcome = crate::ratchet::check::run_with_access(store, &self.part(), reading, actor)?;
        if lab.is_some_and(|l| l.must_measure) {
            return Ok(Ran::Held(Held::Here(pass)));
        }
        let (ok, tail) = with_ratchet(&outcome, tail.into());
        Ok(Self::done(cfg, ok, &tail, Vec::new(), Some(outcome), Some(pass)))
    }

    fn run_here(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
        wait: Duration,
    ) -> Result<Ran> {
        let mut env = cfg.lane_env();
        let permit = if let Some(pool) = &cfg.command_pool {
            let Some(permit) = pool.check(self.entry.issue, wait)? else {
                return Ok(Ran::NoCapacity);
            };
            permit.mark(&mut env);
            Some(permit)
        } else {
            None
        };
        let lease = permit.as_ref().map(crate::heavy::commands::Permit::lease);
        let remote = self.finishing(cfg);
        let command = remote.map_or_else(
            || self.command.clone(),
            |p| {
                p.left
                    .iter()
                    .map(|g| one_gate(&self.command, g))
                    .collect::<Vec<_>>()
                    .join(" &&\n")
            },
        );
        let clock = self.runner.limit().map(Clock::start);
        let left = || clock.as_ref().map(Clock::left).transpose();
        let once = || -> Result<_> {
            let report = Report::before(&self.cwd);
            let (ok, tail) = worktrees.run_checks_limited(&self.cwd, &command, &env, lease, left()?)?;
            let failed = if ok { Vec::new() } else { report.failed_gates(cfg) };
            Ok((ok, tail, failed))
        };
        let (mut ok, mut tail, mut failed) = if command.is_empty() {
            (true, String::new(), Vec::new())
        } else {
            once()?
        };
        for _ in 0..cfg.ci_flaky_retries {
            if ok {
                break;
            }
            (ok, tail, failed) = once()?;
        }
        let ratchet = if ok {
            let bugs = store.with(|s| crate::ratchet::store::fixed_bug_issues(s, &self.entry.repo))?;
            let mut lab = worktrees.ratchet_lab(cfg, &self.cwd, bugs);
            if let (Some(lab), Some(lease)) = (lab.as_deref_mut(), lease) {
                lab.hold_lease(lease.try_clone()?);
            }
            if let (Some(lab), Some(end)) = (lab.as_deref_mut(), clock.as_ref().and_then(Clock::end)) {
                lab.finish_by(end);
            }
            let outcome = crate::ratchet::check::run_with_access(store, &self.part(), lab.as_deref_mut(), actor)?;
            left()?;
            (ok, tail) = with_ratchet(&outcome, tail);
            Some(outcome)
        } else {
            None
        };
        Ok(Self::done(cfg, ok, &tail, failed, ratchet, remote.cloned()))
    }

    pub(crate) fn hold(&self, held: Held, entry: &mut QueueEntry) -> (&'static str, serde_json::Value) {
        let runner = self.runner.name;
        let (waiting, kind, data) = match held {
            Held::Stopped => (
                "checks stopped with drover, starting over".into(),
                "checks-stopped",
                json!({"runner": runner}),
            ),
            Held::NotRun(why) => {
                let now = Store::now_ts();
                let skips = &mut entry.workflow.runner_skips;
                skips.retain(|s| s.head == self.head && s.until > now && s.runner != runner);
                skips.push(RunnerSkip {
                    runner,
                    head: self.head.clone(),
                    until: now.saturating_add(SKIP_SECS),
                    why: why.clone(),
                });
                (
                    format!("check runner `{}` could not finish: {why}", runner.as_str()),
                    "checks-fallback",
                    json!({"runner": runner, "reason": why, "skip_secs": SKIP_SECS}),
                )
            }
            Held::Here(pass) => {
                let data = json!({"runner": runner, "machine": pass.machine, "gates": gates(&pass)});
                entry.workflow.remote_pass = Some(pass);
                (
                    "remote gates passed, the rest runs on this host".into(),
                    "checks-remote-pass",
                    data,
                )
            }
        };
        entry.waiting = Some(self.retry_wait(waiting));
        entry.updated_at = Store::now_ts();
        let mut data = data;
        if let Some(map) = data.as_object_mut() {
            map.insert("pr".into(), json!(self.pr));
            map.insert("head_sha".into(), json!(self.head));
        }
        (kind, data)
    }

    pub(crate) fn hold_running(&self, held: Held, store: StoreAccess<'_>, actor: &str) -> Result<()> {
        let expected = ExpectedPrState::from_entry(&self.entry);
        let (repo, issue) = (&self.entry.repo, self.entry.issue);
        store.with(|s| {
            let mut event = None;
            let edit = |entry: &mut QueueEntry| event = Some(self.hold(held, entry));
            let saved = s.queue_edit_check_wait(repo, issue, &expected, RUNNING, edit)?;
            if let Some((kind, data)) = event.filter(|_| saved) {
                s.append_event(repo, Some(issue), kind, actor, &data)?;
            }
            Ok(())
        })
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
            let delivered = file_har_findings_for_drive(
                part.repo,
                cfg,
                store,
                host,
                &outcome.network_findings,
                actor,
                report,
                opened,
            );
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
        let law_waiting = match &result.ratchet {
            Some(outcome) => self.deliver(cfg, store, host, outcome, actor, opened, report)?,
            None => false,
        };
        let ResultAtHead {
            ok,
            tail,
            failed_gates,
            remote,
            ..
        } = result;
        let checked_input = (cfg.provider == crate::config::ProviderKind::Anvil).then(|| self.failure(cfg));
        let Self {
            mut entry,
            pr,
            head,
            command,
            runner,
            ..
        } = self;
        entry.workflow.failed_input = checked_input.clone().filter(|_| !ok);
        entry.workflow.checked_input = checked_input;
        let state = if ok { "success" } else { "failure" };
        let desc = if ok { "checks passed" } else { "checks failed" };
        if ok {
            entry.workflow.failed_check = None;
        } else {
            let message = failure_message(cfg, &command, &tail);
            record_failure(&mut entry, pr, &head, &message, &failed_gates);
        }
        entry.stage = IssueStage::Checking;
        entry.head_sha = Some(head.clone());
        entry.workflow.heavy_bypasses = 0;
        entry.workflow.forget_runners();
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
            let failed = (!ok).then_some(failed_gates.as_slice());
            let data = verdict(pr, &head, &tail, runner.name, remote.as_ref(), failed);
            let kind = if ok { "checks-pass" } else { "checks-fail" };
            store.with(|s| s.append_event(&entry.repo, Some(entry.issue), kind, actor, &data))?;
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
            body_digest: crate::check_runner::digest(&self.body),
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
