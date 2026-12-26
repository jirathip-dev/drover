use super::Store;
use crate::records::batch::Batch;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS batches (
        repo TEXT NOT NULL,
        id TEXT NOT NULL,
        state TEXT NOT NULL,
        PRIMARY KEY (repo, id)
    );";

impl Store {
    pub(crate) fn batches(&self, repo: &str) -> Result<Vec<Batch>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT state FROM batches WHERE repo = ?1 ORDER BY rowid")?;
        let rows = stmt.query_map(params![repo], |r| r.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(crate) fn batch_get(&self, repo: &str, id: &str) -> Result<Option<Batch>> {
        let row: Option<String> = self
            .conn
            .query_row(
                "SELECT state FROM batches WHERE repo = ?1 AND id = ?2",
                params![repo, id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.map(|s| serde_json::from_str(&s)).transpose()?)
    }

    pub(crate) fn batch_put(&self, batch: &Batch) -> Result<()> {
        self.conn.execute(
            "INSERT INTO batches (repo, id, state) VALUES (?1, ?2, ?3)
             ON CONFLICT (repo, id) DO UPDATE SET state = excluded.state",
            params![batch.repo, batch.id, serde_json::to_string(batch)?],
        )?;
        Ok(())
    }

    pub(crate) fn batch_delete(&self, repo: &str, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM batches WHERE repo = ?1 AND id = ?2", params![repo, id])?;
        Ok(())
    }

    pub(crate) fn batch_left_out(&self, repo: &str, issue: u64, head: &str, reason: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM events
             WHERE repo = ?1 AND issue = ?2 AND kind = 'batch-left-out'
             AND json_extract(data, '$.head_sha') = ?3 AND json_extract(data, '$.reason') = ?4)",
            params![repo, i64::try_from(issue)?, head, reason],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn last_verdict_seq(&self, repo: &str, issue: u64) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MAX(seq) FROM events
             WHERE repo = ?1 AND issue = ?2 AND kind IN ('review-verdict', 'verify-verdict')",
            params![repo, i64::try_from(issue)?],
            |r| r.get(0),
        )?)
    }
}
