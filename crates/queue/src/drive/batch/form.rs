use super::{check_alone, one_line, record_left_out, save_member, show, BatchCtx};
use crate::drive::{
    body_gate, checks, is_lane_live_for_entry, lane_error, lane_push, only_part, pr_body, DriveReport, IssueFacts,
    LaneInfo, PrSnapshot,
};
use crate::flow::{decide, FlowAction};
use crate::model::{AloneCode, CheckState, ChecksAlone, Failed, HostPr, IssueStage, QueueEntry};
use crate::ratchet::check::{Involvement, Pr};
use crate::records::batch::{numbers, short, Batch, Member, Phase};
use crate::records::part::PrText;
use crate::worktree::Bounds;
use anyhow::Result;
use serde_json::json;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet, VecDeque};

pub(crate) struct Pool<'a> {
    pub(crate) limit: usize,
    pub(crate) lanes_known: bool,
    pub(crate) lanes: &'a HashMap<String, LaneInfo>,
    pub(crate) done: &'a HashSet<u64>,
    pub(crate) verify: bool,
}

struct Candidate {
    entry: QueueEntry,
    pr: HostPr,
    reviewed: i64,
}

impl BatchCtx<'_> {
    fn tip<'c>(&self, known: &'c OnceCell<String>) -> Result<&'c str> {
        if let Some(sha) = known.get() {
            return Ok(sha);
        }
        let sha = self.tree()?.base(self.repo(), self.cfg())?;
        Ok(known.get_or_init(|| sha))
    }

    fn goes_alone(&self, entry: &QueueEntry, head: &str, tip: &OnceCell<String>) -> Result<bool> {
        let Some(mark) = entry.workflow.batch_mark.as_ref().filter(|m| m.holds(head)) else {
            return Ok(false);
        };
        mark.base.as_deref().map_or(Ok(true), |base| Ok(base == self.tip(tip)?))
    }

    fn candidate(
        &self,
        issue: u64,
        pool: &Pool<'_>,
        prs: &mut PrSnapshot<'_>,
        tip: &OnceCell<String>,
    ) -> Result<Option<Candidate>> {
        let store = self.lane.store;
        let Some((entry, open_ask)) = store.with(|s| s.queue_get_with_open_ask(self.repo(), issue))? else {
            return Ok(None);
        };
        let Some(pr) = entry.pr_number.and_then(|n| prs.lookup_tracked_pr(n).ok()) else {
            return Ok(None);
        };
        let unsettled = entry.workflow.merge_retry.as_ref().is_some_and(|r| r.is_for(&pr));
        let foreign = pr.issue.is_some_and(|n| n != issue);
        if open_ask
            || unsettled
            || foreign
            || lane_push::has_leak(&entry)
            || checks::is_errored(&entry)
            || lane_error::paused(&entry).is_some()
            || entry.workflow.body_gate.as_ref().is_some_and(|g| g.push_tries > 0)
            || pr.base_branch != self.cfg().integration
            || self.goes_alone(&entry, &pr.head_sha, tip)?
        {
            return Ok(None);
        }
        let Ok(checks) = pr_body::status(self.cfg(), self.host, self.worktrees, &entry, &pr, !pool.lanes_known) else {
            return Ok(None);
        };
        let facts = IssueFacts {
            pr: Some(pr.clone()),
            checks,
            lane_live: is_lane_live_for_entry(&entry, pool.lanes_known, pool.lanes),
            open_ask,
            integration: self.cfg().integration.clone(),
            max_rounds: self.cfg().max_rounds,
            pre_impl: None,
            verify: pool.verify,
            behind: false,
            overlap: None,
            review_first: true,
            now: 0,
            entry,
        };
        if facts.checks != CheckState::None
            || !facts.reviews_first()
            || !matches!(decide(&facts, false, pool.done), FlowAction::RunChecks { .. })
            || self.is_empty(&pr)
        {
            return Ok(None);
        }
        let reviewed = store
            .with(|s| s.last_verdict_seq(self.repo(), issue))?
            .unwrap_or(i64::MAX);
        Ok(Some(Candidate {
            entry: facts.entry,
            pr,
            reviewed,
        }))
    }

    fn involvement(&self, candidate: &Candidate) -> Result<Involvement> {
        let alone = |code, reason| Ok(Involvement::Alone(ChecksAlone::new(code, reason)));
        match self.ci_hold(candidate.entry.issue, &candidate.pr) {
            Ok(None) => {}
            Ok(Some(edit)) => return alone(AloneCode::CiEdit, format!("it {edit}")),
            Err(err) => return alone(AloneCode::Error, format!("{err:#}")),
        }
        let head = &candidate.pr.head_sha;
        let cwd = self.tree()?.checkout(self.repo(), self.cfg(), head)?;
        let store = self.lane.store;
        let bugs = store.with(|s| crate::ratchet::store::fixed_bug_issues(s, self.repo()))?;
        let mut lab = self.worktrees.ratchet_lab(self.cfg(), &cwd, bugs);
        if lab.is_some() {
            self.worktrees.confirm_base(self.cfg(), &cwd, &Bounds::default())?;
        }
        let pr = Pr {
            repo: self.repo(),
            issue: candidate.entry.issue,
            head_sha: head,
            body: &candidate.pr.body,
        };
        crate::ratchet::check::involvement(store, &pr, lab.as_deref_mut())
    }

    fn publish_body(
        &self,
        candidate: &mut Candidate,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let Candidate { entry, pr, .. } = candidate;
        let cwd = self.worktrees.issue_worktree(self.repo(), self.cfg(), entry.issue);
        let Some(cwd) = cwd.filter(|p| p.is_dir()) else {
            return Ok(true);
        };
        let (sync, _) = prs.publish_body(self.lane, &cwd, entry, pr, self.actor, report);
        if matches!(sync, pr_body::Sync::Deferred { .. }) {
            return Ok(false);
        }
        let early = body_gate::Early {
            ctx: self.lane,
            worktrees: self.worktrees,
            actor: self.actor,
        };
        early.fits_batch(entry, pr, &cwd)
    }

    fn stack(
        &self,
        base: &str,
        picked: Vec<Candidate>,
        limit: usize,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
    ) -> Result<Stack> {
        let mut stack = Stack::default();
        let mut at = base.to_string();
        for mut c in picked {
            if stack.members.len() >= limit {
                break;
            }
            if !self.publish_body(&mut c, prs, report)? {
                continue;
            }
            let issue = c.entry.issue;
            let branch = c.pr.head_branch.clone();
            let mut member = Member {
                issue,
                pr: c.pr.number,
                head: c.pr.head_sha.clone(),
                branch,
                title: c.entry.title.clone().unwrap_or_else(|| c.pr.title.clone()),
                body: c.pr.body.clone(),
                commit: String::new(),
                guarded: false,
                commented: false,
                close_failed: false,
                part: only_part(self.lane.store, self.repo(), issue, PrText::of(&c.pr))?,
                done: false,
            };
            match self.involvement(&c)? {
                Involvement::Free => {}
                Involvement::Guarded => member.guarded = true,
                Involvement::Alone(why) => {
                    let reason = one_line(&self.cfg().scrub(&why.reason));
                    stack.alone.push((member, ChecksAlone::new(why.code, reason)));
                    continue;
                }
            }
            let tree = self.tree()?;
            let cwd = tree.checkout(self.repo(), self.cfg(), &at)?;
            let message = format!("Merge PR #{} from {}", member.pr, member.branch);
            match tree.merge(self.cfg(), &cwd, &member.head, &message)? {
                Some(commit) => {
                    at.clone_from(&commit);
                    member.commit = commit;
                    stack.members.push(member);
                }
                None if stack.members.is_empty() => {
                    let why = ChecksAlone::new(AloneCode::Conflict, "it does not merge into the integration branch");
                    stack.alone.push((member, why));
                }
                None => {
                    let why = ChecksAlone::new(AloneCode::Conflict, "it conflicts with an earlier member");
                    stack.later.push((member, why));
                }
            }
        }
        Ok(stack)
    }

    pub(crate) fn form(
        &self,
        issue: u64,
        peers: &VecDeque<u64>,
        pool: &Pool<'_>,
        prs: &mut PrSnapshot<'_>,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let store = self.lane.store;
        if self.worktrees.batch_tree().is_none() || store.with(|s| s.land_hold_for(self.repo()))?.is_some() {
            return Ok(false);
        }
        let tip = OnceCell::new();
        let Some(first) = self.candidate(issue, pool, prs, &tip)? else {
            return Ok(false);
        };
        let mut picked = vec![first];
        for peer in peers.iter().filter(|n| **n != issue) {
            picked.extend(self.candidate(*peer, pool, prs, &tip)?);
        }
        if picked.len() < 2 {
            return Ok(false);
        }
        picked.sort_by_key(|c| (c.reviewed, c.entry.position, c.entry.issue));
        let base = self.tip(&tip)?.to_string();
        let stack = self.stack(&base, picked, pool.limit, prs, report)?;
        self.leave_out(&base, &stack)?;
        let Some(top) = stack.members.last().filter(|_| stack.members.len() > 1) else {
            return Ok(true);
        };
        if self
            .check_command(&self.tree()?.checkout(self.repo(), self.cfg(), &top.commit)?)
            .is_none()
        {
            return Ok(true);
        }
        let batch = Batch {
            repo: self.repo().to_string(),
            id: short(&top.commit).to_string(),
            base,
            integration: self.cfg().integration.clone(),
            phase: Phase::Checking,
            good: 0,
            bad: None,
            log: String::new(),
            measured: false,
            pr: None,
            errors: 0,
            retry_at: 0,
            merge_sent: None,
            merge_refused: None,
            merge_stale: None,
            tree_checked: false,
            failed: Failed::default(),
            members: stack.members.clone(),
        };
        self.save_new(&batch, &stack)?;
        report.actions.push(format!(
            "{}: batch {} holds {}",
            self.repo(),
            batch.id,
            numbers(batch.members.iter().map(|m| m.issue))
        ));
        Ok(true)
    }

    fn leave_out(&self, base: &str, stack: &Stack) -> Result<()> {
        self.tx(|s| {
            for (m, why) in &stack.alone {
                let until_moved = (why.code == AloneCode::Conflict).then_some(base);
                check_alone(s, self.repo(), self.actor, m, why, until_moved)?;
            }
            for (m, why) in &stack.later {
                record_left_out(s, self.repo(), self.actor, m, why)?;
            }
            Ok(())
        })
    }

    fn save_new(&self, batch: &Batch, stack: &Stack) -> Result<()> {
        let members: Vec<_> = batch
            .members
            .iter()
            .map(|m| json!({"issue": m.issue, "pr": m.pr, "head_sha": m.head}))
            .collect();
        let left_out: Vec<_> = stack
            .alone
            .iter()
            .chain(&stack.later)
            .map(|(m, why)| json!({"issue": m.issue, "pr": m.pr, "reason": why.reason}))
            .collect();
        let data = json!({"batch": batch.id, "base_sha": batch.base, "members": members, "left_out": left_out});
        self.tx(|s| {
            s.batch_put(batch)?;
            for m in &batch.members {
                save_member(s, self.repo(), m.issue, |e| {
                    if !matches!(e.stage, IssueStage::Parked | IssueStage::WaitingAsk) {
                        e.stage = IssueStage::Checking;
                    }
                })?;
            }
            show(s, batch, crate::check_runner::WORKER_WAIT)?;
            self.event(s, None, "batch-planned", &data)
        })
    }
}

#[derive(Default)]
struct Stack {
    members: Vec<Member>,
    alone: Vec<(Member, ChecksAlone)>,
    later: Vec<(Member, ChecksAlone)>,
}

#[cfg(test)]
pub(super) mod tests;
