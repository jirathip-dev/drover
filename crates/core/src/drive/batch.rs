mod form;
mod land;
mod tree;

pub(crate) use form::Pool;
pub(crate) use tree::{BatchTree, DIR};

use super::checks::{gate_invocation, record_failure, Reservation, Work};
use super::fix_check::Report;
use super::stuck_merge::UNCONFIRMED_SECS;
use super::{pr_body, DriveReport, DriveTurn, LaneCtx, PrSnapshot, RepoHost, WorktreeManager};
use crate::check_runner::Runner;
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store, StoreAccess};
use crate::heavy::{HeavySlots, HEAVY_WAIT};
use crate::host::MergeDeferred;
use crate::model::{
    AloneCode, BatchMark, BatchPeer, BatchPlace, BatchState, ChecksAlone, HostPr, IssueStage, QueueEntry,
};
use crate::process::{is_timeout, Clock, TimedOut};
use crate::ratchet::check::{run_guards, run_with_access, Lab, Pr};
use crate::repo_ctx::RepoConventions;
use anyhow::{anyhow, ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};

pub(crate) const BRANCH_PREFIX: &str = "drover/batch-";
pub(crate) const LANDED_TITLE: &str = "MERGED via #";
pub(crate) const MEMBER_WAIT: &str = "(in batch ";
pub(crate) const RETRYING: &str = "hit a host error, retrying";
const RUNNING: &str = "checks running";
const MAX_ERRORS: u32 = 5;
const RETRY_SECS: i64 = 60;
const BODY_CHARS: usize = 50_000;
const WHY_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Phase {
    Checking,
    Landing,
    Settling,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Member {
    pub(crate) issue: u64,
    pub(crate) pr: u64,
    pub(crate) head: String,
    pub(crate) branch: String,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) commit: String,
    #[serde(default)]
    guarded: bool,
    #[serde(default)]
    commented: bool,
    #[serde(default)]
    close_failed: bool,
    #[serde(default)]
    done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Batch {
    pub(crate) repo: String,
    pub(crate) id: String,
    pub(crate) base: String,
    pub(crate) members: Vec<Member>,
    pub(crate) phase: Phase,
    good: usize,
    bad: Option<usize>,
    log: String,
    #[serde(default)]
    measured: bool,
    #[serde(default)]
    failed_gates: Vec<String>,
    pr: Option<u64>,
    errors: u32,
    retry_at: i64,
    tree_checked: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Check(usize),
    Culprit(usize),
    Land,
}

impl Batch {
    fn step(&self) -> Step {
        match self.bad {
            None if self.good == self.members.len() => Step::Land,
            None => Step::Check(self.members.len()),
            Some(bad) if bad <= self.good.saturating_add(1) => Step::Culprit(bad.saturating_sub(1)),
            Some(bad) => Step::Check(self.good.midpoint(bad)),
        }
    }

    pub(crate) fn active(&self) -> bool {
        matches!(self.phase, Phase::Checking | Phase::Landing)
    }

    fn paused(&self) -> bool {
        self.retry_at > Store::now_ts()
    }

    fn needs_worker(&self) -> bool {
        self.active() && (matches!(self.step(), Step::Check(_)) || self.paused())
    }

    fn work(&self) -> &'static str {
        if self.step() == Step::Land {
            "landing"
        } else {
            "batch check"
        }
    }

    fn state(&self, note: &str) -> BatchState {
        if note.starts_with(RUNNING) {
            BatchState::Checking
        } else if self.phase == Phase::Landing || self.step() == Step::Land {
            BatchState::Landing
        } else {
            BatchState::Waiting
        }
    }

    pub(crate) fn lands(&self, issue: u64) -> bool {
        matches!(self.phase, Phase::Landing | Phase::Settling) && self.members.iter().any(|m| m.issue == issue)
    }

    fn holds(&self, issue: u64) -> bool {
        self.active() && self.members.iter().any(|m| m.issue == issue)
    }

    pub(super) fn requeue(&self, remaining: &mut std::collections::VecDeque<u64>) {
        remaining.retain(|n| !self.holds(*n));
        for m in self.members.iter().rev() {
            remaining.push_front(m.issue);
        }
    }

    fn head(&self, count: usize) -> Result<&str> {
        self.members
            .get(count.saturating_sub(1))
            .map(|m| m.commit.as_str())
            .ok_or_else(|| anyhow!("batch {} has no member {count}", self.id))
    }

    fn branch(&self) -> Result<String> {
        let head = self.head(self.members.len())?;
        Ok(format!("{BRANCH_PREFIX}{}", short(head)))
    }

    fn wait_text(&self, issue: u64, note: &str) -> String {
        let peers = numbers(self.members.iter().map(|m| m.issue).filter(|n| *n != issue));
        if peers.is_empty() {
            format!("{note} {MEMBER_WAIT}{})", self.id)
        } else {
            format!("{note} {MEMBER_WAIT}{} with {peers})", self.id)
        }
    }

    fn pr_text(&self) -> Result<(String, String)> {
        let title = format!("batch: {}", numbers(self.members.iter().map(|m| m.issue)));
        Ok((title, self.body(self.members.len())?))
    }

    fn body(&self, count: usize) -> Result<String> {
        let head = self.head(count)?;
        let members: Vec<&Member> = self.members.iter().take(count).collect();
        let list: String = members
            .iter()
            .map(|m| format!("- #{} in PR #{} at `{}`: {}\n", m.issue, m.pr, m.head, m.title))
            .collect();
        let closes: String = members.iter().map(|m| format!("Closes #{}\n", m.issue)).collect();
        let room = BODY_CHARS.checked_div(count).unwrap_or(BODY_CHARS);
        let notes: String = members.iter().map(|m| member_notes(m, room)).collect();
        Ok(format!(
            "Batch of {count} reviewed pull requests on `{}`.\n\nChecked head: `{head}`\n\n{list}\n{closes}\n\
             ## For humans\n\n\
             This lands {count} pull requests together.\n\
             Each one passed its own review first.\n\
             The checks ran once on all of them combined, at the head named above.\n{notes}",
            self.base
        ))
    }
}

