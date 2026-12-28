use super::Store;
use crate::model::{IssueStage, LaneStop, QueueEntry, StopReason};
use anyhow::Result;
use rusqlite::params;
use serde_json::json;

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS unused_lanes (
        lane TEXT PRIMARY KEY,
        repo TEXT NOT NULL,
        issue INTEGER NOT NULL,
        cwd TEXT NOT NULL
    );";

/// A lane that started for an issue but got no work, and that Shed could not close.
pub struct UnusedLane<'a> {
    pub name: &'a str,
    /// The checkout to clear of captures once the lane is gone, or empty.
    pub cwd: String,
    /// The stage the spawn claimed, and the stage and waiting text from before.
    pub claimed: IssueStage,
    pub back_to: (IssueStage, Option<String>),
    /// Why Shed could not close it.
    pub note: String,
}

/// A lane to close that no queue entry tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptLane {
    pub lane: String,
    pub issue: u64,
    /// The checkout to clear of captures once the lane is gone, or empty.
    pub cwd: String,
}

fn track(entry: &mut QueueEntry, lane: &str, cwd: String, (stage, waiting): (IssueStage, Option<String>)) {
    entry.lane = Some(lane.into());
    entry.workflow.stopping = Some(LaneStop {
        lane: lane.into(),
        cwd,
        why: StopReason::Unused { stage, waiting },
    });
    entry.waiting = Some("closing a lane that got no work".into());
    entry.updated_at = Store::now_ts();
}

impl Store {
    /// Keep `lane` until a later drive closed it: on its issue, or by itself if the issue left the queue or has another lane.
    pub fn queue_track_unused(&self, repo: &str, issue: u64, lane: UnusedLane<'_>, actor: &str) -> Result<()> {
        self.in_immediate_tx(|s| {
            if let Some(mut entry) = s.queue_get(repo, issue)?.filter(|e| e.lane.is_none()) {
                let back_to = if entry.stage == lane.claimed {
                    lane.back_to
                } else {
                    (entry.stage, entry.waiting.clone())
                };
                track(&mut entry, lane.name, lane.cwd, back_to);
                s.queue_upsert(&entry)?;
            } else {
                s.keep_unused(repo, issue, lane.name, &lane.cwd)?;
            }
            let data = json!({"lane": lane.name, "note": lane.note});
            s.append_event(repo, Some(issue), "lane-unclosed", actor, &data)?;
            Ok(())
        })
    }

