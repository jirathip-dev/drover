use super::cloud_fix::{Away, Try};
use super::{body_gate, fix_check, lane_push, owner_notes_section, record_failed_head, repair, review};
use super::{CheckoutSpec, DriveReport, ExpectedPrState, LaneCtx, SpawnRequest, WorktreeManager, FINISH_TURN_NO_PUSH};
use crate::cloud::{FixHowto, Miss};
use crate::host::RepoHost;
use crate::model::cloud::run::CloudRun;
use crate::model::{HostPr, IssueStage, QueueEntry};
use anyhow::Result;
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(super) struct Fix<'a> {
    pub worktrees: &'a dyn WorktreeManager,
    pub pr: Option<&'a HostPr>,
    pub pr_number: u64,
    pub head: &'a str,
    pub round: u32,
    pub reason: &'a str,
    pub branch: &'a str,
    pub stage: IssueStage,
    pub expected_pr: &'a ExpectedPrState,
    pub done_issues: &'a HashSet<u64>,
    pub actor: &'a str,
}

pub(super) enum Spawned {
    Lane(String),
    Waits(Miss),
    Nothing,
}

pub(super) fn begin(e: &mut QueueEntry, round: u32, head: &str, reason: &str) {
    record_failed_head(e, head);
    e.start_round(round, head, reason);
    e.head_sha = Some(head.to_string());
    e.last_verdict = None;
    e.workflow.verify = None;
    e.workflow.update_conflict = None;
    if let Some(mark) = e.workflow.batch_mark.as_mut() {
        mark.failed = None;
    }
    e.workflow.fixes_here = None;
    e.workflow.told_to_take_out();
    e.workflow.heavy_bypasses = 0;
    e.waiting = Some(reason.to_string());
}

impl Fix<'_> {
    fn ask(&self, ctx: &LaneCtx<'_>, entry: &QueueEntry, notes: &str, how: &str) -> Result<String> {
        let (pr, repo, issue, round) = (self.pr_number, ctx.repo_name, entry.issue, self.round);
        let (branch, reason, head) = (self.branch, self.reason, self.head);
        Ok(format!(
            "Fix PR #{pr} for {repo}#{issue} (round {round}) on branch `{branch}`.\nReason: {reason}\nHead: {head}\n{notes}{}{}{how}",
            owner_notes_section(entry),
            crate::bundle::builder_note(ctx, entry)?,
        ))
    }

    fn here(&self, ctx: &LaneCtx<'_>, entry: &QueueEntry, cwd: &Path, report: &mut DriveReport) -> Result<String> {
        let notes = format!(
            "{}{}{}",
            review::fix_findings(entry, self.head, cwd, report),
            lane_push::leak_section(entry, ctx.cfg),
            ctx.cloud_left(self.pr_number)?
        );
        let how = format!(
            "{}\nFix the issue and run tests. {}",
            ctx.conventions("fix", cwd),
            fix_check::handoff(ctx.cfg, entry, self.pr_number, self.branch, cwd)
        );
        self.ask(ctx, entry, &notes, &how)
    }

    pub(super) fn there(&self, ctx: &LaneCtx<'_>, entry: &QueueEntry, run: &CloudRun) -> Result<String> {
        let (cfg, cwd) = (ctx.cfg, run.folder.as_path());
        let rules = body_gate::cloud_rules(cfg, cwd, entry.issue);
        let howto = FixHowto {
            body_rules: rules.as_deref(),
            pr: self.pr_number,
            body: &run.text,
            checks: &fix_check::steps_there(cfg, entry, self.pr_number, cwd),
            branches: (self.branch, &run.local_branch),
            integration: (&cfg.integration, &run.upstream),
        };
        let how = format!(
            "{}\nFix the issue and run tests.\n{FINISH_TURN_NO_PUSH}\n{}",
            ctx.conventions_with("", cwd),
            howto.machine()
        );
        let ask = self.ask(ctx, entry, &super::findings_section(entry, self.head), &how)?;
        Ok(howto.first() + &ask)
    }

    fn checkout(&self, ctx: &LaneCtx<'_>, entry: &mut QueueEntry, report: &mut DriveReport) -> Result<Option<PathBuf>> {
        let spec = CheckoutSpec {
            pr_number: self.pr_number,
            head_sha: self.head,
            action_label: "fix",
            require_clean: false,
        };
        repair::dirty::fix_checkout(
            ctx,
            self.worktrees,
            entry,
            self.expected_pr,
            self.branch,
            &spec,
            self.pr,
            self.reason,
            self.actor,
            report,
        )
    }

    pub(super) fn spawn(
        &self,
        ctx: &LaneCtx<'_>,
        host: &dyn RepoHost,
        entry: &mut QueueEntry,
        cloud: Option<Try<'_>>,
        report: &mut DriveReport,
    ) -> Result<Spawned> {
        if ctx.waits_for_other_lane(entry, self.pr_number, self.branch)? {
            return Ok(Spawned::Nothing);
        }
        let (fixes, tries) = (ctx.cloud_fixes(host, self.worktrees, self.actor), cloud.is_some());
        if let Some((fixes, cloud)) = fixes.zip(cloud) {
            let free_here = cloud.free_here;
            match fixes.start(self, entry, cloud, report)? {
                Away::Lane(lane) => return Ok(Spawned::Lane(lane)),
                Away::Held => return Ok(Spawned::Nothing),
                Away::Miss(miss) if !free_here => return Ok(Spawned::Waits(miss)),
                Away::Miss(_) => {}
            }
        }
        if tries {
            ctx.clear_old_copies(self.worktrees, entry.issue, self.actor);
        }
        let lane = self.spawn_here(ctx, entry, report)?;
        Ok(lane.map_or(Spawned::Nothing, Spawned::Lane))
    }

    fn spawn_here(
        &self,
        ctx: &LaneCtx<'_>,
        entry: &mut QueueEntry,
        report: &mut DriveReport,
    ) -> Result<Option<String>> {
        let Some(cwd) = self.checkout(ctx, entry, report)? else {
            return Ok(None);
        };
        let prompt = self.here(ctx, entry, &cwd, report)?;
        let req = SpawnRequest {
            expected_stage: self.stage,
            target_stage: IssueStage::Fix,
            expected_pr: self.expected_pr.clone(),
            role: "fix",
            cwd,
            prompt,
            cloud_prompt: None,
            reviewer: false,
            actor: self.actor,
        };
        ctx.claim_and_spawn(
            entry,
            req,
            self.done_issues,
            |e| begin(e, self.round, self.head, self.reason),
            |lane| {
                let data = json!({"pr": self.pr_number, "head_sha": self.head, "round": self.round,
                                  "reason": self.reason, "lane": lane, "branch": self.branch});
                Some(("spawn-fix".into(), data))
            },
        )
    }
}