fn member_notes(member: &Member, room: usize) -> String {
    let mut skipping = false;
    let kept: Vec<&str> = member
        .body
        .lines()
        .filter(|line| {
            if line.starts_with("## ") {
                skipping = line.trim().eq_ignore_ascii_case("## for humans");
            }
            !skipping
        })
        .collect();
    let text: String = kept.join("\n").trim().chars().take(room).collect();
    if text.is_empty() {
        return String::new();
    }
    format!("\n## From PR #{}\n\n{text}\n", member.pr)
}

pub(crate) fn is_batch_leftover(pr: &HostPr) -> bool {
    pr.head_branch.starts_with(BRANCH_PREFIX) || pr.title.starts_with(LANDED_TITLE)
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn numbers(issues: impl Iterator<Item = u64>) -> String {
    issues.map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")
}

fn save_member(store: &Store, repo: &str, issue: u64, edit: impl FnOnce(&mut QueueEntry)) -> Result<bool> {
    let Some(fresh) = store.queue_get(repo, issue)? else {
        return Ok(false);
    };
    if fresh.stage.is_terminal() {
        return Ok(false);
    }
    let mut entry = fresh.clone();
    edit(&mut entry);
    if entry == fresh {
        return Ok(false);
    }
    entry.updated_at = Store::now_ts();
    store.queue_save_drive_in_tx(&fresh, &entry, &ExpectedPrState::from_entry(&fresh), false)
}

fn show(store: &Store, batch: &Batch, note: &str) -> Result<()> {
    let state = batch.state(note);
    let peer = |m: &Member| BatchPeer {
        issue: m.issue,
        pr: m.pr,
    };
    for m in &batch.members {
        let text = batch.wait_text(m.issue, note);
        save_member(store, &batch.repo, m.issue, |e| {
            if !matches!(e.stage, IssueStage::Parked | IssueStage::WaitingAsk) {
                e.stage = IssueStage::Checking;
                e.waiting = Some(text);
            }
            let old = e.workflow.batch.take();
            let since = old.filter(|p| p.id == batch.id && p.state == state).map(|p| p.since);
            e.workflow.batch_mark = None;
            e.workflow.batch = Some(BatchPlace {
                id: batch.id.clone(),
                state,
                since: since.unwrap_or_else(Store::now_ts),
                members: batch.members.iter().map(peer).collect(),
            });
        })?;
    }
    Ok(())
}

fn release(store: &Store, repo: &str, members: &[Member]) -> Result<()> {
    for m in members {
        save_member(store, repo, m.issue, |e| {
            if e.waiting.as_deref().is_some_and(|w| w.contains(MEMBER_WAIT)) {
                e.waiting = None;
            }
            e.workflow.batch = None;
        })?;
    }
    Ok(())
}

fn record_left_out(store: &Store, repo: &str, actor: &str, m: &Member, why: &ChecksAlone) -> Result<()> {
    if store.batch_left_out(repo, m.issue, &m.head, &why.reason)? {
        return Ok(());
    }
    let data = json!({"pr": m.pr, "head_sha": m.head, "code": why.code, "reason": why.reason});
    store
        .append_event(repo, Some(m.issue), "batch-left-out", actor, &data)
        .map(|_| ())
}

fn check_alone(
    store: &Store,
    repo: &str,
    actor: &str,
    m: &Member,
    why: &ChecksAlone,
    base: Option<&str>,
) -> Result<()> {
    save_member(store, repo, m.issue, |e| {
        e.workflow.batch_mark = Some(BatchMark {
            base: base.map(String::from),
            ..BatchMark::alone(&m.head, why.clone())
        });
    })?;
    record_left_out(store, repo, actor, m, why)
}

fn one_line(why: &str) -> String {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    why.chars().take(WHY_CHARS).collect()
}

pub(crate) struct BatchCheck {
    pub(crate) repo: String,
    pub(crate) id: String,
    pub(crate) lead: u64,
    pub(crate) head: String,
    base: String,
    members: Vec<Member>,
    measured: bool,
    gate_body: Option<String>,
    count: usize,
    pub(crate) cwd: PathBuf,
    command: String,
    pub(crate) overflow: bool,
    pub(crate) runner: Runner,
}

pub(crate) enum Verdict {
    Green,
    Red(String, Vec<String>),
    HostError(String),
    LeftOut(Vec<(Member, ChecksAlone)>),
}

impl Verdict {
    fn word(&self) -> &'static str {
        match self {
            Self::Green => "passed",
            Self::Red(..) => "failed",
            Self::HostError(_) => "hit a host error",
            Self::LeftOut(_) => "left PRs out",
        }
    }
}

