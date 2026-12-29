use super::{DriveReport, DroverService, IssueStage, ProjectionDelta, QueueEntry, RepoConfig, Store};
use crate::config::ProviderKind;
use crate::drive::{findings_section, follow_through_merge, mark_part, mirror_targets, only_part, settle_issue};
use crate::git::valid_oid;
use crate::host::anvil::AnvilHost;
use crate::host::owner::OwnerPr;
use crate::host::RepoHost;
use crate::model::{EventRecord, HostIssue};
use crate::records::outbound::SameTree;
use crate::records::part::PrText;
use crate::same_tree;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

pub struct OwnerMerge {
    pub repo: String,
    pub issue: u64,
    pub pr: u64,
    pub head: String,
    pub actor: String,
    pub reason: String,
}

#[derive(serde::Serialize)]
pub struct OwnerReceipt {
    pub status: &'static str,
    pub merge_sha: Option<String>,
    pub follow_up: Vec<String>,
}

struct Ready {
    entry: QueueEntry,
    issue: HostIssue,
    pr: OwnerPr,
}

impl OwnerMerge {
    pub(crate) fn operator(&self) -> &'static str {
        match self.actor.as_str() {
            "agent" => "owner-delegated-agent",
            "owner" => "owner-cli",
            _ => "unknown",
        }
    }

    fn validate(&self, cfg: &RepoConfig) -> Result<()> {
        ensure!(self.operator() != "unknown", "identify the owner or delegated agent");
        ensure!(
            self.issue != 0 && self.pr != 0 && valid_oid(&self.head),
            "supply issue, PR and full head SHA"
        );
        ensure!(
            self.reason.trim().len() >= 3 && self.reason.len() <= 320 && !self.reason.contains(char::is_control),
            "provide a brief single-line owner authorization reason"
        );
        ensure!(
            matches!(cfg.provider, ProviderKind::Anvil) && cfg.integration == "staging",
            "only Anvil staging is supported"
        );
        ensure!(!cfg.paused, "repository paused");
        Ok(())
    }

    fn data(&self, cfg: &RepoConfig) -> Value {
        json!({"pr":self.pr,"head_sha":self.head,"integration":"staging","actor":self.operator(),
            "reason":cfg.scrub(self.reason.trim()),"source":"owner-override"})
    }

    fn check_entry(&self, cfg: &RepoConfig, e: &QueueEntry) -> Result<()> {
        ensure!(
            e.repo == self.repo
                && e.issue == self.issue
                && e.pr_number == Some(self.pr)
                && e.head_sha.as_deref() == Some(self.head.as_str()),
            "queue identity or head changed"
        );
        ensure!(
            matches!(
                e.stage,
                IssueStage::Checking | IssueStage::Review | IssueStage::ReadyToMerge
            ),
            "queue stage does not permit a review waiver"
        );
        ensure!(
            !e.pr_draft && e.lane.is_none() && e.workflow.spike.is_none() && e.workflow.update_conflict.is_none(),
            "draft PR, lane or unfinished repair"
        );
        ensure!(
            e.workflow.pending_merge.is_none(),
            "an automated merge is unconfirmed, let the next drive reconcile it"
        );
        ensure!(
            e.workflow.still_holds().is_none(),
            "the PR still holds the change for an issue taken out of its bundle"
        );
        ensure!(
            e.last_verdict.is_none()
                && findings_section(e, &self.head).is_empty()
                && !e.failed_heads.contains(&self.head),
            "existing review, failure or unresolved findings"
        );
        let verified = e.workflow.verify.as_ref().is_some_and(|v| v.sha == self.head && v.pass);
        ensure!(
            (e.workflow.verify.is_none() && !cfg.role_enabled("verify")) || verified,
            "required verification is absent or failed"
        );
        Ok(())
    }

    fn ready(&self, cfg: &RepoConfig, s: &Store) -> Result<QueueEntry> {
        let e = s.queue_get(&self.repo, self.issue)?.context("queue entry missing")?;
        self.check_entry(cfg, &e)?;
        ensure!(
            !s.has_open_ask(&self.repo, self.issue)? && s.land_hold_for(&self.repo)?.is_none(),
            "open ask or landing hold"
        );
        if let Some(refusal) = crate::ratchet::invariants::merge_law_refusal(s, &self.repo, self.issue, &self.head)? {
            anyhow::bail!(refusal);
        }
        let bundled = s.bundle_done(&self.repo)?;
        for &dep in &e.blocked_by {
            ensure!(
                bundled.contains(&dep)
                    || s.queue_get(&self.repo, dep)?
                        .is_some_and(|d| d.stage == IssueStage::Merged)
                        && s.bundle_members(&self.repo, dep)?.is_empty(),
                "unresolved dependency"
            );
        }
        let events = s.events_of_kinds(
            &self.repo,
            &["checks-pass", "checks-fail", "review-verdict", "verify-verdict"],
        )?;
        let mut matching = events.iter().rev().filter(|x| {
            x.issue == Some(self.issue) && x.data.get("head_sha").and_then(Value::as_str) == Some(&self.head)
        });
        ensure!(
            !matching
                .clone()
                .any(|x| x.kind.ends_with("-verdict") && x.data.get("verdict").and_then(Value::as_str) != Some("PASS")),
            "verdict requires repair"
        );
        ensure!(
            matching
                .find(|x| x.kind.starts_with("checks-"))
                .is_some_and(|x| x.kind == "checks-pass" && x.data.get("pr").and_then(Value::as_u64) == Some(self.pr)),
            "no current passing Drover gate for this PR"
        );
        Ok(e)
    }

    fn event(&self, s: &Store, kind: &str, data: &Value) -> Result<EventRecord> {
        s.append_event(&self.repo, Some(self.issue), kind, self.operator(), data)
    }

    fn commit_result(
        &self,
        s: &Store,
        prepared: &Ready,
        same: Option<&SameTree>,
        mut data: Value,
        merged: &OwnerPr,
        reconciled: bool,
    ) -> Result<QueueEntry> {
        s.in_immediate_tx(|s| {
            let mut e = s
                .queue_get(&self.repo, self.issue)?
                .context("queue entry disappeared after merge")?;
            ensure!(e == prepared.entry, "queue changed after merge, reconcile with Anvil");
            e.stage = IssueStage::Merged;
            e.waiting = None;
            e.workflow.heavy_bypasses = 0;
            e.updated_at = Store::now_ts();
            s.queue_upsert(&e)?;
            let fields = data.as_object_mut().context("invalid merge audit")?;
            fields.insert("merge_sha".into(), json!(merged.merge_sha));
            fields.insert("review_waived".into(), json!(true));
            fields.insert("reconciled".into(), json!(reconciled));
            if reconciled {
                fields.insert("source".into(), json!("observed-after-owner-request"));
            }
            fields.insert("title".into(), json!(e.title));
            fields.insert("labels".into(), json!(prepared.issue.labels));
            self.event(s, "merged", &data)?;
            if let Some(same) = same {
                s.record_same_tree(&self.repo, Some(self.issue), self.operator(), same)?;
            }
            crate::ratchet::store::on_merge(
                s,
                &self.repo,
                self.issue,
                self.pr,
                &self.head,
                &prepared.pr.body,
                self.operator(),
            )?;
            Ok(e)
        })
    }
}

