use super::{
    attach_issue_labels, clear_findings, follow_through_merge, mark_part, only_part, settle_issue, DriveReport, LaneCtx,
};
use crate::config::{ProviderKind, RepoConfig};
use crate::db::{ExpectedPrState, Store};
use crate::host::{anvil_host, RepoHost};
use crate::model::{is_forbidden_head_branch, HostPr, IssueStage, PendingMerge, QueueEntry};
use crate::records::outbound::SameTree;
use crate::records::part::PrText;
use crate::same_tree;
use anyhow::Result;
use serde_json::json;
use std::collections::HashSet;

/// Where the push right after a merge goes. Fails when it goes somewhere and a file with private names cannot be used.
pub fn mirror_targets(cfg: &RepoConfig) -> Result<Vec<(&str, &str, bool)>> {
    if cfg.batch_mirrors || cfg.provider != ProviderKind::Anvil {
        return Ok(Vec::new());
    }
    let to = cfg
        .mirror
        .iter()
        .filter(|m| m.branch == cfg.integration || m.branch == "*");
    let targets: Vec<_> = to
        .map(|m| (m.remote_url.as_str(), cfg.integration.as_str(), m.leak_check))
        .collect();
    if !targets.is_empty() {
        cfg.all_private_names()?;
    }
    Ok(targets)
}

pub(super) fn push_mirrors(repo: &str, cfg: &RepoConfig, report: &mut DriveReport) {
    let Ok(anvil) = anvil_host(cfg) else { return };
    match mirror_targets(cfg) {
        Ok(targets) => {
            for (remote, branch, leak_check) in targets {
                drop(anvil.trigger_mirror(remote, branch, leak_check));
            }
        }
        Err(why) => {
            let held = format!("{repo}: {} was not sent to its mirrors: {why:#}", cfg.integration);
            report.actions.push(held);
        }
    }
}

pub(super) fn pre_merge_aborted(
    fresh: &QueueEntry,
    loaded_stage: IssueStage,
    pr_number: u64,
    expected_pr: &ExpectedPrState,
    head_sha: &str,
    open_ask_now: bool,
    done_issues: &HashSet<u64>,
) -> bool {
    fresh.stage != loaded_stage
        || fresh.pr_number != Some(pr_number)
        || fresh.workflow.pr_head_branch != expected_pr.pr_head_branch
        || fresh.head_sha.as_deref() != Some(head_sha)
        || open_ask_now
        || fresh.workflow.still_holds().is_some()
        || !crate::flow::unresolved_blockers(fresh, done_issues).is_empty()
}

pub(super) fn is_lost(entry: &QueueEntry, pr: &HostPr, cfg: &RepoConfig, report: &mut DriveReport) -> bool {
    let foreign_issue = pr.issue.is_some_and(|n| n != entry.issue);
    let forbidden_head =
        pr.state.eq_ignore_ascii_case("open") && is_forbidden_head_branch(&pr.head_branch, &cfg.integration);
    if forbidden_head {
        report.actions.push(format!(
            "{}#{}: dropped PR #{}, its head `{}` is a protected branch",
            entry.repo, entry.issue, pr.number, pr.head_branch
        ));
    }
    pr.state.eq_ignore_ascii_case("closed") || foreign_issue || forbidden_head
}

pub(super) fn detach_pr(entry: &mut QueueEntry) {
    entry.pr_number = None;
    entry.pr_url = None;
    entry.pr_draft = false;
    entry.head_sha = None;
    entry.last_verdict = None;
    entry.workflow.verify = None;
    entry.workflow.update_conflict = None;
    entry.workflow.pr_head_branch = None;
    entry.workflow.merge_turn = None;
    clear_findings(entry);
}

