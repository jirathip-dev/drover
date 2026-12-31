use super::{parse_event_row, Store};
use crate::model::stop::{RATE_LIMITED, STALLED};
use crate::model::{EventRecord, QueueEntry};
use anyhow::Result;
use rusqlite::params;

const SAME_ROUND: [&str; 5] = ["pr", "branch", "head_sha", "round", "lane"];

/// The last fix lane of an issue and the round it was in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FixAttempt {
    /// The end of the last lane, its start, and what came before the round, as far as they exist, newest first.
    pub events: Vec<EventRecord>,
    /// Why the round began. Later lanes of the round may have started for another reason.
    pub reason: Option<String>,
}

fn text<'a>(event: &'a EventRecord, key: &str) -> Option<&'a str> {
    event.data.get(key).and_then(serde_json::Value::as_str)
}

fn respawned(end: &EventRecord, start: &EventRecord, later: &EventRecord) -> bool {
    end.kind == "lane-ended"
        && text(end, "stage") == Some("fix")
        && text(end, "reason").is_some_and(|why| [STALLED, RATE_LIMITED].contains(&why))
        && start.kind == "spawn-fix"
        && later.kind == "spawn-fix"
        && end.data.get("lane") == start.data.get("lane")
        && SAME_ROUND.iter().all(|key| {
            start
                .data
                .get(key)
                .is_some_and(|value| later.data.get(key) == Some(value))
        })
}

impl Store {
    /// Lanes that Drover stopped and started again in one round count as one lane.
    pub fn conflict_attempt(&self, entry: &QueueEntry) -> Result<FixAttempt> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, ts, repo, issue, kind, actor, data FROM events
             WHERE repo = ?1 AND issue = ?2
             AND kind IN ('lane-ended', 'spawn-fix', 'update-conflict', 'conflict-resumed', 'pure-update', 'queued', 'dequeued')
             ORDER BY seq DESC",
        )?;
        let mut rows = stmt.query_map(params![entry.repo, i64::try_from(entry.issue)?], parse_event_row)?;
        let mut events = rows.by_ref().take(3).collect::<rusqlite::Result<Vec<_>>>()?;
        let start = events.get(1).filter(|event| event.kind == "spawn-fix");
        let mut reason = start.and_then(|start| text(start, "reason")).map(String::from);
        while let [_, later, end] = events.as_slice() {
            let Some(start) = rows.next().transpose()? else { break };
            if !respawned(end, &start, later) {
                break;
            }
            reason = text(&start, "reason").map(String::from);
            events.truncate(2);
            events.extend(rows.next().transpose()?);
        }
        Ok(FixAttempt { events, reason })
    }

    /// Whether a check used the checkout of an issue after its last impl or fix lane there, and nobody queued the issue anew since.
    pub fn checked_after_lanes(&self, repo: &str, issue: u64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT COALESCE((SELECT kind IN ('checks-started', 'checks-taken-back') FROM events
             WHERE repo = ?1 AND issue = ?2
             AND kind IN ('checks-started', 'checks-taken-back', 'lane-ended', 'spawn-impl', 'spawn-fix',
                          'cloud-fix-started', 'queued', 'dequeued')
             ORDER BY seq DESC LIMIT 1), 0)",
            params![repo, i64::try_from(issue)?],
            |r| r.get(0),
        )?)
    }

    /// Whether an ask of an issue was answered after its last impl or fix lane, and nobody queued the issue anew since.
    pub fn answered_after_lanes(&self, repo: &str, issue: u64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT COALESCE((SELECT kind = 'ask-answered' FROM events
             WHERE repo = ?1 AND issue = ?2
             AND kind IN ('ask-answered', 'lane-ended', 'spawn-impl', 'spawn-fix', 'cloud-fix-started', 'queued',
                          'dequeued')
             ORDER BY seq DESC LIMIT 1), 0)",
            params![repo, i64::try_from(issue)?],
            |r| r.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::IssueStage;
    use crate::test_support::queue_entry;
    use serde_json::json;

    fn start(store: &Store, round: u32, reason: &str) -> Result<()> {
        let data = json!({"pr": 2, "branch": "b", "head_sha": "aaa", "round": round, "lane": "fix", "reason": reason});
        store.append_event("demo", Some(1), "spawn-fix", "t", &data).map(|_| ())
    }

    fn end(store: &Store, why: Option<&str>) -> Result<()> {
        let data = json!({"lane": "fix", "stage": "fix", "reason": why});
        store
            .append_event("demo", Some(1), "lane-ended", "t", &data)
            .map(|_| ())
    }

    fn found(store: &Store) -> Result<(Vec<String>, Option<String>)> {
        let attempt = store.conflict_attempt(&queue_entry("demo", 1, 1, IssueStage::Fix))?;
        Ok((attempt.events.into_iter().map(|e| e.kind).collect(), attempt.reason))
    }

    #[test]
    fn issue_148_respawns_of_one_round_lead_back_to_what_began_it() -> Result<()> {
        let store = Store::open_memory()?;
        assert_eq!(found(&store)?, (Vec::new(), None));
        store.append_event("demo", Some(1), "update-conflict", "t", &json!({}))?;
        start(&store, 1, "conflict")?;
        for why in [STALLED, RATE_LIMITED, STALLED] {
            end(&store, Some(why))?;
            start(&store, 1, "edits")?;
        }
        end(&store, None)?;
        let whole = ["lane-ended", "spawn-fix", "update-conflict"]
            .map(String::from)
            .to_vec();
        assert_eq!(found(&store)?, (whole, Some("conflict".into())));

        start(&store, 2, "edits")?;
        end(&store, Some(STALLED))?;
        let ended = ["lane-ended", "spawn-fix", "lane-ended"].map(String::from).to_vec();
        assert_eq!(
            found(&store)?,
            (ended.clone(), Some("edits".into())),
            "a lane that ended by itself"
        );
        start(&store, 3, "more")?;
        end(&store, Some(STALLED))?;
        assert_eq!(found(&store)?, (ended, Some("more".into())), "another round");
        Ok(())
    }

    #[test]
    fn issue_589_a_check_counts_as_the_last_user_of_a_checkout_until_a_lane_or_a_new_start() -> Result<()> {
        let store = Store::open_memory()?;
        let last = |kind: &str| {
            store.append_event("demo", Some(1), kind, "t", &json!({}))?;
            store.checked_after_lanes("demo", 1)
        };
        for start in ["checks-started", "checks-taken-back"] {
            assert!(last(start)?, "{start}");
            for since in ["checks-stale", "checks-fail", "ask-opened", "ask-answered"] {
                assert!(last(since)?, "{since}");
            }
            for user in ["spawn-fix", "lane-ended", "cloud-fix-started", "queued"] {
                assert!(last("checks-started")? && !last(user)?, "{user}");
            }
        }
        assert!(!store.checked_after_lanes("demo", 2)?);
        Ok(())
    }

    #[test]
    fn issue_589_an_answer_counts_until_a_lane_or_a_new_start() -> Result<()> {
        let store = Store::open_memory()?;
        let last = |kind: &str| {
            store.append_event("demo", Some(1), kind, "t", &json!({}))?;
            store.answered_after_lanes("demo", 1)
        };
        assert!(!last("ask-opened")?);
        for since in ["spawn-fix", "lane-ended", "cloud-fix-started", "queued"] {
            assert!(
                last("ask-answered")? && last("checks-fail")? && !last(since)?,
                "{since}"
            );
        }
        assert!(last("ask-answered")? && !store.answered_after_lanes("demo", 2)?);
        Ok(())
    }
}