impl DroverService {
    fn owner_ready(&self, r: &OwnerMerge, cfg: &RepoConfig, host: &AnvilHost) -> Result<Ready> {
        let entry = self.with_store(|s| r.ready(cfg, s))?;
        let pr = crate::host::owner::owner_pr(host, r, false)?;
        ensure!(
            entry.workflow.pr_head_branch.as_deref() == Some(&pr.head_branch),
            "head branch missing or changed"
        );
        ensure!(
            !self
                .ci
                .current()?
                .iter()
                .any(|c| c.repo == r.repo && c.issue == r.issue),
            "local CI is running"
        );
        let lanes = self.lanes.list_lanes(Some(&r.repo))?;
        ensure!(
            !lanes
                .iter()
                .any(|l| l.issue == Some(r.issue) || l.pr_number == Some(r.pr)),
            "Shed lane has not been harvested"
        );
        if let Some(p) = self.worktrees.issue_worktree(&r.repo, cfg, r.issue) {
            if p.try_exists()? {
                ensure!(
                    !std::path::Path::new(
                        crate::git::git_with_auth(
                            cfg,
                            &["rev-parse", "--path-format=absolute", "--git-path", "MERGE_HEAD"],
                            Some(&p)
                        )?
                        .trim()
                    )
                    .try_exists()?
                        && self.worktrees.is_dirty(cfg, &p)? == Some(false)
                        && self.worktrees.checked_out_head(cfg, &p)?.as_deref() == Some(&r.head),
                    "worktree not clean at the requested head"
                );
            }
        }
        let issue = host.get_issue(r.issue)?;
        ensure!(issue.number == r.issue && issue.state == "open", "issue is not open");
        crate::host::owner::owner_checks(host, r)?;
        Ok(Ready { entry, issue, pr })
    }

    pub fn owner_merge(&self, r: &OwnerMerge, apply: bool) -> Result<OwnerReceipt> {
        let all = self.read_cfg()?;
        let caller_in_lane =
            std::env::var_os("DROVER_MANAGED_LANE").is_some() || std::env::current_dir()?.starts_with(&all.work_dir);
        self.owner_merge_checked(r, apply, caller_in_lane)
    }

