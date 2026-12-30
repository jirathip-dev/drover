use super::{DriveReport, LaneCtx};
use crate::config::AutoAnswer;
use crate::db::{ExpectedPrState, Store};
use crate::flow::{FlowAction, IssueFacts};
use crate::model::events::ESCALATE_ASK_KIND;
use crate::model::QueueEntry;
use anyhow::Result;
use serde_json::{json, Value};

impl LaneCtx<'_> {
    pub(super) fn answer_by_rule(
        &self,
        rule: &AutoAnswer,
        (entry, mut answered): (&mut QueueEntry, QueueEntry),
        expected: &ExpectedPrState,
        evidence: &Value,
        actor: &str,
        report: &mut DriveReport,
    ) -> Result<bool> {
        answered.updated_at = Store::now_ts();
        let given = self
            .store
            .with(|s| s.queue_save_auto_answer(&answered, expected, rule, evidence, actor))?;
        if given {
            *entry = answered;
            report.actions.push(format!(
                "{}#{}: `{}` answered by rule: {}",
                self.repo_name, entry.issue, rule.kind, rule.answer
            ));
        }
        Ok(given)
    }

    pub(super) fn decide_round(
        &self,
        entry: &mut QueueEntry,
        expected: &mut ExpectedPrState,
        facts: &mut IssueFacts,
        decide: impl Fn(&IssueFacts) -> FlowAction,
        actor: &str,
        report: &mut DriveReport,
    ) -> Result<FlowAction> {
        let decided = decide(facts);
        let (FlowAction::EscalateAsk { options, .. }, Some(pr)) = (&decided, &facts.pr) else {
            return Ok(decided);
        };
        let Some(rule) = self.cfg.auto_answer(ESCALATE_ASK_KIND, options) else {
            return Ok(decided);
        };
        let mut granted = facts.clone();
        granted.entry.grant_round();
        let next = decide(&granted);
        let FlowAction::SpawnFix { reason, .. } = &next else {
            return Ok(decided);
        };
        let (repo, head) = (self.repo_name, &pr.head_sha);
        let Some(last) = entry.round_with_other_failure(head, reason) else {
            return Ok(decided);
        };
        if self
            .store
            .with(|s| s.only_updated(repo, entry.issue, &last.head, head))?
        {
            return Ok(decided);
        }
        let evidence = json!({
            "rounds": entry.round,
            "before": {"head_sha": last.head, "failure": last.reason},
            "now": {"head_sha": head, "failure": reason},
        });
        let answered = granted.entry.clone();
        if !self.answer_by_rule(rule, (entry, answered), expected, &evidence, actor, report)? {
            return Ok(decided);
        }
        *expected = ExpectedPrState::from_entry(entry);
        *facts = granted;
        Ok(next)
    }
}

#[cfg(test)]
mod tests;
