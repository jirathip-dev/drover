use super::{
    attach_issue_labels, close_issue_best_effort, close_rethink_children, mirror_targets, AnvilHost, DriveReport,
    LaneCtx,
};
use crate::db::{ExpectedPrState, Store};
use crate::host::RepoHost;
use crate::model::{HostPr, IssueStage, PendingMerge, QueueEntry};
use crate::outbound::SameTree;
use anyhow::Result;
use serde_json::json;

impl PendingMerge {
    pub(super) fn reviewed(pr: &HostPr) -> Self {
        Self {
            pr: pr.number,
            head: pr.head_sha.clone(),
            branch: pr.head_branch.clone(),
            base: pr.base_branch.clone(),
        }
    }

    fn matches(&self, pr: &HostPr, integration: &str) -> bool {
        pr.same_repo
            && self.base == integration
            && self.pr == pr.number
            && self.head == pr.head_sha
            && self.branch == pr.head_branch
            && self.base == pr.base_branch
    }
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
        let mut data = json!({"pr": number, "head_sha": sha, "title": entry.title});
        if let Some(fields) = data.as_object_mut().filter(|_| managed) {
            fields.insert("integration".to_string(), json!(integration));
            if observed {
                fields.insert("reconciled".to_string(), json!(true));
            }
        }
        attach_issue_labels(host, issue, &mut data);
        let same = intent
            .as_ref()
            .filter(|_| managed)
            .and_then(|target| SameTree::landed(self.cfg, host, target));
        entry.stage = IssueStage::Merged;
        entry.waiting = None;
        entry.lane = None;
        entry.head_sha = Some(sha.clone());
        entry.workflow.heavy_bypasses = 0;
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
            if let Ok(ah) = AnvilHost::from_config(self.cfg) {
                for (remote, branch, leak_check) in mirror_targets(self.cfg) {
                    drop(ah.trigger_mirror(remote, branch, leak_check));
                }
            }
            report.actions.push(format!(
                "{repo}#{issue}: merged PR #{number} ({sha}) into {integration}"
            ));
            if !moved.is_empty() {
                report
                    .actions
                    .push(format!("{repo}#{issue}: ratchet moved {}", moved.join(", ")));
            }
        } else {
            report.actions.push(format!("{repo}#{issue}: marked merged"));
        }
        close_issue_best_effort(host, self.store, actor, entry, report)?;
        close_rethink_children(repo, self.store, host, entry, number, actor, report)
    }
}