    pub(crate) fn owner_merge_checked(
        &self,
        r: &OwnerMerge,
        apply: bool,
        caller_in_lane: bool,
    ) -> Result<OwnerReceipt> {
        let all = self.read_cfg()?;
        let cfg = all.repo(&r.repo)?;
        let host = crate::host::anvil_host(cfg)?;
        let mut data = r.data(cfg);
        let drive_guard = self.drive_guard(None)?;
        let preflight = (|| {
            ensure!(!caller_in_lane, "owner operation unavailable inside lanes");
            r.validate(cfg)?;
            let ready = self.owner_ready(r, cfg, &host)?;
            if apply {
                self.with_store_projected(|s| {
                    let ev = s.in_immediate_tx(|s| {
                        ensure!(r.ready(cfg, s)? == ready.entry, "queue changed during preflight");
                        r.event(s, "owner-merge-requested", &data)
                    })?;
                    Ok(((), Some(ProjectionDelta::AppendEvent(ev))))
                })?;
            }
            Ok::<_, anyhow::Error>(ready)
        })();
        let ready = match preflight {
            Ok(ready) => ready,
            Err(e) => {
                if apply {
                    let detail = cfg.scrub(&e.to_string());
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("refusal".into(), json!(detail));
                    }
                    self.owner_audit(r, "owner-merge-refused", &data)?;
                }
                return Err(e);
            }
        };
        if !apply {
            return Ok(OwnerReceipt {
                status: "eligible, no merge attempted",
                merge_sha: None,
                follow_up: Vec::new(),
            });
        }
        let (body, home) = (&ready.pr.body, &cfg.web_base());
        let part = only_part(self.store_access(), &r.repo, r.issue, PrText { body, home })?;
        mark_part(&mut data, part);
        let (mut entry, merge_sha, reconciled) = self.confirm_owner_merge(cfg, &host, r, &ready, &data)?;
        self.invalidate_open_prs_cache(&r.repo);
        drop(drive_guard);
        let follow_up = self.owner_follow_up(cfg, &host, r, &mut entry, part)?;
        Ok(OwnerReceipt {
            status: if reconciled {
                "merged, verified by readback"
            } else {
                "merged"
            },
            merge_sha,
            follow_up,
        })
    }

    fn confirm_owner_merge(
        &self,
        cfg: &RepoConfig,
        host: &AnvilHost,
        r: &OwnerMerge,
        ready: &Ready,
        data: &Value,
    ) -> Result<(QueueEntry, Option<String>, bool)> {
        let confirmed = crate::host::owner::owner_post(host, r)
            .map(|p| (p, false))
            .or_else(|_| crate::host::owner::owner_pr(host, r, true).map(|p| (p, true)));
        let result = confirmed.and_then(|(merged, reconciled)| {
            ensure!(
                merged.head_branch == ready.pr.head_branch,
                "branch mismatch in Anvil receipt"
            );
            let same = merged
                .merge_sha
                .as_deref()
                .and_then(|sha| same_tree::compare(cfg, r.pr, &r.head, sha));
            let entry =
                self.with_store(|s| r.commit_result(s, ready, same.as_ref(), data.clone(), &merged, reconciled))?;
            Ok((entry, merged.merge_sha, reconciled))
        });
        match result {
            Ok(ok) => Ok(ok),
            Err(e) => {
                self.owner_audit(r, "owner-merge-unconfirmed", data)?;
                Err(e.context("merge unconfirmed, inspect the PR and history before any retry"))
            }
        }
    }

    fn owner_audit(&self, r: &OwnerMerge, kind: &str, data: &Value) -> Result<()> {
        self.append_event(&r.repo, Some(r.issue), kind, r.operator(), data)
    }

    fn owner_follow_up(
        &self,
        cfg: &RepoConfig,
        host: &AnvilHost,
        r: &OwnerMerge,
        entry: &mut QueueEntry,
        part: bool,
    ) -> Result<Vec<String>> {
        let mut report = DriveReport::default();
        let (store, actor) = (self.store_access(), r.operator());
        settle_issue(host, store, actor, entry, (r.pr, part), &mut report)?;
        follow_through_merge(&r.repo, store, host, entry, r.pr, actor, &mut report)?;
        match mirror_targets(cfg) {
            Ok(targets) => {
                for (remote, branch, leak_check) in targets {
                    if host.trigger_mirror(remote, branch, leak_check).is_err() {
                        report.actions.push("staging mirror pending, verify mirror-sync".into());
                    }
                }
            }
            Err(why) => report.actions.push(format!("staging mirror pending: {why:#}")),
        }
        Ok(report.actions)
    }
}
