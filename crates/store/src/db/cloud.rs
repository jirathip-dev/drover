use super::Store;
use crate::model::QueueEntry;
use crate::records::cloud::{mark_unclosed, remember_left};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use serde_json::json;

impl Store {
    pub fn queue_remember_cloud_left(&self, repo: &str, issue: Option<u64>, left: &str) -> Result<()> {
        self.in_immediate_tx(|s| {
            let entry = issue.map(|n| s.queue_get(repo, n)).transpose()?.flatten();
            let Some(mut entry) = entry.filter(|e| !e.workflow.cloud_late) else {
                return Ok(());
            };
            remember_left(&mut entry, left);
            entry.workflow.cloud_unclosed = None;
            s.queue_upsert(&entry)
        })
    }

    /// Whether Drover already failed to close the cloud lane that last started under this name.
    pub fn cloud_close_tried(&self, repo: &str, lane: &str) -> Result<bool> {
        let last: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT kind FROM events
                 WHERE repo = ?1 AND (kind = 'cloud-unclosed' OR kind LIKE 'spawn-%')
                   AND json_extract(data, '$.lane') = ?2
                 ORDER BY seq DESC LIMIT 1",
            )?
            .query_row(params![repo, lane], |r| r.get(0))
            .optional()?;
        Ok(last.as_deref() == Some("cloud-unclosed"))
    }

    fn queue_without_lane(&self, repo: &str, issue: Option<u64>) -> Result<Option<QueueEntry>> {
        let entry = issue.map(|n| self.queue_get(repo, n)).transpose()?.flatten();
        Ok(entry.filter(|entry| entry.lane.is_none()))
    }

    /// Keep that a cloud lane which no entry tracks could not be closed: once as an event, and on its issue if that has no lane.
    pub fn queue_untracked_unclosed(
        &self,
        repo: &str,
        issue: Option<u64>,
        lane: &str,
        note: &str,
        actor: &str,
    ) -> Result<()> {
        self.in_immediate_tx(|s| {
            if let Some(mut entry) = s.queue_without_lane(repo, issue)? {
                let before = mark_unclosed(&mut entry, true, note.into());
                if before != entry.workflow.cloud_unclosed {
                    s.queue_upsert(&entry)?;
                }
            }
            if !s.cloud_close_tried(repo, lane)? {
                let data = json!({"lane": lane, "note": note});
                s.append_event(repo, issue, "cloud-unclosed", actor, &data)?;
            }
            Ok(())
        })
    }

    /// The cloud lane that no entry tracked is gone, so its issue no longer waits for it.
    pub fn queue_untracked_closed(&self, repo: &str, issue: Option<u64>) -> Result<()> {
        self.in_immediate_tx(|s| {
            let entry = s.queue_without_lane(repo, issue)?;
            if let Some(mut entry) = entry.filter(|entry| entry.workflow.cloud_unclosed.is_some()) {
                entry.workflow.cloud_unclosed = None;
                s.queue_upsert(&entry)?;
            }
            Ok(())
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Store {
    pub fn refuse_events(&self, kind: &str) -> Result<()> {
        let refuse = "BEGIN SELECT RAISE(ABORT, 'refused'); END";
        let when = format!("BEFORE INSERT ON events WHEN NEW.kind = '{kind}'");
        Ok(self
            .conn
            .execute_batch(&format!("CREATE TEMP TRIGGER refused {when} {refuse}"))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::IssueStage;
    use crate::test_support::queue_entry;
    use anyhow::Context;

    const LANE: &str = "drv-demo-1-impl";

    #[test]
    fn a_new_lane_of_the_same_name_was_not_tried_yet() -> Result<()> {
        let store = Store::open_memory()?;
        for lane in ["drv-demo-2-impl", LANE, LANE] {
            store.queue_untracked_unclosed("demo", Some(1), lane, "busy", "t")?;
        }
        assert_eq!(store.events_of_kinds("demo", &["cloud-unclosed"])?.len(), 2);
        assert!(store.cloud_close_tried("demo", LANE)?);
        assert!(!store.cloud_close_tried("other", LANE)?);
        store.append_event("demo", Some(1), "spawn-impl", "t", &json!({"lane": LANE}))?;
        assert!(!store.cloud_close_tried("demo", LANE)?);
        assert!(store.cloud_close_tried("demo", "drv-demo-2-impl")?);
        Ok(())
    }

    #[test]
    fn only_an_issue_without_a_lane_is_marked_and_cleared() -> Result<()> {
        for (own, marked) in [(None, true), (Some("another"), false)] {
            let store = Store::open_memory()?;
            let mut entry = queue_entry("demo", 1, 1, IssueStage::Parked);
            entry.lane = own.map(Into::into);
            store.queue_upsert(&entry)?;
            let unclosed = || -> Result<_> { Ok(store.queue_get("demo", 1)?.context("gone")?.workflow.cloud_unclosed) };
            store.queue_untracked_unclosed("demo", Some(1), LANE, "busy", "t")?;
            assert_eq!(
                unclosed()?.map(|u| (u.stopped, u.note)),
                marked.then(|| (true, "busy".into()))
            );
            store.queue_untracked_closed("demo", Some(1))?;
            assert_eq!(unclosed()?, None);
        }
        Ok(())
    }
}
