use super::merging::{self, Seen};
use super::{save_member, show, BatchCtx, LANDED_TITLE};
use crate::db::Store;
use crate::drive::closing::left_open_text;
use crate::drive::{
    attach_issue_labels, follow_through_merge, land_hold_wait_reason, landing, mark_part, only_part, DriveReport,
};
use crate::flow::{batch_grant, unresolved_blockers};
use crate::host::MergeDeferred;
use crate::model::{HostPr, IssueStage};
use crate::process::Stopped;
use crate::records::batch::{Batch, Member, Phase};
use crate::records::part::PrText;
use crate::same_tree;
use anyhow::{anyhow, ensure, Result};
use drover_laws::merge::{MayMerge, Refused};
use serde_json::json;

type Granted = std::result::Result<Option<MayMerge>, String>;

enum Gate {
    Go(MayMerge),
    Hold(String),
    Stale(String),
}

impl BatchCtx<'_> {
    fn member_grant(&self, batch: &Batch, m: &Member) -> Result<Granted> {
        let found = self
            .lane
            .store
            .with(|s| s.queue_get_with_open_ask(self.repo(), m.issue))?;
        let Some((entry, ask)) = found else {
            return Ok(Err("left the queue".into()));
        };
        if ask {
            return Ok(Err("waits on an owner ask".into()));
        }
        if let Some(by) = entry.claimed_by.as_deref() {
            return Ok(Err(format!("is claimed by {by}")));
        }
        if entry.stage != IssueStage::Checking || entry.lane.is_some() || entry.pr_number != Some(m.pr) {
            return Ok(Err(format!("is now {}", entry.stage.as_str())));
        }
        let done = self
            .lane
            .store
            .with(|s| s.queue_done_issue_numbers(self.repo(), crate::rethink::FOLLOW_THROUGH_PENDING))?;
        if !unresolved_blockers(&entry, &done).is_empty() {
            return Ok(Err("is blocked".into()));
        }
        let refusal = self
            .lane
            .store
            .with(|s| crate::ratchet::invariants::merge_law_refusal(s, self.repo(), m.issue, &m.head))?;
        if let Some(why) = refusal {
            return Ok(Err(why));
        }
        let granted = batch_grant(
            &entry,
            &m.head,
            batch.head(batch.members.len())?,
            &self.cfg().integration,
            self.cfg().role_enabled("verify"),
            batch.good == batch.members.len(),
        );
        Ok(match granted {
            Ok(grant) => Ok(Some(grant)),
            Err(Refused::CiNotGreen) => Ok(None),
            Err(_) => Err("has no passing review at its head".into()),
        })
    }

    fn member_pr_changed(&self, m: &Member) -> Result<Option<String>> {
        let pr = self.host.get_pr(m.pr)?;
        if !reviewed_target(&pr, m, &self.cfg().integration) {
            return Ok(Some(format!("changed: PR #{} is not the reviewed one", m.pr)));
        }
        self.ci_hold(m.issue, &pr)
    }

    fn remote_change(&self, batch: &Batch) -> Result<Option<String>> {
        let mut failed = None;
        match self.tree()?.base(self.repo(), self.cfg()) {
            Ok(base) if base != batch.base => return Ok(Some(format!("`{}` moved", self.cfg().integration))),
            Ok(_) => {}
            Err(err) => failed = Some(err),
        }
        for m in &batch.members {
            match self.member_pr_changed(m) {
                Ok(Some(why)) => return Ok(Some(format!("#{} {why}", m.issue))),
                Ok(None) => {}
                Err(err) => failed = failed.or(Some(err)),
            }
        }
        failed.map_or(Ok(None), Err)
    }

    fn grants(&self, batch: &Batch) -> Result<Granted> {
        let (now, then) = (&self.cfg().integration, &batch.integration);
        if now != then {
            return Ok(Err(format!("the integration branch is now `{now}`, not `{then}`")));
        }
        let mut last = Err("the batch is empty".to_string());
        for m in &batch.members {
            last = self
                .member_grant(batch, m)?
                .map_err(|why| format!("#{} {why}", m.issue));
            if last.is_err() {
                return Ok(last);
            }
        }
        Ok(self.remote_change(batch)?.map_or(last, Err))
    }

    pub(super) fn stale(&self, batch: &Batch) -> Result<Option<String>> {
        Ok(self.grants(batch)?.err())
    }

    fn gate(&self, batch: &Batch) -> Result<Gate> {
        ensure!(
            batch.good == batch.members.len(),
            "batch {} has not passed its check",
            batch.id
        );
        let grant = match self.grants(batch)? {
            Ok(Some(grant)) => grant,
            Ok(None) => anyhow::bail!("batch {} has no merge grant", batch.id),
            Err(why) => return Ok(Gate::Stale(why)),
        };
        let hold = self.lane.store.with(|s| s.land_hold_for(self.repo()))?;
        Ok(hold.map_or(Gate::Go(grant), |h| Gate::Hold(land_hold_wait_reason(&h))))
    }

    fn open_pr(&self, branch: &str) -> Result<Option<HostPr>> {
        let open = self.host.list_open_prs()?;
        Ok(open.into_iter().find(|p| p.head_branch == branch))
    }

    fn read_member(&self, m: &mut Member) -> Result<()> {
        let now = self.host.get_pr(m.pr)?;
        m.part = only_part(self.lane.store, self.repo(), m.issue, PrText::of(&now))?;
        m.body = now.body;
        Ok(())
    }

    fn text_now(&self, batch: &mut Batch) -> Result<std::result::Result<(String, String), String>> {
        self.host.invalidate_cache();
        for m in &mut batch.members {
            self.read_member(m)?;
        }
        self.cfg().all_private_names()?;
        let (title, body) = batch.pr_text()?;
        let clean = crate::git_push::ensure_clean_pr_text(self.cfg(), Some(&title), Some(&body));
        Ok(match clean {
            Ok(()) => Ok((title, body)),
            Err(leak) => Err(format!("its PR text is unsafe: {leak:#}")),
        })
    }

    fn batch_pr(&self, batch: &Batch, branch: &str, (title, body): (&str, &str)) -> Result<HostPr> {
        let pr = match self.open_pr(branch)? {
            Some(pr) => pr,
            None => self.host.create_pr(title, body, branch, &self.cfg().integration)?,
        };
        ensure_checked(batch, &pr, pr.number)?;
        Ok(pr)
    }

    pub(super) fn land(&self, batch: &mut Batch, report: &mut DriveReport) -> Result<()> {
        match self.gate(batch)? {
            Gate::Go(_) => {}
            Gate::Hold(why) => return self.note(batch, &why),
            Gate::Stale(why) => return self.dissolve(batch, &why, false, report),
        }
        if !self.passes_premerge(batch, report)? {
            return Ok(());
        }
        let (title, body) = match self.text_now(batch)? {
            Ok(text) => text,
            Err(why) => return self.dissolve(batch, &why, true, report),
        };
        let head = batch.head(batch.members.len())?.to_string();
        let branch = batch.branch()?;
        self.tree()?.push(self.repo(), self.cfg(), &head, &branch)?;
        let pr = self.batch_pr(batch, &branch, (&title, &body))?;
        batch.pr = Some(pr.number);
        batch.phase = Phase::Landing;
        self.tx(|s| {
            s.batch_put(batch)?;
            show(s, batch, &format!("landing as PR #{}", pr.number))
        })?;
        self.host
            .post_commit_status(&head, "success", "drover/checks", "batch checks passed")?;
        self.merge(batch, pr.number, report)
    }

    pub(super) fn merge_again(&self, batch: &mut Batch, number: u64, report: &mut DriveReport) -> Result<()> {
        match self.gate(batch)? {
            Gate::Go(_) => {}
            Gate::Hold(why) => return self.note(batch, &why),
            Gate::Stale(why) => return self.only_look(batch, number, &why),
        }
        match self.fails_premerge_again(batch) {
            Err(err) if err.is::<Stopped>() => Ok(()),
            Err(err) => Err(err),
            Ok(Some(why)) => self.only_look(batch, number, &why),
            Ok(None) => self.merge(batch, number, report),
        }
    }

    fn merge(&self, batch: &mut Batch, number: u64, report: &mut DriveReport) -> Result<()> {
        let grant = match self.gate(batch)? {
            Gate::Go(grant) => grant,
            Gate::Hold(why) => return self.note(batch, &why),
            Gate::Stale(why) if batch.merge_sent.is_some() => return self.only_look(batch, number, &why),
            Gate::Stale(why) => return self.dissolve(batch, &why, false, report),
        };
        let text = self.text_now(batch)?;
        let pr = match self.batch_pr_now(batch, number)? {
            Seen::Landed => return self.landed(batch, number, report),
            Seen::Gone(why) => return self.dissolve(batch, &why, true, report),
            Seen::Open(pr) => pr,
        };
        match ensure_checked(batch, &pr, number) {
            Err(changed) if batch.merge_sent.is_some() => {
                return self.only_look(batch, number, &changed.to_string());
            }
            checked => checked?,
        }
        match text {
            Ok((_, body)) if same_text(&pr.body, &body) => {}
            Ok((_, body)) => self.host.edit_pr(number, None, Some(&body))?,
            Err(why) if batch.merge_sent.is_some() => return self.only_look(batch, number, &why),
            Err(why) => return self.dissolve(batch, &why, true, report),
        }
        let target = batch.target(number)?;
        let sent = batch.merge_sent.unwrap_or_else(Store::now_ts);
        if batch.merge_sent.is_none() {
            batch.merge_sent = Some(sent);
            self.tx(|s| s.batch_put(batch))?;
        } else if merging::overdue(sent) {
            return self.await_merge(batch, sent, true, report);
        }
        let Err(err) = self.host.merge_pr(&target, &grant) else {
            return self.confirm_merge(batch, number, report);
        };
        if err.is::<MergeDeferred>() {
            return Err(err);
        }
        let why = self.cfg().scrub(&format!("the host refused PR #{number}: {err:#}"));
        batch.merge_refused = Some(why);
        self.tx(|s| s.batch_put(batch))?;
        self.await_merge(batch, sent, true, report)
    }

    pub(super) fn landed(&self, batch: &mut Batch, number: u64, report: &mut DriveReport) -> Result<()> {
        let cfg = self.cfg_of(batch);
        let integration = &cfg.integration;
        let mut merged = Vec::new();
        for m in &mut batch.members {
            if let Err(err) = self.read_member(m) {
                let why = self.cfg().scrub(&format!("{err:#}"));
                let (repo, issue, pr) = (self.repo(), m.issue, m.pr);
                report.actions.push(format!(
                    "{repo}#{issue}: can't read PR #{pr} after the merge, using what it said before: {why}"
                ));
            }
        }
        for m in &batch.members {
            let mut data = json!({"pr": m.pr, "head_sha": m.head, "title": m.title, "integration": integration,
                "batch": batch.id, "batch_pr": number});
            mark_part(&mut data, m.part);
            attach_issue_labels(self.host, m.issue, &mut data);
            merged.push((m, data));
        }
        batch.phase = Phase::Settling;
        batch.pr = Some(number);
        let target = batch.target(number)?;
        let head = &target.head;
        let same = same_tree::landed(&cfg, self.host, &target);
        self.tx(|s| {
            for (m, data) in &merged {
                if finish_entry(s, self.repo(), m)? {
                    self.event(s, Some(m.issue), "merged", data)?;
                    crate::ratchet::store::on_merge(s, self.repo(), m.issue, m.pr, &m.head, &m.body, self.actor)?;
                }
            }
            if let Some(same) = &same {
                s.record_same_tree(self.repo(), None, self.actor, same)?;
            }
            s.batch_put(batch)?;
            self.event(
                s,
                None,
                "batch-landed",
                &json!({"batch": batch.id, "pr": number, "head_sha": head, "base_sha": batch.base,
                    "issues": batch.members.iter().map(|m| m.issue).collect::<Vec<_>>()}),
            )
        })?;
        for m in &batch.members {
            let (repo, issue) = (self.repo(), m.issue);
            report.landed(
                issue,
                format!(
                    "{repo}#{issue}: merged PR #{} ({}) into {integration} with batch PR #{number}",
                    m.pr, m.head
                ),
            );
        }
        landing::push_mirrors(self.repo(), &cfg, report);
        self.settle(batch, report)
    }

    pub(super) fn settle(&self, batch: &mut Batch, report: &mut DriveReport) -> Result<()> {
        let number = batch.pr.ok_or_else(|| anyhow!("batch {} has no PR", batch.id))?;
        let mut first_error = None;
        for index in 0..batch.members.len() {
            if let Err(err) = self.settle_member(batch, index, number, report) {
                first_error = first_error.or(Some(err));
            }
        }
        if !batch.tree_checked {
            let head = batch.head(batch.members.len())?.to_string();
            let same = self
                .tree()?
                .landed(self.repo(), &self.cfg_of(batch), &batch.base, &head)?;
            batch.tree_checked = true;
            self.tx(|s| {
                if !same {
                    let data = json!({"batch": batch.id, "pr": number, "head_sha": head, "base_sha": batch.base});
                    self.event(s, None, "batch-tree-mismatch", &data)?;
                }
                s.batch_put(batch)
            })?;
            if !same {
                report.actions.push(format!(
                    "{}: batch PR #{number} landed a tree other than the checked one, `{}` moved during the merge",
                    self.repo(),
                    batch.integration
                ));
            }
        }
        if let Some(err) = first_error {
            return Err(err);
        }
        self.worktrees
            .delete_branch(self.repo(), self.cfg(), &batch.branch()?)?;
        self.tx(|s| s.batch_delete(self.repo(), &batch.id))
    }

    fn settle_member(&self, batch: &mut Batch, index: usize, number: u64, report: &mut DriveReport) -> Result<()> {
        let Some(mut m) = batch.members.get(index).cloned().filter(|m| !m.done) else {
            return Ok(());
        };
        let result = self.finish_on_host(&mut m, &batch.integration, number, report);
        m.done = result.is_ok();
        if let Some(slot) = batch.members.get_mut(index) {
            *slot = m;
        }
        self.tx(|s| s.batch_put(batch))?;
        result
    }

    fn finish_on_host(&self, m: &mut Member, integration: &str, number: u64, report: &mut DriveReport) -> Result<()> {
        let pr = self.host.get_pr(m.pr)?;
        if !m.commented {
            let late = if pr.head_sha == m.head {
                String::new()
            } else {
                format!(" Commits up to `{}` were pushed later and did not land.", pr.head_sha)
            };
            let rest = if m.part {
                format!("\n\n{}", left_open_text(m.issue, m.pr))
            } else {
                String::new()
            };
            let text = format!(
                "Merged PR #{} (`{}`) into `{integration}` with batch PR #{number}.{late}{rest}",
                m.pr, m.head
            );
            m.commented = self.host.comment_issue(m.issue, &text).is_ok();
        }
        let closed = if m.part { Ok(()) } else { self.host.close_issue(m.issue) };
        if let Err(err) = closed {
            if !std::mem::replace(&mut m.close_failed, true) {
                let data = json!({"error": err.to_string()});
                self.tx(|s| self.event(s, Some(m.issue), "close-issue-failed", &data))?;
            }
            return Err(err);
        }
        let note = format!("This change landed at `{}` with batch PR #{number}.", m.head);
        self.retire_pr(&pr, &format!("{LANDED_TITLE}{number}: "), &note)?;
        let entry = self.lane.store.with(|s| s.queue_get(self.repo(), m.issue))?;
        if let Some(mut entry) = entry.filter(|e| e.stage == IssueStage::Merged) {
            follow_through_merge(
                self.repo(),
                self.lane.store,
                self.host,
                &mut entry,
                m.pr,
                self.actor,
                report,
            )?;
        }
        Ok(())
    }

    fn retire_pr(&self, pr: &HostPr, prefix: &str, note: &str) -> Result<()> {
        if !pr.state.eq_ignore_ascii_case("open") {
            return Ok(());
        }
        let title = (!pr.title.starts_with(prefix)).then(|| format!("{prefix}{}", pr.title));
        let body = (!pr.body.contains(note)).then(|| format!("{note}\n\n{}", pr.body));
        if title.is_some() || body.is_some() {
            self.host.edit_pr(pr.number, title.as_deref(), body.as_deref())?;
        }
        self.host.close_pr(pr.number)?;
        Ok(())
    }

    pub(super) fn retire(&self, batch: &mut Batch, report: &mut DriveReport) -> Result<()> {
        let branch = batch.branch()?;
        let pr = match batch.pr {
            Some(n) => match self.batch_pr_now(batch, n)? {
                Seen::Landed => return self.landed(batch, n, report),
                Seen::Gone(_) => None,
                Seen::Open(pr) => Some(*pr),
            },
            None => self.open_pr(&branch)?,
        };
        if let Some(pr) = pr {
            self.retire_pr(&pr, "SUPERSEDED: ", "This batch was dissolved. Do not merge it.")?;
        }
        self.worktrees.delete_branch(self.repo(), self.cfg(), &branch)?;
        self.tx(|s| s.batch_delete(self.repo(), &batch.id))
    }
}

pub(super) fn ensure_checked(batch: &Batch, pr: &HostPr, number: u64) -> Result<()> {
    ensure!(
        batch.target(number)?.matches(pr, &batch.integration),
        "batch PR #{number} is not at the checked head, branch and base"
    );
    Ok(())
}

fn same_text(on_host: &str, ours: &str) -> bool {
    on_host.trim().lines().eq(ours.trim().lines())
}

fn finish_entry(store: &Store, repo: &str, m: &Member) -> Result<bool> {
    save_member(store, repo, m.issue, |e| {
        e.stage = IssueStage::Merged;
        e.waiting = None;
        e.lane = None;
        e.workflow.batch_mark = None;
        e.workflow.batch = None;
        e.workflow.merge_landed();
        if e.head_sha.is_none() {
            e.head_sha = Some(m.head.clone());
        }
    })
}

fn reviewed_target(pr: &HostPr, m: &Member, integration: &str) -> bool {
    pr.state.eq_ignore_ascii_case("open")
        && pr.same_repo
        && !pr.draft
        && pr.head_sha == m.head
        && pr.head_branch == m.branch
        && pr.base_branch == integration
        && pr.issue.is_none_or(|n| n == m.issue)
}
