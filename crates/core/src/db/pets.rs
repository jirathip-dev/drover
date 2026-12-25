use super::Store;
use anyhow::Result;
use rusqlite::params;
use std::collections::BTreeMap;

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS pet_choices (
        agent TEXT PRIMARY KEY,
        pet TEXT NOT NULL
    );";

impl Store {
    pub(crate) fn pet_choices(&self) -> Result<BTreeMap<String, String>> {
        let mut stmt = self.conn.prepare("SELECT agent, pet FROM pet_choices")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn choose_pet(&self, agent: &str, pet: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO pet_choices (agent, pet) VALUES (?1, ?2) ON CONFLICT (agent) DO UPDATE SET pet = excluded.pet",
            params![agent, pet],
        )?;
        Ok(())
    }

    pub(crate) fn forget_pet(&self, pet: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM pet_choices WHERE pet = ?1", params![pet])?;
        Ok(())
    }
}
