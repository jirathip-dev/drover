use super::{row_str, Store};
use crate::records::mirror::{mirror_address, PushReason};
use crate::records::needs_you::{LaneProgress, NeedItem, PushFailure};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use std::collections::HashMap;

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS lane_progress (
        lane TEXT PRIMARY KEY,
        fingerprint TEXT NOT NULL,
        since INTEGER NOT NULL,
        seen_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS disk_block (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        since INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS needs_you_told (
        id TEXT PRIMARY KEY,
        item TEXT NOT NULL
    );";

impl Store {
    pub fn lane_progress(&self) -> Result<HashMap<String, LaneProgress>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.lane, p.fingerprint, p.since, p.seen_at,
                    CASE WHEN w.nudged <> 0 OR w.respawns > 0 THEN w.since END
             FROM lane_progress p LEFT JOIN lane_watch w ON w.lane = p.lane",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                LaneProgress {
                    fingerprint: r.get(1)?,
                    since: r.get(2)?,
                    seen_at: r.get(3)?,
                    prodded_at: r.get(4)?,
                },
            ))
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    pub fn lane_progress_save(&self, lane: &str, fingerprint: &str, since: i64, now: i64) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO lane_progress (lane, fingerprint, since, seen_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(lane) DO UPDATE SET
                    fingerprint = excluded.fingerprint, since = excluded.since, seen_at = excluded.seen_at",
            )?
            .execute(params![lane, fingerprint, since, now])?;
        Ok(())
    }

    pub(super) fn lane_progress_forget(&self, lane: &str) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM lane_progress WHERE lane = ?1")?
            .execute(params![lane])?;
        Ok(())
    }

    pub fn lane_progress_prune(&self, live: &[&str]) -> Result<()> {
        self.conn
            .prepare_cached(
                "DELETE FROM lane_progress WHERE lane NOT IN (SELECT value FROM json_each(?1))
                 AND lane NOT IN (SELECT json_extract(workflow, '$.stall_retry.lane') FROM queue_items
                    WHERE json_extract(workflow, '$.stall_retry.lane') IS NOT NULL)",
            )?
            .execute(params![serde_json::to_string(live)?])?;
        Ok(())
    }

    pub fn disk_block_note(&self, blocked: bool, now: i64) -> Result<()> {
        if blocked {
            self.conn
                .prepare_cached("INSERT OR IGNORE INTO disk_block (id, since) VALUES (1, ?1)")?
                .execute(params![now])?;
        } else {
            self.conn.prepare_cached("DELETE FROM disk_block")?.execute([])?;
        }
        Ok(())
    }

    pub fn disk_block_since(&self) -> Result<Option<i64>> {
        self.conn
            .prepare_cached("SELECT since FROM disk_block")?
            .query_row([], |r| r.get(0))
            .optional()
            .map_err(Into::into)
    }

    pub fn needs_you_told(&self) -> Result<Vec<NeedItem>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT item FROM needs_you_told ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub fn needs_you_tell(&self, told: &[NeedItem], opened: &[NeedItem], cleared: &[NeedItem]) -> Result<bool> {
        self.in_immediate_tx(|s| {
            if s.needs_you_told()? != told {
                return Ok(false);
            }
            for item in cleared {
                s.conn
                    .prepare_cached("DELETE FROM needs_you_told WHERE id = ?1")?
                    .execute(params![item.id])?;
            }
            for item in opened {
                s.conn
                    .prepare_cached("INSERT INTO needs_you_told (id, item) VALUES (?1, ?2)")?
                    .execute(params![item.id, serde_json::to_string(item)?])?;
            }
            Ok(true)
        })
    }

    pub fn mirror_failures(&self, repo: &str, remote: &str, branch: &str) -> Result<Vec<PushFailure>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ts, data, json_extract(data, '$.landed'), seq, json_extract(data, '$.sha')
             FROM events
             WHERE repo = ?1 AND kind = 'mirror-failed'
               AND json_extract(data, '$.remote_url') IN (?2, ?4) AND json_extract(data, '$.branch') = ?3
               AND seq > coalesce((SELECT max(seq) FROM events WHERE repo = ?1 AND kind = 'mirror-pushed'
                    AND json_extract(data, '$.remote_url') IN (?2, ?4) AND json_extract(data, '$.branch') = ?3), 0)
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![repo, remote, branch, mirror_address(remote)], |r| {
            Ok(PushFailure {
                at: r.get(0)?,
                reason: PushReason::of_event(&serde_json::from_str(row_str(r, 1)?).unwrap_or_default()),
                landed: r.get(2)?,
                seq: r.get(3)?,
                sha: r.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Store {
    pub fn lane_progress_backdate(&self, lane: &str, secs: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE lane_progress SET since = since - ?2 WHERE lane = ?1",
            params![lane, secs],
        )?;
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Store {
    pub fn drop_table_for_test(&self, table: &str) -> Result<()> {
        self.conn.execute_batch(&format!("DROP TABLE {table}"))?;
        Ok(())
    }
}