impl LaneCtx<'_> {
    fn refuse_foreign_merge(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        number: u64,
        report: &mut DriveReport,
    ) -> Result<()> {
        let reason = format!("merged PR #{number} is not this repo's tracked PR, check the host");
        if entry.waiting.as_deref() == Some(reason.as_str()) {
            return Ok(());
        }
        entry.waiting = Some(reason.clone());
        entry.updated_at = Store::now_ts();
        if self.store.with(|s| s.queue_save_drive_expected(entry, expected))? {
            report
                .actions
                .push(format!("{}#{}: {reason}", self.repo_name, entry.issue));
        }
        Ok(())
    }

    fn record_merge(
        &self,
        entry: &QueueEntry,
        expected: &ExpectedPrState,
        pr: &HostPr,
        actor: &str,
        data: &serde_json::Value,
        managed: bool,
        intent: Option<&PendingMerge>,
        same: Option<&SameTree>,
    ) -> Result<Option<Vec<String>>> {
        let repo = self.repo_name;
        let issue = entry.issue;
        let number = pr.number;
        let sha = &pr.head_sha;
        self.store.with(|store| {
            store.in_immediate_tx(|s| {
                let Some(fresh) = s.queue_get(repo, issue)? else {
                    return Ok(None);
                };
                if fresh.stage.is_terminal()
                    || fresh.workflow.pending_merge.as_ref() != intent
                    || !s.queue_save_drive_in_tx(&fresh, entry, expected, false)?
                {
                    return Ok(None);
                }
                s.append_event(repo, Some(issue), "merged", actor, data)?;
                if let Some(same) = same {
                    s.record_same_tree(repo, Some(issue), actor, same)?;
                }
                let moved = if managed {
                    crate::ratchet::store::on_merge(s, repo, issue, number, sha, &pr.body, actor)?
                } else {
                    Vec::new()
                };
                Ok(Some(moved))
            })
        })
    }

    fn merged_data(
        &self,
        host: &dyn RepoHost,
        entry: &QueueEntry,
        pr: &HostPr,
        managed: bool,
        part: bool,
    ) -> serde_json::Value {
        let mut data = json!({"pr": pr.number, "head_sha": pr.head_sha, "title": entry.title});
        if let Some(fields) = data.as_object_mut() {
            if managed {
                fields.insert("integration".to_string(), json!(self.cfg.integration));
            }
            if managed && pr.state.eq_ignore_ascii_case("merged") {
                fields.insert("reconciled".to_string(), json!(true));
            }
        }
        mark_part(&mut data, part);
        attach_issue_labels(host, entry.issue, &mut data);
        data
    }

    pub(super) fn complete_merge(
        &self,
        host: &dyn RepoHost,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        pr: &HostPr,
        actor: &str,
        report: &mut DriveReport,
    ) -> Result<()> {
        let repo = self.repo_name;
        let issue = entry.issue;
        let number = pr.number;
        let sha = &pr.head_sha;
        let integration = &self.cfg.integration;
        let observed = pr.state.eq_ignore_ascii_case("merged");
        if observed && (!pr.same_repo || entry.pr_number.is_some_and(|n| n != number)) {
            return self.refuse_foreign_merge(entry, expected, number, report);
        }
        let intent = entry.workflow.pending_merge.take();
        let managed = intent.as_ref().is_some_and(|m| m.matches(pr, integration));
        let now = host.get_pr(number).unwrap_or_else(|_| pr.clone());
        let part = only_part(self.store, repo, issue, PrText::of(&now))?;
        let data = self.merged_data(host, entry, pr, managed, part);
        let same = intent
            .as_ref()
            .filter(|_| managed)
            .and_then(|target| same_tree::landed(self.cfg, host, target));
        entry.stage = IssueStage::Merged;
        entry.waiting = None;
        entry.lane = None;
        entry.head_sha = Some(sha.clone());
        entry.workflow.merge_landed();
        entry.updated_at = Store::now_ts();
        let result = self.record_merge(
            entry,
            expected,
            pr,
            actor,
            &data,
            managed,
            intent.as_ref(),
            same.as_ref(),
        )?;
        let Some(moved) = result else { return Ok(()) };
        if managed {
            drop(host.comment_issue(issue, &format!("Merged PR #{number} (`{sha}`) into `{integration}`.")));
            push_mirrors(repo, self.cfg, report);
            let landed = format!("{repo}#{issue}: merged PR #{number} ({sha}) into {integration}");
            report.landed(issue, landed);
            if !moved.is_empty() {
                report
                    .actions
                    .push(format!("{repo}#{issue}: ratchet moved {}", moved.join(", ")));
            }
        } else {
            report.actions.push(format!("{repo}#{issue}: marked merged"));
        }
        settle_issue(host, self.store, actor, entry, (number, part), report)?;
        follow_through_merge(repo, self.store, host, entry, number, actor, report)
    }
}

#[cfg(test)]
mod tests;
