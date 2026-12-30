use super::batch::{host_fault, one_line, BatchTree};
use super::checks::record_failure;
use super::review::safe_text;
use super::stuck_merge::Merging;
use super::{land_hold_wait_reason, DriveReport, LaneCtx, WorktreeManager};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store};
use crate::heavy::commands::NO_RESULT;
use crate::host::{MergeDeferred, MergeRefused};
use crate::model::{AskRecord, Failed, HostPr, MergeRetry, QueueEntry};
use crate::process::{is_timeout, Stopped, TimedOut};
use crate::worktree::Bounds;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use std::path::Path;
use std::time::Duration;

const MAX_RUNS: usize = 3;
const NOT_STARTED: [i32; 2] = [126, 127];

pub(super) const MOVING_BASE: &str = "the integration branch moved during each run of `premerge_cmd`";

enum Judged {
    Passed,
    Failed { base: String, log: String },
    Conflict,
    Moving,
}

pub(super) struct Premerge<'a> {
    repo: &'a str,
    cfg: &'a RepoConfig,
    worktrees: &'a dyn WorktreeManager,
    tree: &'a dyn BatchTree,
    cmd: &'a str,
    issue: Option<u64>,
    stop: &'a dyn Fn() -> bool,
}

impl<'a> Premerge<'a> {
    pub(super) fn of(
        lane: &'a LaneCtx<'_>,
        worktrees: &'a dyn WorktreeManager,
        issue: Option<u64>,
        stop: &'a dyn Fn() -> bool,
    ) -> Result<Option<Self>> {
        let Some(cmd) = lane.cfg.rebuild.premerge_cmd.as_deref() else {
            return Ok(None);
        };
        let tree = worktrees.batch_tree().context("no scratch worktree support")?;
        Ok(Some(Self {
            repo: lane.repo_name,
            cfg: lane.cfg,
            worktrees,
            tree,
            cmd,
            issue,
            stop,
        }))
    }

    fn run(&self, cwd: &Path) -> Result<Option<String>> {
        let limit = Duration::from_secs(self.cfg.rebuild.premerge_timeout_secs);
        let bounds = Bounds {
            stop: Some(self.stop),
            ..Bounds::within(Some(limit))
        };
        let env = self.cfg.agent_env("check", self.issue)?;
        let ran = self.tree.check(cwd, self.cmd, &env, None, &bounds);
        let ran = ran.map_err(|err| {
            if is_timeout(&err) {
                TimedOut(limit).into()
            } else if err.is::<Stopped>() {
                err
            } else {
                anyhow!(safe_text(self.cfg, &format!("{err:#}")))
            }
        })?;
        if ran.code == Some(0) {
            return Ok(None);
        }
        if let Some(why) = host_fault(&ran, cwd) {
            bail!(safe_text(self.cfg, &why));
        }
        if let Some((_, why)) = ran.tail.split_once(NO_RESULT) {
            bail!(
                "a heavy command in it gave no result{}",
                one_line(&safe_text(self.cfg, why))
            );
        }
        if let Some(code) = ran.code.filter(|code| NOT_STARTED.contains(code)) {
            bail!("it exited {code}: {}", one_line(&safe_text(self.cfg, &ran.tail)));
        }
        Ok(Some(safe_text(self.cfg, ran.tail.trim())))
    }

    pub(super) fn judge_commit(&self, commit: &str) -> Result<Option<String>> {
        let cwd = self.tree.premerge_checkout(self.repo, self.cfg, commit)?;
        self.run(&cwd).context("`premerge_cmd` gave no result")
    }

    fn judge_pr(&self, pr: &HostPr) -> Result<Judged> {
        let (repo, cfg, head) = (self.repo, self.cfg, &pr.head_sha);
        let message = format!("Merge PR #{} from {}", pr.number, pr.head_branch);
        for _ in 0..MAX_RUNS {
            let base = self.tree.base(repo, cfg)?;
            let cwd = self.tree.premerge_checkout(repo, cfg, &base)?;
            let merged = self.tree.merge(cfg, &cwd, head, &message)?;
            if merged.is_none() && self.worktrees.conflicts_with_integration(repo, cfg, head)? {
                return Ok(Judged::Conflict);
            }
            let failed = self.run(&cwd).context("`premerge_cmd` gave no result")?;
            if self.tree.base(repo, cfg)? == base {
                return Ok(failed.map_or(Judged::Passed, |log| Judged::Failed { base, log }));
            }
        }
        Ok(Judged::Moving)
    }