/// How one check command ended. `code` is `None` when a signal killed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    pub code: Option<i32>,
    pub tail: String,
}

const HOST_FAULTS: [&str; 5] = [
    "No space left on device",
    "(os error 28)",
    "ENOSPC",
    "Disk quota exceeded",
    "Too many open files",
];
const KILLED_CODES: [i32; 5] = [129, 130, 137, 141, 143];

fn host_fault(run: &CheckRun, cwd: &Path) -> Option<String> {
    let Some(code) = run.code else {
        return Some("the check was killed by a signal".into());
    };
    if KILLED_CODES.contains(&code) {
        return Some(format!("the check was killed (exit {code})"));
    }
    if !cwd.is_dir() {
        return Some("the check's worktree disappeared".into());
    }
    let missing = |l: &str| {
        l.contains("No such file or directory")
            && ((l.contains(crate::needs::GATE_DIR) && l.contains(".log")) || l.contains("sccache"))
    };
    run.tail
        .lines()
        .find(|l| HOST_FAULTS.iter().any(|f| l.contains(f)) || missing(l))
        .map(|l| l.trim().to_string())
}

impl BatchCheck {
    pub(crate) fn run(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
        wait: std::time::Duration,
    ) -> Result<Option<Verdict>> {
        match (self.run_within(cfg, store, worktrees, actor, wait), self.runner.limit()) {
            (Err(err), Some(limit)) if is_timeout(&err) => Ok(Some(Verdict::HostError(TimedOut(limit).to_string()))),
            (ran, _) => ran,
        }
    }

    fn run_within(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
        wait: std::time::Duration,
    ) -> Result<Option<Verdict>> {
        let tree = worktrees
            .batch_tree()
            .ok_or_else(|| anyhow!("no scratch worktree support"))?;
        let mut env = cfg.lane_env();
        let permit = match &cfg.command_pool {
            Some(pool) => match pool.check(self.lead, wait)? {
                Some(permit) => {
                    permit.mark(&mut env);
                    Some(permit)
                }
                None => return Ok(None),
            },
            None => None,
        };
        let lease = permit.as_ref().map(crate::heavy::commands::Permit::lease);
        let clock = self.runner.limit().map(Clock::start);
        let guards = Guards {
            check: self,
            cfg,
            store,
            worktrees,
            tree,
            actor,
            lease,
            clock: clock.as_ref(),
        };
        let left_out = guards.members()?;
        if !left_out.is_empty() {
            return Ok(Some(Verdict::LeftOut(left_out)));
        }
        let mut tail = String::new();
        let mut failed = Vec::new();
        for _ in 0..=cfg.ci_flaky_retries.max(1) {
            let left = clock.as_ref().map(Clock::left).transpose()?;
            let report = Report::before(&self.cwd);
            let run = tree.check(&self.cwd, &self.command, &env, lease, left)?;
            if run.code == Some(0) {
                return guards.combined().map(Some);
            }
            if let Some(fault) = host_fault(&run, &self.cwd) {
                return Ok(Some(Verdict::HostError(cfg.scrub(&fault))));
            }
            tail = run.tail;
            failed = report.failed_gates(cfg);
        }
        Ok(Some(Verdict::Red(cfg.scrub(&tail), failed)))
    }

