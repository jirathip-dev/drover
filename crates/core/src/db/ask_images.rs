use super::Store;
use crate::records::ask_images::AskImage;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS spike_images (
        repo TEXT NOT NULL,
        issue INTEGER NOT NULL,
        name TEXT NOT NULL,
        bytes BLOB NOT NULL,
        PRIMARY KEY (repo, issue, name)
    );";

impl Store {
    pub(crate) fn put_spike_images(&self, repo: &str, issue: u64, images: &[AskImage]) -> Result<()> {
        let issue = i64::try_from(issue)?;
        self.in_immediate_tx(|s| {
            s.conn.execute(
                "DELETE FROM spike_images WHERE repo = ?1 AND issue = ?2",
                params![repo, issue],
            )?;
            for image in images {
                s.conn.execute(
                    "INSERT INTO spike_images (repo, issue, name, bytes) VALUES (?1, ?2, ?3, ?4)",
                    params![repo, issue, image.name, image.bytes],
                )?;
            }
            Ok(())
        })
    }

    pub(crate) fn spike_image(&self, repo: &str, issue: u64, name: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT bytes FROM spike_images WHERE repo = ?1 AND issue = ?2 AND name = ?3",
                params![repo, i64::try_from(issue)?, name],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn prune_spike_images(&self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM spike_images WHERE NOT EXISTS (
                 SELECT 1 FROM asks a
                 WHERE a.repo = spike_images.repo AND a.issue = spike_images.issue AND a.status = 'open'
             ) AND NOT EXISTS (
                 SELECT 1 FROM queue_items q
                 WHERE q.repo = spike_images.repo AND q.issue = spike_images.issue
                   AND q.stage NOT IN ('closed', 'merged')
             )",
            [],
        )?;
        self.conn.execute(
            "UPDATE asks SET images = '[]'
             WHERE kind = 'escalate' AND status != 'open' AND images != '[]' AND NOT EXISTS (
                 SELECT 1 FROM spike_images i WHERE i.repo = asks.repo AND i.issue = asks.issue
             )",
            [],
        )?;
        Ok(())
    }
}
