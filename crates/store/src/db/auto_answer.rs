use super::{ExpectedPrState, Store};
use crate::model::QueueEntry;
use anyhow::Result;
use drover_base::config::AutoAnswer;
use rusqlite::params;
use serde_json::{json, Value};

const EVENT: &str = "ask-auto-answered";

impl Store {
    /// Save `entry` as the answer of `rule` leaves it, and record that answer. `false` when the PR used up the limit or the entry changed.
    pub fn queue_save_auto_answer(
        &self,
        entry: &QueueEntry,
        expected: &ExpectedPrState,
        rule: &AutoAnswer,
        evidence: &Value,
        actor: &str,
    ) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let given: u32 = s.conn.query_row(
                "SELECT COUNT(*) FROM events WHERE repo = ?1 AND issue = ?2 AND kind = ?3
                 AND json_extract(data, '$.pr') = ?4 AND json_extract(data, '$.answer') = ?5",
                params![
                    entry.repo,
                    i64::try_from(entry.issue)?,
                    EVENT,
                    entry.pr_number.map(i64::try_from).transpose()?,
                    rule.answer
                ],
                |r| r.get(0),
            )?;
            if given >= rule.limit || !s.queue_save_drive_expected(entry, expected)? {
                return Ok(false);
            }
            let data = json!({"pr": entry.pr_number, "kind": rule.kind, "answer": rule.answer,
                "times": given.saturating_add(1), "limit": rule.limit, "evidence": evidence});
            s.append_event(&entry.repo, Some(entry.issue), EVENT, actor, &data)?;
            Ok(true)
        })
    }

    /// Whether the PR of an issue came from head `from` to head `to` only by Drover's merges of the integration branch.
    pub fn only_updated(&self, repo: &str, issue: u64, from: &str, to: &str) -> Result<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT json_extract(data, '$.from'), json_extract(data, '$.to') FROM events
             WHERE repo = ?1 AND issue = ?2 AND kind = 'pure-update' ORDER BY seq DESC",
        )?;
        let updates = stmt.query_map(params![repo, i64::try_from(issue)?], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        let mut at = to.to_string();
        for update in updates {
            if let (Some(before), Some(after)) = update? {
                if after.eq_ignore_ascii_case(&at) {
                    at = before;
                }
            }
        }
        Ok(at.eq_ignore_ascii_case(from))
    }
}