    pub(crate) fn defer_capacity(&self, store: StoreAccess<'_>) -> Result<()> {
        store.with(|s| {
            s.in_immediate_tx(|s| match s.batch_get(&self.repo, &self.id)? {
                Some(batch) if batch.active() => show(s, &batch, crate::heavy::commands::WAIT),
                _ => Ok(()),
            })
        })
    }

    pub(crate) fn publish(&self, verdict: Verdict, store: StoreAccess<'_>, actor: &str) -> Result<bool> {
        store.with(|s| {
            s.in_immediate_tx(|s| {
                let Some(mut batch) = s.batch_get(&self.repo, &self.id)?.filter(|b| {
                    b.phase == Phase::Checking
                        && b.step() == Step::Check(self.count)
                        && b.head(self.count).is_ok_and(|h| h == self.head)
                }) else {
                    s.append_event(&self.repo, None, "batch-stale", actor, &self.event())?;
                    return Ok(false);
                };
                let mut data = self.event();
                let (kind, field, value) = match verdict {
                    Verdict::LeftOut(out) => {
                        self.leave_out(s, &batch, &out, actor)?;
                        return Ok(true);
                    }
                    Verdict::Green => {
                        batch.good = self.count;
                        batch.measured = true;
                        batch.settled_check(s)?;
                        ("batch-checks-pass", "of", json!(batch.members.len()))
                    }
                    Verdict::Red(tail, failed) => {
                        batch.bad = Some(self.count);
                        batch.measured = true;
                        batch.log.clone_from(&tail);
                        if let Some(fields) = data.as_object_mut() {
                            fields.insert("failed_gates".into(), json!(failed));
                        }
                        batch.failed_gates = failed;
                        batch.settled_check(s)?;
                        ("batch-checks-fail", "tail", json!(tail))
                    }
                    Verdict::HostError(why) => {
                        batch.host_error(&why, 0, s)?;
                        ("batch-error", "error", json!(why))
                    }
                };
                if let Some(fields) = data.as_object_mut() {
                    fields.insert(field.into(), value);
                }
                s.batch_put(&batch)?;
                s.append_event(&self.repo, None, kind, actor, &data)?;
                Ok(true)
            })
        })
    }

    fn leave_out(&self, s: &Store, batch: &Batch, out: &[(Member, ChecksAlone)], actor: &str) -> Result<()> {
        release(s, &self.repo, &batch.members)?;
        for (m, why) in out {
            check_alone(s, &self.repo, actor, m, why, None)?;
        }
        s.batch_delete(&self.repo, &self.id)?;
        let alone = numbers(out.iter().map(|(m, _)| m.issue));
        let issues: Vec<_> = batch.members.iter().map(|m| m.issue).collect();
        let data = json!({"batch": self.id, "reason": format!("checked alone: {alone}"), "issues": issues});
        s.append_event(&self.repo, None, "batch-dissolved", actor, &data)?;
        Ok(())
    }

    fn write_body(&self) -> Result<()> {
        let Some(body) = &self.gate_body else {
            return Ok(());
        };
        let mut warnings = Vec::new();
        let file = pr_body::Sync::Unchanged.write_gate_file(&self.cwd, body, &mut warnings);
        ensure!(
            warnings.is_empty() && self.command.contains(file),
            "the batch PR body was not written: {}",
            warnings.join("; ")
        );
        Ok(())
    }

    pub(crate) fn event(&self) -> serde_json::Value {
        json!({"batch": self.id, "head_sha": self.head, "prs": self.count})
    }
}

struct Guards<'a> {
    check: &'a BatchCheck,
    cfg: &'a RepoConfig,
    store: StoreAccess<'a>,
    worktrees: &'a dyn WorktreeManager,
    tree: &'a dyn BatchTree,
    actor: &'a str,
    lease: Option<&'a std::fs::File>,
    clock: Option<&'a Clock>,
}

