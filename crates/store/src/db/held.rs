use super::Store;
use crate::records::held::HeldText;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS held_texts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        at INTEGER NOT NULL,
        repo TEXT NOT NULL,
        issue INTEGER,
        what TEXT NOT NULL,
        text TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS masked_names (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        name TEXT NOT NULL,
        shown TEXT NOT NULL,
        UNIQUE (repo, name)
    );";

impl Store {
    /// Keep `text` and give its id, and whether it is new: the same text is kept once.
    pub fn hold_text(&self, repo: &str, issue: Option<u64>, what: &str, text: &str) -> Result<(i64, bool)> {
        let issue = issue.map(i64::try_from).transpose()?;
        self.in_immediate_tx(|s| {
            let known = s
                .conn
                .query_row(
                    "SELECT id FROM held_texts WHERE repo = ?1 AND issue IS ?2 AND what = ?3 AND text = ?4",
                    params![repo, issue, what, text],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = known {
                return Ok((id, false));
            }
            s.conn.execute(
                "INSERT INTO held_texts (at, repo, issue, what, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![Self::now_ts(), repo, issue, what, text],
            )?;
            Ok((s.conn.last_insert_rowid(), true))
        })
    }

    /// A number for `name` that says nothing about it, and whether no name before it was `shown` the same way. Without `shown` no new number is given.
    pub fn masked_name(&self, repo: &str, name: &str, shown: Option<&str>) -> Result<Option<(i64, bool)>> {
        self.in_immediate_tx(|s| {
            if let Some(shown) = shown {
                s.conn.execute(
                    "INSERT INTO masked_names (repo, name, shown) VALUES (?1, ?2, ?3) ON CONFLICT (repo, name) DO NOTHING",
                    params![repo, name, shown],
                )?;
            }
            let number = "SELECT id, NOT EXISTS (SELECT 1 FROM masked_names o
                    WHERE o.repo = m.repo AND o.shown = m.shown AND o.id < m.id)
                FROM masked_names m WHERE repo = ?1 AND name = ?2";
            let row = s.conn.query_row(number, params![repo, name], |r| Ok((r.get(0)?, r.get(1)?)));
            Ok(row.optional()?)
        })
    }

    pub fn held_text(&self, id: i64) -> Result<Option<String>> {
        let query = "SELECT text FROM held_texts WHERE id = ?1";
        Ok(self.conn.query_row(query, [id], |r| r.get(0)).optional()?)
    }

    pub fn held_texts(&self) -> Result<Vec<HeldText>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, at, repo, issue, what, text FROM held_texts ORDER BY id DESC")?;
        let rows = stmt.query_map([], |r| {
            Ok(HeldText {
                id: r.get(0)?,
                at: r.get(1)?,
                repo: r.get(2)?,
                issue: r.get::<_, Option<i64>>(3)?.and_then(|n| u64::try_from(n).ok()),
                what: r.get(4)?,
                text: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_text_is_kept_once_and_every_other_one_stays_readable() -> Result<()> {
        let store = Store::open_memory()?;
        assert_eq!(store.hold_text("demo", Some(4), "review", "first")?, (1, true));
        assert_eq!(store.hold_text("demo", Some(4), "review", "first")?, (1, false));
        assert_eq!(store.hold_text("demo", None, "signal", "first")?, (2, true));
        assert_eq!(store.hold_text("demo", None, "signal", "first")?, (2, false));
        assert_eq!(store.hold_text("demo", Some(4), "review", "second")?, (3, true));
        assert_eq!(store.held_text(3)?.as_deref(), Some("second"));
        assert_eq!(store.held_text(4)?, None);
        let kept = store.held_texts()?;
        let shown: Vec<_> = kept.iter().map(|h| (h.id, h.issue, h.text.as_str())).collect();
        assert_eq!(
            shown,
            [(3, Some(4), "second"), (2, None, "first"), (1, Some(4), "first")]
        );
        Ok(())
    }

    #[test]
    fn a_masked_name_keeps_its_number_and_shares_it_with_no_other_name() -> Result<()> {
        let store = Store::open_memory()?;
        assert_eq!(store.masked_name("demo", "globex-import", None)?, None);
        for shown in [Some("***-import"), Some("***"), None] {
            assert_eq!(store.masked_name("demo", "globex-import", shown)?, Some((1, true)));
            assert_eq!(store.masked_name("demo", "initech-import", shown)?, Some((2, false)));
        }
        Ok(())
    }
}
