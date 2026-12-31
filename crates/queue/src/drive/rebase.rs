use super::{fix_check, lane_push, prepare_verified_checkout};
use super::{CheckoutSpec, DriveReport, ExpectedPrState, LaneCtx, SpawnRequest, WorktreeManager};
use crate::model::{HostPr, IssueStage, QueueEntry};
use anyhow::Result;
use serde_json::json;
use std::collections::HashSet;

pub(super) struct Rebase<'a> {
    pub worktrees: &'a dyn WorktreeManager,
    pub pr: &'a HostPr,
    pub error: &'a str,
    pub stage: IssueStage,
    pub expected_pr: &'a ExpectedPrState,
    pub done_issues: &'a HashSet<u64>,
    pub actor: &'a str,
}

impl Rebase<'_> {
    pub(super) fn spawn(
        &self,
        ctx: &LaneCtx<'_>,
        entry: &mut QueueEntry,
        report: &mut DriveReport,
    ) -> Result<Option<String>> {
        let (cfg, pr, actor) = (ctx.cfg, self.pr, self.actor);
        let (branch, head) = (&pr.head_branch, &pr.head_sha);
        if ctx.waits_for_other_lane(entry, pr.number, branch)? {
            return Ok(None);
        }
        let spec = CheckoutSpec {
            pr_number: pr.number,
            head_sha: head,
            action_label: "fix",
            require_clean: false,
        };
        let expected = self.expected_pr;
        let ready = prepare_verified_checkout(ctx, self.worktrees, entry, expected, branch, &spec, actor, report)?;
        let Some(cwd) = ready else { return Ok(None) };
        let prompt = format!(
            "Rebase PR #{} for {}#{} onto `origin/{}` and resolve merge conflicts.\nMerge error: {}\n{}{}{}\n{}",
            pr.number,
            ctx.repo_name,
            entry.issue,
            cfg.integration,
            self.error,
            lane_push::leak_section(entry, cfg),
            ctx.cloud_left(pr.number)?,
            ctx.conventions("fix", &cwd),
            fix_check::handoff(cfg, entry, pr.number, branch, &cwd),
        );
        let req = SpawnRequest {
            expected_stage: self.stage,
            target_stage: IssueStage::Fix,
            expected_pr: expected.clone(),
            role: "fix",
            cwd,
            prompt,
            cloud_prompt: None,
            reviewer: false,
            actor,
        };
        let round = entry.round.saturating_add(1);
        let reason = format!("merge conflict with {}", cfg.integration);
        ctx.claim_and_spawn(
            entry,
            req,
            self.done_issues,
            |e| {
                e.start_round(round, head, &reason);
                e.waiting = Some("merge conflict — rebasing".into());
                e.last_verdict = None;
                e.workflow.heavy_bypasses = 0;
            },
            |lane| {
                let data = json!({"pr": pr.number, "head_sha": head, "round": round, "reason": reason, "lane": lane,
                                  "branch": branch});
                Some(("spawn-fix".into(), data))
            },
        )
    }
}
