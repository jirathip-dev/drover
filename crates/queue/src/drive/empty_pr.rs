use super::batch::BatchCtx;
use super::repair::dirty;
use super::stuck_merge::Merging;
use super::{
    follow_through_merge, is_open_ready_same_repo_pr, landing::detach_pr, resolve_impl_branch, DriveReport, PrSnapshot,
};
use crate::check_runner::digest;
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, PendingDriveAsk, Store};
use crate::flow::{FlowAction, IssueFacts};
use crate::model::merge::{
    CloseEmptyPr, EmptyPr, LeftBranch, CLOSE_EMPTY_PR_AND_REQUEUE, CLOSE_EMPTY_PR_AS_DONE, EMPTY_PR_ASK_KIND,
    KEEP_EMPTY_PR,
};
use crate::model::{AskRecord, HostPr, IssueStage, QueueEntry};
use crate::worktree::{Landing, NothingLeft};
use anyhow::{ensure, Result};
use serde_json::json;

fn text_digest(pr: &HostPr) -> String {
    digest(&format!("{}\n{}", pr.title, pr.body))
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn found(landing: Option<&Landing>, cfg: &RepoConfig) -> String {
    let base = &cfg.integration;
    let Some(landing) = landing else {
        return format!("a merge would not change `{base}`, but Drover did not find the commit that brought its work");
    };
    let commit = format!("`{}` ({})", short(&landing.sha), cfg.scrub(&landing.title));
    if landing.whole {
        format!("its work is already on `{base}`, since {commit}")
    } else {
        format!("its work came to `{base}` with {commit}, but a part of it is not there now")
    }
}

impl Merging<'_> {
    pub(super) fn nothing_left(&self) -> Result<Option<NothingLeft>> {
        let (repo, cfg) = (self.ctx.repo_name, self.ctx.cfg);
        self.worktrees.nothing_left(repo, cfg, &self.pr.head_sha)
    }

    pub(super) fn all_published(&self, entry: &QueueEntry) -> Result<()> {
        dirty::all_published(self.ctx, self.worktrees, entry, self.pr)
    }

    pub(super) fn ask_empty(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        left: Option<NothingLeft>,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<()> {
        let (repo, cfg, number) = (self.ctx.repo_name, self.ctx.cfg, self.pr.number);
        let (base, landing) = left.map_or((None, None), |l| (Some(l.base), l.landing));
        let found = found(landing.as_ref(), cfg);
        let again = if self.pr.state.eq_ignore_ascii_case("closed") {
            let base = &cfg.integration;
            format!(
                "The PR is already closed, but Drover cannot confirm that `{base}` is still as it was when it last asked, \
                 so the issue stays open until you answer again. "
            )
        } else {
            String::new()
        };
        let question = format!(
            "{repo}#{} (PR #{number}) has nothing left to merge: {found}. {again}\
             A PR can also end up empty because its work was lost or reverted, so check that before you close the issue. \
             How should we proceed?",
            entry.issue
        );
        let options = [CLOSE_EMPTY_PR_AS_DONE, CLOSE_EMPTY_PR_AND_REQUEUE, KEEP_EMPTY_PR].map(String::from);
        let commit = landing.map(|l| l.sha);
        let event = json!({"pr": number, "head_sha": self.pr.head_sha, "commit": commit});
        entry.workflow.pending_merge = None;
        entry.workflow.merge_retry = None;
        entry.workflow.empty_pr = Some(EmptyPr {
            pr: number,
            head: self.pr.head_sha.clone(),
            issue: self.pr.issue,
            text: text_digest(self.pr),
            base,
            commit,
            close: None,
        });
        entry.updated_at = Store::now_ts();
        let pending = PendingDriveAsk::Standard {
            kind: EMPTY_PR_ASK_KIND,
            question: &question,
            options: &options,
            images: &[],
            waiting: None,
        };
        let events = [("pr-empty", event)];
        let opened = self.ctx.store.with(|s| {
            s.queue_save_drive_with_ask_expected(entry, expected, Some(pending), None, &events, self.actor)
        })?;
        if let Some((ask, created)) = opened {
            self.say(
                entry,
                report,
                &format!("has nothing left to merge, escalated ask {}", ask.id),
            );
            opened_asks.extend(created.then_some(ask));
        }
        Ok(())
    }
}

enum Closing {
    Closed,
    Dropped(Option<Box<HostPr>>, String),
    Unconfirmed(Box<HostPr>, NothingLeft),
    Held(String),
    Changed,
}

impl BatchCtx<'_> {
    pub(super) fn merging<'p>(&'p self, pr: &'p HostPr) -> Merging<'p> {
        Merging {
            ctx: self.lane,
            host: self.host,
            worktrees: self.worktrees,
            actor: self.actor,
            pr,
        }
    }

    pub(super) fn is_empty(&self, pr: &HostPr) -> bool {
        matches!(self.merging(pr).nothing_left(), Ok(Some(_)))
    }

    pub(super) fn stops_empty(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        facts: &IssueFacts,
        action: &FlowAction,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        let spends = matches!(
            action,
            FlowAction::RunChecks { .. }
                | FlowAction::Update { .. }
                | FlowAction::SpawnReview { .. }
                | FlowAction::SpawnVerify { .. }
                | FlowAction::SpawnFix { .. }
                | FlowAction::Merge { .. }
                | FlowAction::EscalateAsk { .. }
        );
        let base = &self.lane.cfg.integration;
        let ours = |pr: &&HostPr| is_open_ready_same_repo_pr(pr) && pr.base_branch == *base;
        let Some(pr) = facts.pr.as_ref().filter(ours) else {
            return Ok(false);
        };
        let merging_now = entry.workflow.pending_merge.as_ref();
        if !spends || merging_now.is_some_and(|m| m.head == pr.head_sha) {
            return Ok(false);
        }
        let merging = self.merging(pr);
        match merging.nothing_left() {
            Ok(Some(left)) => {
                if let Err(err) = merging.all_published(entry) {
                    let why = self.lane.cfg.scrub(&format!("{err:#}"));
                    let what = format!("has nothing left to merge, but its checkout has unpublished work: {why}");
                    if matches!(action, FlowAction::EscalateAsk { .. }) {
                        merging.say(entry, report, &what);
                        return Ok(false);
                    }
                    self.hold(entry, expected, format!("PR #{} {what}", pr.number), report)?;
                    return Ok(true);
                }
                merging.ask_empty(entry, expected, Some(left), report, opened_asks)?;
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(err) => {
                let why = self.lane.cfg.scrub(&format!("{err:#}"));
                merging.say(entry, report, &format!("could not be compared with `{base}`: {why}"));
                Ok(false)
            }
        }
    }

    pub(super) fn closes_empty(
        &self,
        entry: &mut QueueEntry,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        let answered = entry.workflow.empty_pr.clone();
        let Some((empty, close)) = answered.and_then(|e| e.close.map(|close| (e, close))) else {
            return Ok(false);
        };
        if entry.stage != IssueStage::Queued {
            return Ok(false);
        }
        let expected = ExpectedPrState::from_entry(entry);
        let name = format!("{}#{}", self.lane.repo_name, entry.issue);
        let closing = match self.close_empty(entry, &empty)? {
            Closing::Closed if close == CloseEmptyPr::Done => self.close_done(entry, &empty, report)?,
            closing => closing,
        };
        match closing {
            Closing::Changed => return Ok(true),
            Closing::Held(reason) => {
                self.hold(entry, &expected, reason, report)?;
                return Ok(true);
            }
            Closing::Unconfirmed(pr, left) => {
                self.merging(&pr)
                    .ask_empty(entry, &expected, Some(left), report, opened_asks)?;
                return Ok(true);
            }
            Closing::Dropped(pr, why) => {
                entry.workflow.empty_pr = None;
                entry.waiting = None;
                entry.updated_at = Store::now_ts();
                self.lane
                    .store
                    .with(|s| s.queue_save_drive_expected(entry, &expected))?;
                let line = format!("{name}: dropped the answer to close PR #{}: {why}", empty.pr);
                report.actions.push(line);
                if let Some(pr) = pr {
                    prs.failed_lookups.remove(&empty.pr);
                    prs.prs.retain(|p| p.number != empty.pr);
                    prs.prs.push(*pr);
                }
                return Ok(true);
            }
            Closing::Closed => {}
        }
        prs.prs.retain(|p| p.number != empty.pr);
        self.save_closed(entry, &expected, &empty, close, report)?;
        Ok(true)
    }

    fn hold(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        reason: String,
        report: &mut DriveReport,
    ) -> Result<()> {
        if entry.waiting.as_ref() != Some(&reason) {
            let line = format!("{}#{}: {reason}", self.lane.repo_name, entry.issue);
            report.actions.push(line);
            entry.waiting = Some(reason);
            entry.updated_at = Store::now_ts();
            self.lane.store.with(|s| s.queue_save_drive_expected(entry, expected))?;
        }
        Ok(())
    }

    fn still_answered(&self, entry: &QueueEntry) -> Result<bool> {
        let now = self
            .lane
            .store
            .with(|s| s.queue_get_with_open_ask(&entry.repo, entry.issue))?;
        Ok(now.is_some_and(|(now, open_ask)| {
            !open_ask
                && now.stage == entry.stage
                && now.claimed_by == entry.claimed_by
                && now.workflow.empty_pr == entry.workflow.empty_pr
                && ExpectedPrState::from_entry(entry).matches(&now)
        }))
    }

    fn is_still(&self, empty: &EmptyPr, pr: &HostPr) -> bool {
        pr.head_sha == empty.head
            && pr.base_branch == self.lane.cfg.integration
            && pr.same_repo
            && pr.issue == empty.issue
            && empty.text == text_digest(pr)
    }

    fn failed(&self, what: &str, number: u64, err: &anyhow::Error) -> Closing {
        let why = self.lane.cfg.scrub(&format!("{err:#}"));
        Closing::Held(format!("{what} PR #{number} failed, retrying next tick: {why}"))
    }

    fn fitting(&self, empty: &EmptyPr) -> std::result::Result<(HostPr, NothingLeft), Closing> {
        let (number, cfg) = (empty.pr, self.lane.cfg);
        let left = self.worktrees.nothing_left(self.lane.repo_name, cfg, &empty.head);
        let fresh = self.host.get_pr_fresh(number).and_then(|pr| {
            ensure!(pr.number == number, "host answered with PR #{}", pr.number);
            Ok(pr)
        });
        let pr = fresh.map_err(|err| self.failed("looking up", number, &err))?;
        let closed = pr.state.eq_ignore_ascii_case("closed");
        let usable = closed || is_open_ready_same_repo_pr(&pr);
        let done = empty.close == Some(CloseEmptyPr::Done);
        let base = &cfg.integration;
        let why = if !usable || !self.is_still(empty, &pr) {
            "it changed after the question".to_string()
        } else {
            match left.map_err(|err| self.failed("comparing", number, &err))? {
                None => format!("it has work that is not on `{base}`"),
                Some(left) if closed => return Ok((pr, left)),
                Some(_) if empty.base.is_none() => {
                    format!("Drover could not compare it with `{base}` before the question")
                }
                Some(left) if done && empty.base.as_ref() != Some(&left.base) => {
                    format!("`{base}` moved after the question")
                }
                Some(left) => return Ok((pr, left)),
            }
        };
        Err(Closing::Dropped(Some(Box::new(pr)), why))
    }

    fn close_empty(&self, entry: &QueueEntry, empty: &EmptyPr) -> Result<Closing> {
        let number = empty.pr;
        if entry.pr_number != Some(number) {
            return Ok(Closing::Dropped(None, "the issue has another PR now".into()));
        }
        let (pr, left) = match self.fitting(empty) {
            Ok(fitting) => fitting,
            Err(closing) => return Ok(closing),
        };
        let closed = pr.state.eq_ignore_ascii_case("closed");
        if let Err(err) = self.merging(&pr).all_published(entry) {
            let why = self.lane.cfg.scrub(&format!("{err:#}"));
            let open = if closed { "the issue of PR" } else { "PR" };
            return Ok(Closing::Held(format!(
                "{open} #{number} stays open while its checkout has unpublished work: {why}"
            )));
        }
        if !self.still_answered(entry)? {
            return Ok(Closing::Changed);
        }
        if closed {
            let compared = empty.base.as_ref();
            let confirmed = match empty.close {
                Some(CloseEmptyPr::Done) => compared == Some(&left.base),
                _ => compared.is_some(),
            };
            return Ok(if confirmed {
                Closing::Closed
            } else {
                Closing::Unconfirmed(Box::new(pr), left)
            });
        }
        Ok(match self.host.close_pr(number) {
            Ok(true) => Closing::Closed,
            Ok(false) => Closing::Held(format!("the host did not close PR #{number}, close it by hand")),
            Err(err) => self.failed("closing", number, &err),
        })
    }

    fn close_done(&self, entry: &mut QueueEntry, empty: &EmptyPr, report: &mut DriveReport) -> Result<Closing> {
        let (repo, store) = (self.lane.repo_name, self.lane.store);
        if !self.still_answered(entry)? {
            return Ok(Closing::Changed);
        }
        follow_through_merge(repo, store, self.host, entry, empty.pr, self.actor, report)?;
        if entry.waiting.as_deref() == Some(crate::rethink::FOLLOW_THROUGH_PENDING) {
            return Ok(Closing::Held(crate::rethink::FOLLOW_THROUGH_PENDING.into()));
        }
        if !store.with(|s| s.bundle_members(repo, entry.issue))?.is_empty() {
            let reason = "settling the bundled issues failed, retrying next tick";
            return Ok(Closing::Held(reason.into()));
        }
        if !self.still_answered(entry)? {
            return Ok(Closing::Changed);
        }
        Ok(match self.host.close_issue(entry.issue) {
            Ok(()) => Closing::Closed,
            Err(err) => {
                let why = self.lane.cfg.scrub(&format!("{err:#}"));
                Closing::Held(format!("closing the issue failed, retrying next tick: {why}"))
            }
        })
    }

    fn save_closed(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        empty: &EmptyPr,
        close: CloseEmptyPr,
        report: &mut DriveReport,
    ) -> Result<()> {
        let (repo, issue, number) = (self.lane.repo_name, entry.issue, empty.pr);
        entry.workflow.empty_pr = None;
        entry.waiting = None;
        let next = match close {
            CloseEmptyPr::Done => {
                entry.stage = IssueStage::Closed;
                "The issue is done."
            }
            CloseEmptyPr::Requeue => {
                let left = entry.workflow.pr_head_branch.take();
                detach_pr(entry);
                entry.workflow.declined_prs.push(number);
                entry.workflow.skip_auto_adopt = true;
                entry.workflow.impl_branch = None;
                entry.workflow.clear_impl_retry();
                entry.reset_rounds();
                entry.workflow.left_branch = left.map(|name| LeftBranch { name, started: false });
                let others = self.lane.store.with(|s| s.queue_list(Some(repo), false))?;
                let fresh = resolve_impl_branch(repo, self.lane.cfg, self.worktrees, entry, None, &[], &others);
                entry.workflow.impl_branch = Some(fresh);
                "The issue is queued again."
            }
        };
        entry.updated_at = Store::now_ts();
        let data = json!({"pr": number, "head_sha": empty.head, "commit": empty.commit, "then": close});
        let saved = self.lane.store.with(|s| {
            let saved = s.queue_save_drive_expected(entry, expected)?;
            if saved {
                s.append_event(repo, Some(issue), "pr-empty-closed", self.actor, &data)?;
            }
            Ok(saved)
        })?;
        if saved {
            let base = &self.lane.cfg.integration;
            let since = empty.commit.as_deref().map_or_default(|c| format!(" (`{}`)", short(c)));
            let text = format!(
                "Closed PR #{number}: it had nothing left to merge, its work is already on `{base}`{since}. {next}"
            );
            drop(self.host.comment_issue(issue, &text));
            report
                .actions
                .push(format!("{repo}#{issue}: closed empty PR #{number}. {next}"));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
