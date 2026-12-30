use super::Store;
use crate::model::AgentKeyInfo;
use anyhow::{ensure, Context, Result};
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::Path;

const SYSTEM_RANDOM: &str = "/dev/urandom";

impl Store {
    pub fn create_agent_key(&self, name: &str, read_only: bool) -> Result<String> {
        self.save_agent_key(name, read_only, &[])
    }

    /// A key that can read, and answer asks of these `kinds` only. It is saved as read-only, which is all an older Drover knows.
    pub fn create_answer_key(&self, name: &str, kinds: &[String]) -> Result<String> {
        ensure!(
            !kinds.is_empty() && kinds.iter().all(|k| !k.trim().is_empty()),
            "name the ask kinds the key may answer, such as `merge-stuck`"
        );
        self.save_agent_key(name, true, kinds)
    }

    fn save_agent_key(&self, name: &str, read_only: bool, answers: &[String]) -> Result<String> {
        let token = generate_token()?;
        self.conn.execute(
            "INSERT INTO agent_keys (name, token_hash, created_at, revoked_at, read_only, answers)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5)
             ON CONFLICT(name) DO UPDATE SET token_hash = excluded.token_hash, created_at = excluded.created_at,
                revoked_at = NULL, read_only = excluded.read_only, answers = excluded.answers",
            params![
                name,
                hash_token(&token),
                Self::now_ts(),
                read_only,
                serde_json::to_string(answers)?
            ],
        )?;
        Ok(token)
    }

    pub fn verify_agent_key(&self, token: &str) -> Result<Option<AgentKeyInfo>> {
        self.conn
            .query_row(
                "SELECT name, created_at, revoked_at, read_only, answers FROM agent_keys WHERE token_hash = ?1 AND revoked_at IS NULL",
                params![hash_token(token)],
                agent_key,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_agent_keys(&self) -> Result<Vec<AgentKeyInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, created_at, revoked_at, read_only, answers FROM agent_keys ORDER BY name ASC")?;
        let rows = stmt.query_map([], agent_key)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn revoke_agent_key(&self, name: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE agent_keys SET revoked_at = ?1 WHERE name = ?2 AND revoked_at IS NULL",
            params![Self::now_ts(), name],
        )?;
        Ok(n > 0)
    }
}

fn agent_key(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentKeyInfo> {
    let answers: String = r.get(4)?;
    Ok(AgentKeyInfo {
        name: r.get(0)?,
        created_at: r.get(1)?,
        revoked_at: r.get(2)?,
        read_only: r.get(3)?,
        answers: serde_json::from_str(&answers).unwrap_or_default(),
    })
}

fn hash_token(token: &str) -> String {
    let bytes = Sha256::digest(token.as_bytes());
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn generate_token() -> Result<String> {
    token_from(Path::new(SYSTEM_RANDOM))
}

fn token_from(random: &Path) -> Result<String> {
    let mut secret = [0u8; 32];
    File::open(random)
        .and_then(|mut source| source.read_exact(&mut secret))
        .with_context(|| {
            format!(
                "no agent key was made: cannot read random bytes from {}",
                random.display()
            )
        })?;
    let hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("drv_{hex}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_143_no_key_is_made_without_random_bytes_from_the_system() -> Result<()> {
        for broken in ["/dev/null", "/nonexistent/random"] {
            let said = token_from(Path::new(broken)).err().map(|e| format!("{e:#}"));
            assert!(said.is_some_and(|e| e.contains("no agent key was made")), "{broken}");
        }
        let (one, two) = (generate_token()?, generate_token()?);
        assert_ne!(one, two);
        for token in [one, two] {
            let hex = token.strip_prefix("drv_").unwrap_or_default();
            assert!(hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()), "{token}");
        }
        Ok(())
    }
}
