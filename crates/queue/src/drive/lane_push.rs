use super::{pr_body, pr_branch, DriveReport, LaneCtx, PrSnapshot, WorktreeManager, PARK_OPTION, RETRY_IMPL_OPTION};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, PendingDriveAsk, Store};
use crate::flow::{fix_or_escalate, FlowAction, IssueFacts};
use crate::git_push::{bare_pr_body, scan_and_push_branch, scan_branch, PrStep, PushOutcome};
use crate::host::RepoHost;
use crate::model::{AskRecord, HostPr, IssueStage, QueueEntry};
use crate::trust::strangers_pr;
use anyhow::Result;
use serde_json::json;
use std::path::Path;

const LEAK_NOTE: &str = "leak_scan";

pub(super) fn has_leak(entry: &QueueEntry) -> bool {
    entry.workflow.notes.contains_key(LEAK_NOTE)
}

pub(super) fn fix_leak(facts: &IssueFacts, action: FlowAction) -> FlowAction {
    let goes_on = matches!(
        action,
        FlowAction::RunChecks { .. }
            | FlowAction::SpawnReview { .. }
            | FlowAction::SpawnVerify { .. }
            | FlowAction::Update { .. }
            | FlowAction::Merge { .. }
    );
    match &facts.pr {
        Some(pr) if goes_on && has_leak(&facts.entry) => {
            let reason = "the leak scan found text that must leave the branch history".into();
            fix_or_escalate(facts, pr, reason, "has leaked text in its commits")
        }
        _ => action,
    }
}

pub(super) fn leak_section(entry: &QueueEntry, cfg: &RepoConfig) -> String {
    let integration = &cfg.integration;
    let replace = if cfg.drover_pushes() {
        "Drover replaces the pushed branch, if there is one."
    } else {
        "If the branch is already pushed, replace it with `git push --force-with-lease`."
    };
    let pr_body = crate::needs::path(crate::needs::Need::PrBody);
    entry.workflow.notes.get(LEAK_NOTE).map_or_default(|found| {
        format!(
            "\n## Leak scan findings to fix first\n\
             Drover will not go on with this branch: {found}\n\
             The scan reads every commit that is not on `origin/{integration}`, so removing the text in a new commit is \
             not enough. Rewrite those commits: `git reset --soft $(git merge-base HEAD origin/{integration})`, then \
             commit again. {replace} No file, file name, commit message or \
             `{pr_body}` may contain the leaked text. `[hidden]` stands for the leaked part of a file name.\n"
        )
    })
}

struct Existing {
    number: u64,
    open: Option<HostPr>,
}

pub(super) struct LanePush<'a> {
    pub(super) ctx: &'a LaneCtx<'a>,
    pub(super) host: &'a dyn RepoHost,
    pub(super) actor: &'a str,
}