    pub(super) fn findings(&self, on: &str, log: &str) -> String {
        let (cmd, staging) = (safe_text(self.cfg, self.cmd), &self.cfg.integration);
        format!(
            "Right before the merge, `{cmd}` failed on the tree the merge would create: this PR on top of {on}.\n\
             ```\n{log}\n```\n\
             The PR may be fine alone and wrong only together with what landed since. Merge `origin/{staging}` into this \
             branch, run the command there and fix what it reports."
        )
    }
}

impl Merging<'_> {
    pub(super) fn passes_premerge(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        let (repo, cfg, pr) = (self.ctx.repo_name, self.ctx.cfg, self.pr);
        if cfg.rebuild.premerge_cmd.is_none() {
            return Ok(true);
        }
        let store = self.ctx.store;
        if let Some(hold) = store.with(|s| s.land_hold_for(repo))? {
            self.wait(entry, expected, &land_hold_wait_reason(&hold))?;
            return Ok(false);
        }
        let refusal =
            store.with(|s| crate::ratchet::invariants::merge_law_refusal(s, repo, entry.issue, &pr.head_sha))?;
        if let Some(reason) = refusal {
            self.law_refused(entry, expected, &reason, report)?;
            return Ok(false);
        }
        let stop = || self.ctx.stopping();
        let judged = Premerge::of(self.ctx, self.worktrees, Some(entry.issue), &stop).and_then(|premerge| {
            let premerge = premerge.context("`premerge_cmd` is not set")?;
            let judged = premerge.judge_pr(pr)?;
            Ok((premerge, judged))
        });
        let err = match judged {
            Ok((_, Judged::Passed)) => return Ok(true),
            Ok((premerge, Judged::Failed { base, log })) => {
                let on = format!("`{}` at {base}", cfg.integration);
                let findings = premerge.findings(&on, &log);
                self.send_to_fix(
                    entry,
                    expected,
                    &findings,
                    &json!({"base_sha": base, "tail": log}),
                    report,
                )?;
                return Ok(false);
            }
            Ok((_, Judged::Moving)) => {
                self.wait(entry, expected, MOVING_BASE)?;
                return Ok(false);
            }
            Ok((_, Judged::Conflict)) => MergeRefused {
                reason: format!("PR #{} conflicts with `{}`", pr.number, cfg.integration),
                refresh: true,
                empty: false,
            }
            .into(),
            Err(err) if err.is::<Stopped>() => return Ok(false),
            Err(err) => blocked(entry, format!("not merged: {err:#}")),
        };
        self.failed(entry, expected, &err, report, opened_asks)?;
        Ok(false)
    }

    fn send_to_fix(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        findings: &str,
        seen: &serde_json::Value,
        report: &mut DriveReport,
    ) -> Result<()> {
        let (repo, pr) = (self.ctx.repo_name, self.pr);
        let reason = "the `premerge_cmd` check before the merge failed".to_string();
        entry.workflow.merge_retry = Some(MergeRetry {
            pr: pr.number,
            head: pr.head_sha.clone(),
            tries: 0,
            retry_at: 0,
            reason: reason.clone(),
            unconfirmed: false,
            refresh: false,
            update_error: None,
            fix: true,
        });
        record_failure(entry, pr.number, &pr.head_sha, findings, &Failed::default());
        entry.waiting = Some(reason.clone());
        entry.updated_at = Store::now_ts();
        let mut data = json!({"pr": pr.number, "head_sha": pr.head_sha});
        if let (Some(data), Some(seen)) = (data.as_object_mut(), seen.as_object()) {
            data.extend(seen.clone());
        }
        let saved = self.ctx.store.with(|s| {
            s.in_immediate_tx(|s| {
                let fresh = s.queue_get(repo, entry.issue)?;
                let saved = match fresh {
                    Some(fresh) => s.queue_save_drive_in_tx(&fresh, entry, expected, false)?,
                    None => false,
                };
                if saved {
                    s.append_event(repo, Some(entry.issue), "premerge-failed", self.actor, &data)?;
                }
                Ok(saved)
            })
        })?;
        if saved {
            let issue = entry.issue;
            report
                .actions
                .push(format!("{repo}#{issue}: PR #{} not merged: {reason}", pr.number));
        }
        Ok(())
    }
}

fn blocked(entry: &QueueEntry, reason: String) -> anyhow::Error {
    if entry.workflow.pending_merge.is_some() {
        return anyhow!(MergeDeferred(reason));
    }
    MergeRefused {
        reason,
        refresh: false,
        empty: false,
    }
    .into()
}

#[cfg(test)]
mod tests;