impl Guards<'_> {
    fn lab(&self) -> Result<Option<Box<dyn Lab>>> {
        let repo = &self.check.repo;
        let bugs = self.store.with(|s| crate::ratchet::store::fixed_bug_issues(s, repo))?;
        let Some(mut lab) = self.worktrees.ratchet_lab(self.cfg, &self.check.cwd, bugs) else {
            return Ok(None);
        };
        if let Some(lease) = self.lease {
            lab.hold_lease(lease.try_clone()?);
        }
        if let Some(end) = self.clock.and_then(Clock::end) {
            lab.finish_by(end);
        }
        Ok(Some(lab))
    }

    fn in_time(&self) -> Result<()> {
        self.clock.map(Clock::left).transpose().map(|_| ())
    }

    fn scrubbed(&self, why: &ChecksAlone) -> ChecksAlone {
        ChecksAlone::new(why.code, one_line(&self.cfg.scrub(&why.reason)))
    }

    fn members(&self) -> Result<Vec<(Member, ChecksAlone)>> {
        let check = self.check;
        let mut left_out = Vec::new();
        if check.measured || !check.members.iter().any(|m| m.guarded) {
            return Ok(left_out);
        }
        for m in check.members.iter().filter(|m| m.guarded) {
            self.tree.switch(self.cfg, &check.cwd, &m.head)?;
            let pr = Pr {
                repo: &check.repo,
                issue: m.issue,
                head_sha: &m.head,
                body: &m.body,
            };
            let outcome = run_with_access(self.store, &pr, self.lab()?.as_deref_mut(), self.actor)?;
            self.in_time()?;
            left_out.extend(outcome.checks_alone().map(|why| (m.clone(), self.scrubbed(&why))));
        }
        self.tree.switch(self.cfg, &check.cwd, &check.head)?;
        check.write_body()?;
        Ok(left_out)
    }

    fn combined(&self) -> Result<Verdict> {
        let Some(mut lab) = self.lab()? else {
            return Ok(Verdict::Green);
        };
        let outcome = run_guards(lab.as_mut(), &self.check.base, &self.check.head);
        self.in_time()?;
        if !outcome.refusals.is_empty() {
            return Ok(Verdict::Red(self.cfg.scrub(&outcome.report()), Vec::new()));
        }
        Ok(outcome.checks_alone().map_or(Verdict::Green, |why| {
            let why = self.scrubbed(&why);
            Verdict::LeftOut(self.check.members.iter().map(|m| (m.clone(), why.clone())).collect())
        }))
    }
}

impl Batch {
    fn settled_check(&mut self, store: &Store) -> Result<()> {
        self.errors = 0;
        self.retry_at = 0;
        show(store, self, "checks finished")
    }

    fn host_error(&mut self, why: &str, least_secs: i64, store: &Store) -> Result<()> {
        self.errors = self.errors.saturating_add(1);
        let backoff = RETRY_SECS
            .saturating_mul(1_i64 << self.errors.saturating_sub(1).min(6))
            .max(least_secs);
        self.retry_at = Store::now_ts().saturating_add(backoff);
        let why = one_line(why);
        let note = format!(
            "{} {RETRYING} in {backoff}s (try {} of {MAX_ERRORS}): {why}",
            self.work(),
            self.errors
        );
        show(store, self, &note)
    }
}

pub(super) enum Admit {
    Run(bool),
    Wait,
    Requeue,
}

pub(super) struct BatchCtx<'a> {
    pub(super) lane: &'a LaneCtx<'a>,
    pub(super) host: &'a dyn RepoHost,
    pub(super) worktrees: &'a dyn WorktreeManager,
    pub(super) actor: &'a str,
}