impl LanePush<'_> {
    fn pushes(&self, entry: &QueueEntry) -> bool {
        self.ctx.cfg.drover_pushes() || entry.workflow.cloud_lane
    }

    pub(super) fn say(&self, entry: &QueueEntry, report: &mut DriveReport, what: &str) {
        let line = format!("{}#{}: {what}", self.ctx.repo_name, entry.issue);
        report.actions.push(line);
    }

    fn push(
        &self,
        entry: &QueueEntry,
        cwd: &Path,
        branch: &str,
        existing: Option<Existing>,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
    ) -> Option<PushOutcome> {
        let title = entry.title.as_deref();
        let number = existing.as_ref().map(|e| e.number);
        let opens = existing.is_none();
        let mut open_pr = existing.and_then(|e| e.open);
        let mut publish = || {
            if let Some(pr) = open_pr.as_mut() {
                prs.publish_body(self.ctx, cwd, entry, pr, self.actor, report);
            }
        };
        let step = if opens {
            PrStep::Open
        } else {
            PrStep::Publish(&mut publish)
        };
        let outcome = scan_and_push_branch(cwd, self.ctx.cfg, self.host, entry.issue, title, branch, step);
        match outcome {
            Ok(PushOutcome::Pushed { head_sha, mut pr }) => {
                let opened = pr.as_ref().map_or_default(|p| format!(" and opened PR #{}", p.number));
                self.say(entry, report, &format!("pushed `{branch}` ({head_sha}){opened}"));
                if let Some(pr) = pr.take() {
                    if entry.workflow.cloud_lane && pr.body.trim() == bare_pr_body(entry.issue) {
                        let bare = format!(
                            "the cloud lane gave no PR body, so PR #{} has only the issue link",
                            pr.number
                        );
                        self.say(entry, report, &bare);
                    }
                    let mut warnings = Vec::new();
                    pr_body::spend_opened(cwd, &pr.body, &mut warnings);
                    pr_body::report_warnings(self.ctx.repo_name, entry.issue, warnings, report);
                    prs.prs.push(*pr);
                }
                prs.pushed.extend(number.map(|n| (n, head_sha.clone())));
                Some(PushOutcome::Pushed { head_sha, pr })
            }
            Ok(quiet) => Some(quiet),
            Err(err) => {
                self.say(entry, report, &format!("Drover push of `{branch}` failed: {err:#}"));
                None
            }
        }
    }

    fn target(
        &self,
        entry: &QueueEntry,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
    ) -> (String, Option<Existing>) {
        let is_open = |p: &HostPr| p.state.eq_ignore_ascii_case("open");
        let tracked = entry.pr_number.map(|n| (n, prs.lookup_tracked_pr(n)));
        let branch = pr_branch(tracked.as_ref().and_then(|(_, pr)| pr.as_ref().ok()), entry);
        let existing = match tracked {
            Some((number, pr)) => {
                if let Err(err) = &pr {
                    self.say(entry, report, &format!("PR #{number} body not published: {err}"));
                }
                let open = pr.ok().filter(is_open);
                Some(Existing { number, open })
            }
            None => prs
                .prs
                .iter()
                .find(|p| p.head_branch == branch && is_open(p))
                .map(|p| Existing {
                    number: p.number,
                    open: Some(p.clone()),
                }),
        };
        (branch, existing)
    }

    fn recheck_leak(&self, entry: &mut QueueEntry, cwd: &Path, prs: &mut PrSnapshot<'_>, report: &mut DriveReport) {
        if !has_leak(entry) {
            return;
        }
        let (branch, _) = self.target(entry, prs, report);
        match scan_branch(cwd, self.ctx.cfg, &branch) {
            Ok(scan) if scan.is_clean() => {
                entry.workflow.notes.remove(LEAK_NOTE);
                self.say(entry, report, &format!("the leak scan of `{branch}` is clean now"));
            }
            Ok(scan) => {
                entry.workflow.notes.insert(LEAK_NOTE.into(), scan.summary());
            }
            Err(err) => self.say(entry, report, &format!("leak scan of `{branch}` failed: {err:#}")),
        }
    }

    pub(super) fn harvest(
        &self,
        entry: &mut QueueEntry,
        lane_name: &str,
        cwd: &Path,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        if !cwd.exists() {
            return Ok(false);
        }
        if !self.pushes(entry) {
            self.recheck_leak(entry, cwd, prs, report);
            return Ok(false);
        }
        let (branch, existing) = self.target(entry, prs, report);
        if let Some(pr) = strangers_pr(self.ctx.cfg, entry, &branch, &prs.prs, self.ctx.trusted_authors) {
            let what = format!(
                "nothing pushed: PR #{} by an untrusted author uses `{}`",
                pr.number, pr.head_branch
            );
            self.say(entry, report, &what);
            return Ok(false);
        }
        let has_pr = existing.is_some();
        let (scan, published) = match self.push(entry, cwd, &branch, existing, prs, report) {
            Some(PushOutcome::LeakBlocked { report, published }) => (report, published),
            Some(_) => {
                entry.workflow.notes.remove(LEAK_NOTE);
                return Ok(false);
            }
            None => return Ok(false),
        };
        self.ask_about_leak(
            entry,
            Some(lane_name),
            (&branch, has_pr),
            (scan.summary(), published),
            report,
            opened_asks,
        )?;
        Ok(true)
    }

    pub(super) fn ask_about_leak(
        &self,
        entry: &mut QueueEntry,
        ended: Option<&str>,
        (branch, has_pr): (&str, bool),
        (summary, published): (String, bool),
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<()> {
        entry.workflow.notes.insert(LEAK_NOTE.into(), summary.clone());
        let what = if published {
            format!("commits of `{branch}` that are already on the host did not pass the leak scan, so replace any real secret now. It found: {summary}")
        } else {
            format!("Drover refused to push `{branch}` because leak scan found: {summary}")
        };
        let question = format!("{}#{}: {what}. How should we proceed?", self.ctx.repo_name, entry.issue);
        let options = [RETRY_IMPL_OPTION.to_string(), PARK_OPTION.to_string()];
        let pending = Some(PendingDriveAsk::Standard {
            kind: "leak-scan",
            question: &question,
            options: &options,
            images: &[],
            waiting: Some("blocked by leak scan before push"),
        });
        let stage = entry.stage.as_str();
        let ended_as = |lane| {
            (
                "lane-ended",
                json!({ "lane": lane, "stage": stage, "has_open_pr": has_pr }),
            )
        };
        let blocked = json!({ "branch": branch, "findings": summary, "published": published });
        let blocked = ("leak-scan-blocked", blocked);
        let events: Vec<_> = ended.map(ended_as).into_iter().chain([blocked]).collect();
        let saved = self
            .ctx
            .store
            .with(|s| s.queue_save_drive_with_ask(entry, pending, ended, &events, self.actor))?;
        opened_asks.extend(saved.filter(|(_, created)| *created).map(|(ask, _)| ask));
        self.say(
            entry,
            report,
            &format!("blocked push of `{branch}` (leak scan: {summary})"),
        );
        Ok(())
    }

    pub(super) fn harvest_missing(
        &self,
        entry: &mut QueueEntry,
        lane_name: &str,
        worktrees: &dyn WorktreeManager,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        if !matches!(entry.stage, IssueStage::Impl | IssueStage::Fix) {
            return Ok(false);
        }
        let Some(cwd) = worktrees.issue_worktree(self.ctx.repo_name, self.ctx.cfg, entry.issue) else {
            return Ok(false);
        };
        entry.lane = None;
        entry.updated_at = Store::now_ts();
        self.harvest(entry, lane_name, &cwd, prs, report, opened_asks)
    }

    pub(super) fn opens_missing_pr(
        &self,
        entry: &mut QueueEntry,
        cwd: &Path,
        branch: &str,
        expected: &ExpectedPrState,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
    ) -> Result<bool> {
        if !self.pushes(entry) || entry.workflow.impl_attempts == 0 || entry.pr_number.is_some() {
            return Ok(false);
        }
        let before = prs.prs.len();
        self.push(entry, cwd, branch, None, prs, report);
        if prs.prs.len() == before {
            return Ok(false);
        }
        entry.workflow.clear_impl_retry();
        entry.waiting = None;
        entry.updated_at = Store::now_ts();
        self.ctx.store.with(|s| s.queue_save_drive_expected(entry, expected))?;
        Ok(true)
    }
}