    fn keep_unused(&self, repo: &str, issue: u64, lane: &str, cwd: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO unused_lanes (lane, repo, issue, cwd) VALUES (?1, ?2, ?3, ?4)",
            params![lane, repo, i64::try_from(issue)?, cwd],
        )?;
        Ok(())
    }

    pub(super) fn keep_stopping(&self, repo: &str, issue: u64) -> Result<()> {
        let entry = self.queue_get(repo, issue)?;
        let Some(stop) = entry.as_ref().and_then(QueueEntry::stopping) else {
            return Ok(());
        };
        let captures = stop.lane.ends_with("-verify");
        self.keep_unused(repo, issue, &stop.lane, if captures { &stop.cwd } else { "" })
    }

    /// The lanes to close that no entry tracks. An issue that is queued again without a lane first gets its own back.
    pub fn unused_lanes(&self, repo: &str) -> Result<Vec<KeptLane>> {
        if self.kept_lanes(repo)?.is_empty() {
            return Ok(Vec::new());
        }
        self.in_immediate_tx(|s| {
            let mut left = Vec::new();
            for kept in s.kept_lanes(repo)? {
                let entry = s.queue_get(repo, kept.issue)?;
                if entry.as_ref().is_some_and(|e| e.lane.as_ref() == Some(&kept.lane)) {
                    s.forget_unused(&kept.lane)?;
                } else if let Some(mut entry) = entry.filter(|e| e.lane.is_none()) {
                    let back_to = (entry.stage, entry.waiting.clone());
                    track(&mut entry, &kept.lane, kept.cwd, back_to);
                    s.queue_upsert(&entry)?;
                    s.forget_unused(&kept.lane)?;
                } else {
                    left.push(kept);
                }
            }
            Ok(left)
        })
    }

    fn kept_lanes(&self, repo: &str) -> Result<Vec<KeptLane>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT lane, issue, cwd FROM unused_lanes WHERE repo = ?1 ORDER BY lane")?;
        let rows = stmt.query_map(params![repo], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?, r.get(2)?)))?;
        rows.map(|row| {
            let (lane, issue, cwd) = row?;
            let issue = u64::try_from(issue)?;
            Ok(KeptLane { lane, issue, cwd })
        })
        .collect()
    }

    /// The kept lane is gone from Shed.
    pub fn forget_unused(&self, lane: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM unused_lanes WHERE lane = ?1", params![lane])?;
        self.lane_watch_forget(lane)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::queue_entry;
    use anyhow::anyhow;

    fn track(store: &Store, name: &str, cwd: &str, claimed: IssueStage) -> Result<()> {
        let lane = UnusedLane {
            name,
            cwd: cwd.into(),
            claimed,
            back_to: (IssueStage::Checking, Some("disk".into())),
            note: "busy".into(),
        };
        store.queue_track_unused("demo", 1, lane, "t")?;
        assert_eq!(store.events_of_kinds("demo", &["lane-unclosed"])?.len(), 1);
        Ok(())
    }

    #[test]
    fn issue_148_an_unused_lane_is_tracked_with_the_stage_to_go_back_to() -> Result<()> {
        for (now, back) in [
            (IssueStage::Fix, (IssueStage::Checking, Some("disk".to_string()))),
            (IssueStage::Parked, (IssueStage::Parked, Some("owner".to_string()))),
        ] {
            let store = Store::open_memory()?;
            let mut entry = queue_entry("demo", 1, 1, now);
            entry.waiting = Some("owner".into());
            store.queue_upsert(&entry)?;
            track(&store, "fix", "/tmp/x", IssueStage::Fix)?;
            let kept = store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("gone"))?;
            assert_eq!((kept.stage, kept.lane.as_deref()), (now, Some("fix")));
            let (stage, waiting) = back;
            assert_eq!(
                kept.stopping().map(|s| s.why.clone()),
                Some(StopReason::Unused { stage, waiting })
            );
        }
        Ok(())
    }

    #[test]
    fn issue_148_a_lane_whose_issue_left_the_queue_is_kept_until_it_is_forgotten() -> Result<()> {
        for (name, cwd) in [("drv-demo-1-verify", "/tmp/x"), ("drv-demo-1-impl", "")] {
            let store = Store::open_memory()?;
            track(&store, name, cwd, IssueStage::Verify)?;
            let kept = vec![KeptLane {
                lane: name.into(),
                issue: 1,
                cwd: cwd.into(),
            }];
            assert_eq!(store.unused_lanes("demo")?, kept);
            assert_eq!(store.unused_lanes("other")?, []);

            store.queue_upsert(&queue_entry("demo", 1, 1, IssueStage::Queued))?;
            assert_eq!(store.unused_lanes("demo")?, [], "its issue tracks it again");
            let entry = store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("gone"))?;
            assert_eq!(entry.stopping().map(|s| s.cwd.as_str()), Some(cwd));

            assert!(store.queue_remove("demo", 1, "t")?);
            assert_eq!(store.unused_lanes("demo")?, kept, "a dequeue does not lose it");

            let mut entry = queue_entry("demo", 1, 1, IssueStage::Impl);
            entry.lane = Some("another".into());
            store.queue_upsert(&entry)?;
            assert_eq!(store.unused_lanes("demo")?, kept);
            entry.lane = Some(name.into());
            store.queue_upsert(&entry)?;
            assert_eq!(store.unused_lanes("demo")?, [], "a working lane has the name now");
        }
        Ok(())
    }
}