impl BatchCtx<'_> {
    fn repo(&self) -> &str {
        self.lane.repo_name
    }

    fn cfg(&self) -> &RepoConfig {
        self.lane.cfg
    }

    fn tx<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        self.lane.store.with(|s| s.in_immediate_tx(f))
    }

    fn tree(&self) -> Result<&dyn BatchTree> {
        self.worktrees
            .batch_tree()
            .ok_or_else(|| anyhow!("no scratch worktree support"))
    }

    fn ci_hold(&self, issue: u64, pr: &HostPr) -> Result<Option<String>> {
        use crate::ci_guard::{ci_edit, CiEdit};
        let cwd = self.worktrees.issue_worktree(self.repo(), self.cfg(), issue);
        let edit = ci_edit(
            self.lane.store,
            self.cfg(),
            cwd.as_deref(),
            self.host,
            self.repo(),
            issue,
            pr,
        )?;
        Ok(match edit {
            CiEdit::Clear => None,
            CiEdit::Rejected(files) | CiEdit::Unapproved(files) => {
                Some(format!("edits CI/policy files without owner approval ({files})"))
            }
        })
    }

    fn event(&self, s: &Store, issue: Option<u64>, kind: &str, data: &serde_json::Value) -> Result<()> {
        s.append_event(self.repo(), issue, kind, self.actor, data).map(|_| ())
    }

    pub(super) fn holding(&self, issue: u64) -> Result<Option<Batch>> {
        let found = self.lane.store.with(|s| s.batches(self.repo()))?;
        Ok(found.into_iter().find(|b| b.holds(issue)))
    }

    fn first_in_line(&self) -> Result<Option<Batch>> {
        let found = self.lane.store.with(|s| s.batches(self.repo()))?;
        Ok(found.into_iter().find(Batch::needs_worker))
    }

    pub(super) fn holds_worker(&self) -> Result<bool> {
        Ok(self.first_in_line()?.is_some())
    }

    pub(super) fn holds_merges(&self, running: &[Reservation]) -> Result<Option<String>> {
        let batch = self
            .first_in_line()?
            .filter(|b| b.good > 0 || b.bad.is_some() || running.iter().any(|r| r.runs_batch(self.repo(), b)));
        Ok(batch.map(|b| format!("waiting for batch {} to finish", b.id)))
    }

    pub(super) fn note(&self, batch: &Batch, note: &str) -> Result<()> {
        self.tx(|s| show(s, batch, note))
    }

    fn check_command(&self, cwd: &Path) -> Option<String> {
        RepoConventions::load(cwd).resolve_check_cmd(self.cfg().check_cmd.as_deref(), cwd)
    }

    pub(super) fn try_form(
        &self,
        issue: u64,
        peers: &std::collections::VecDeque<u64>,
        pool: &Pool<'_>,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
    ) -> bool {
        self.form(issue, peers, pool, prs, report).unwrap_or_else(|err| {
            let why = self.cfg().scrub(&format!("{err:#}"));
            report
                .actions
                .push(format!("{}: no batch this tick: {why}", self.repo()));
            true
        })
    }

    pub(super) fn admit(
        &self,
        batch: &Batch,
        issue: u64,
        turn: &mut DriveTurn,
        heavy: Option<&mut HeavySlots>,
        disk_wait: &mut dyn FnMut() -> Option<String>,
        report: &mut DriveReport,
    ) -> Result<Admit> {
        let lead = batch.members.first().is_some_and(|m| m.issue == issue);
        let due = batch.phase == Phase::Checking && matches!(batch.step(), Step::Check(_)) && !batch.paused();
        if !lead || !due {
            return Ok(Admit::Wait);
        }
        if turn.checking.iter().any(|c| c.runs_batch(self.repo(), batch)) {
            return Ok(Admit::Wait);
        }
        if turn.offers.local_busy() {
            self.note(batch, &turn.offers.wait_reason(true))?;
            return Ok(Admit::Wait);
        }
        if !turn.check_pass {
            turn.deferred_checks.push_back(issue);
            return Ok(Admit::Wait);
        }
        if heavy.as_deref().is_some_and(|slots| !slots.can_run_check()) {
            turn.waiting.heavy = true;
            self.note(batch, HEAVY_WAIT)?;
            return Ok(Admit::Wait);
        }
        if let Some(reason) = heavy.as_ref().and_then(|_| disk_wait()) {
            self.note(batch, &reason)?;
            return Ok(Admit::Wait);
        }
        match self.stale(batch) {
            Ok(None) => Ok(Admit::Run(heavy.is_some_and(HeavySlots::record_check_run))),
            Ok(Some(why)) => {
                self.dissolve(batch, &why, false, report)?;
                Ok(Admit::Requeue)
            }
            Err(err) => {
                self.host_trouble(batch, &err)?;
                Ok(Admit::Wait)
            }
        }
    }

    pub(super) fn dispatch(
        &self,
        batch: &Batch,
        overflow: bool,
        turn: &mut DriveTurn,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let check = match self.prepare_check(batch, overflow, turn.offers.local(), report) {
            Ok(check) => check,
            Err(err) => return self.host_trouble(batch, &err).map(|()| false),
        };
        if turn.background {
            turn.request = Some(Work::Batch(Box::new(check)));
            return Ok(false);
        }
        let store = self.lane.store;
        store.with(|s| self.event(s, None, "batch-checks-started", &check.event()))?;
        match check.run(self.cfg(), store, self.worktrees, self.actor, std::time::Duration::ZERO) {
            Ok(Some(verdict)) => {
                let kind = verdict.word();
                let left_out = matches!(verdict, Verdict::LeftOut(_));
                let published = check.publish(verdict, store, self.actor)?;
                if published {
                    report
                        .actions
                        .push(format!("{}: batch {} checks {kind}", self.repo(), batch.id));
                }
                let form_again = published && left_out;
                turn.batch_tried &= !form_again;
                Ok(form_again)
            }
            Ok(None) => check.defer_capacity(store).map(|()| false),
            Err(err) => self.host_trouble(batch, &err).map(|()| false),
        }
    }

    fn prepare_check(
        &self,
        batch: &Batch,
        overflow: bool,
        runner: Runner,
        report: &mut DriveReport,
    ) -> Result<BatchCheck> {
        let Step::Check(count) = batch.step() else {
            anyhow::bail!("batch {} needs no check", batch.id);
        };
        let head = batch.head(count)?.to_string();
        let cwd = self.tree()?.checkout(self.repo(), self.cfg(), &head)?;
        let configured = self
            .check_command(&cwd)
            .ok_or_else(|| anyhow!("no check command at {}", short(&head)))?;
        let body = batch.body(count)?;
        let mut warnings = Vec::new();
        let mut writes_body = false;
        let command = gate_invocation(self.cfg(), &configured, &head, || {
            writes_body = true;
            pr_body::Sync::Unchanged.write_gate_file(&cwd, &body, &mut warnings)
        });
        let id = &batch.id;
        report.actions.extend(
            warnings
                .into_iter()
                .map(|w| format!("{}: batch {id} PR body: {w}", self.repo())),
        );
        let total = batch.members.len();
        let note = if count == total {
            RUNNING.to_string()
        } else {
            format!("{RUNNING} on {count} of {total} PRs to find the failing one")
        };
        self.note(batch, &note)?;
        report.actions.push(format!(
            "{}: queued checks for batch {id} ({count} of {total} PRs)",
            self.repo()
        ));
        Ok(BatchCheck {
            repo: self.repo().to_string(),
            id: id.clone(),
            lead: batch.members.first().map_or(0, |m| m.issue),
            head,
            base: batch.base.clone(),
            members: batch.members.clone(),
            measured: batch.measured,
            gate_body: writes_body.then_some(body),
            count,
            cwd,
            command,
            overflow,
            runner,
        })
    }

    pub(super) fn host_trouble(&self, batch: &Batch, error: &anyhow::Error) -> Result<()> {
        let why = self.cfg().scrub(&format!("{error:#}"));
        let least_secs = if error.is::<MergeDeferred>() {
            UNCONFIRMED_SECS
        } else {
            0
        };
        self.tx(|s| {
            let Some(mut fresh) = s.batch_get(self.repo(), &batch.id)?.filter(Batch::active) else {
                return Ok(());
            };
            fresh.host_error(&why, least_secs, s)?;
            s.batch_put(&fresh)?;
            self.event(s, None, "batch-error", &json!({"batch": batch.id, "error": why}))
        })
    }

    fn blame(&self, batch: &mut Batch, index: usize, report: &mut DriveReport) -> Result<()> {
        let Some(culprit) = batch.members.get(index).cloned() else {
            anyhow::bail!("batch {} has no member {index}", batch.id);
        };
        let rest = batch.members.split_off(index);
        let under = numbers(batch.members.iter().map(|m| m.issue));
        let context = if under.is_empty() {
            format!("on top of `{}`", self.cfg().integration)
        } else {
            format!(
                "on top of `{}` with {under}, which passed without this PR and land first. Merge `origin/{}` to see the \
                 failure on this branch",
                self.cfg().integration,
                self.cfg().integration
            )
        };
        let findings = format!(
            "The combined check of batch {} failed once this PR was added {context}:\n```\n{}\n```",
            batch.id,
            batch.log.trim()
        );
        batch.bad = None;
        batch.phase = Phase::Landing;
        let id = batch.id.clone();
        self.tx(|s| {
            release(s, self.repo(), &rest)?;
            save_member(s, self.repo(), culprit.issue, |e| {
                if e.head_sha.as_deref() != Some(culprit.head.as_str()) {
                    return;
                }
                e.workflow.batch_mark = Some(BatchMark::culprit(&culprit.head, &id));
                e.waiting = Some(format!("checks failed in batch {id}"));
                record_failure(e, culprit.pr, &culprit.head, &findings, &batch.failed_gates);
            })?;
            self.event(
                s,
                Some(culprit.issue),
                "batch-culprit",
                &json!({"batch": id, "pr": culprit.pr, "head_sha": culprit.head, "after": batch.members.iter()
                    .map(|m| m.issue).collect::<Vec<_>>(), "tail": batch.log}),
            )?;
            if batch.members.is_empty() {
                s.batch_delete(self.repo(), &id)
            } else {
                s.batch_put(batch)
            }
        })?;
        report.actions.push(format!(
            "{}#{}: PR #{} failed the checks of batch {id}",
            self.repo(),
            culprit.issue,
            culprit.pr
        ));
        Ok(())
    }

    fn dissolve(&self, batch: &Batch, why: &str, alone: bool, report: &mut DriveReport) -> Result<()> {
        let landing = batch.step() == Step::Land;
        let alone = alone || landing && batch.errors > 0;
        self.tx(|s| {
            release(s, self.repo(), &batch.members)?;
            if alone {
                let why = ChecksAlone::new(AloneCode::Error, one_line(why));
                for m in &batch.members {
                    check_alone(s, self.repo(), self.actor, m, &why, None)?;
                }
            }
            self.event(
                s,
                None,
                "batch-dissolved",
                &json!({"batch": batch.id, "reason": why,
                    "issues": batch.members.iter().map(|m| m.issue).collect::<Vec<_>>()}),
            )?;
            if !landing {
                return s.batch_delete(self.repo(), &batch.id);
            }
            s.batch_put(&Batch {
                phase: Phase::Dropped,
                ..batch.clone()
            })
        })?;
        report
            .actions
            .push(format!("{}: batch {} dissolved: {why}", self.repo(), batch.id));
        Ok(())
    }

    pub(super) fn advance(&self, running: &[Reservation], report: &mut DriveReport) -> Result<bool> {
        let batches = self.lane.store.with(|s| s.batches(self.repo()))?;
        let any = !batches.is_empty();
        for mut batch in batches {
            let counted = !batch.paused() && !running.iter().any(|r| r.runs_batch(self.repo(), &batch));
            if let Err(err) = self.advance_one(&mut batch, report) {
                let why = self.cfg().scrub(&format!("{err:#}"));
                report.actions.push(format!(
                    "{}: batch {} waits for the next tick: {why}",
                    self.repo(),
                    batch.id
                ));
                if counted && batch.active() {
                    self.host_trouble(&batch, &err)?;
                }
            }
        }
        Ok(any)
    }

    fn advance_one(&self, batch: &mut Batch, report: &mut DriveReport) -> Result<()> {
        match batch.phase {
            Phase::Settling => return self.settle(batch, report),
            Phase::Dropped => return self.retire(batch, report),
            Phase::Checking | Phase::Landing => {}
        }
        let spent = batch.errors >= MAX_ERRORS;
        if let Some(n) = batch.pr {
            match self.host.get_pr(n) {
                Ok(pr) if pr.state.eq_ignore_ascii_case("merged") => return self.landed(batch, n, report),
                Ok(pr) if !pr.state.eq_ignore_ascii_case("open") => {
                    return self.dissolve(batch, &format!("batch PR #{n} was closed"), true, report);
                }
                Err(err) if !spent => return Err(err),
                _ => {}
            }
        }
        if spent {
            let why = format!("{} failed {MAX_ERRORS} times on host errors", batch.work());
            return self.dissolve(batch, &why, true, report);
        }
        if batch.pr.is_none() && self.cfg().batch_limit().is_none() {
            return self.dissolve(batch, "batching is off", false, report);
        }
        if let Some(why) = self.stale(batch)? {
            return self.dissolve(batch, &why, false, report);
        }
        if batch.paused() {
            return Ok(());
        }
        match batch.step() {
            Step::Check(_) => Ok(()),
            Step::Culprit(index) => {
                self.blame(batch, index, report)?;
                if batch.members.is_empty() {
                    return Ok(());
                }
                self.land(batch, report)
            }
            Step::Land => self.land(batch, report),
        }
    }
}

#[cfg(test)]
mod tests;
