use super::Store;
use crate::records::apns::{ApnsEnv, ApnsToken, TokenFilter, TokenKind, TokenRow, Warning};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS apns_tokens (
        token TEXT NOT NULL,
        env TEXT NOT NULL CHECK (env IN ('sandbox','production')),
        kind TEXT NOT NULL CHECK (kind IN ('alert','start','update')),
        device_id TEXT,
        activity_id TEXT,
        pinned INTEGER NOT NULL DEFAULT 0,
        registered_at INTEGER NOT NULL,
        sent TEXT,
        sent_at INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (token, env)
    );
    CREATE TABLE IF NOT EXISTS apns_warnings (
        kind TEXT NOT NULL,
        scope TEXT NOT NULL,
        active INTEGER NOT NULL,
        pending INTEGER NOT NULL,
        alerted_at INTEGER NOT NULL,
        PRIMARY KEY (kind, scope)
    );
    CREATE TABLE IF NOT EXISTS apns_asks (id TEXT PRIMARY KEY);";

const WARNING_QUIET_SECS: i64 = 900;
const NEW_ASK_SECS: i64 = 3600;

const SAME_SLOT: &str = "env = ?2 AND (token = ?1 OR (kind = ?3 AND
    CASE ?3 WHEN 'update' THEN activity_id = ?5 ELSE device_id = ?4 END))";

impl Store {
    pub(crate) fn apns_register(&self, t: &ApnsToken, now: i64) -> Result<bool> {
        let (env, kind) = (t.env.as_str(), t.kind.as_str());
        let slot = params![t.token, env, kind, t.device_id, t.activity_id];
        self.in_immediate_tx(|s| {
            let before: Option<(Option<String>, i64)> = s
                .conn
                .query_row(
                    &format!(
                        "SELECT CASE WHEN kind = ?3 THEN sent END, sent_at FROM apns_tokens WHERE {SAME_SLOT}
                         ORDER BY sent_at DESC LIMIT 1"
                    ),
                    slot,
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            s.conn
                .execute(&format!("DELETE FROM apns_tokens WHERE {SAME_SLOT}"), slot)?;
            let is_new = before.is_none();
            let (sent, sent_at) = before.unwrap_or_default();
            s.conn.execute(
                "INSERT INTO apns_tokens (token, env, kind, device_id, activity_id, pinned, registered_at, sent, sent_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![t.token, env, kind, t.device_id, t.activity_id, t.pinned, now, sent, sent_at],
            )?;
            Ok(is_new)
        })
    }

    pub(crate) fn apns_unregister(&self, f: &TokenFilter) -> Result<usize> {
        let mut removed = 0;
        for kind in &f.kinds {
            removed += self.conn.execute(
                "DELETE FROM apns_tokens WHERE kind = ?1 AND (?2 IS NULL OR token = ?2) AND (?3 IS NULL OR env = ?3)
                 AND (?4 IS NULL OR device_id = ?4) AND (?5 IS NULL OR activity_id = ?5)",
                params![
                    kind.as_str(),
                    f.token,
                    f.env.map(ApnsEnv::as_str),
                    f.device_id,
                    f.activity_id
                ],
            )?;
        }
        Ok(removed)
    }

    pub(crate) fn apns_tokens(&self) -> Result<Vec<TokenRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT token, env, kind, device_id, activity_id, pinned, registered_at, sent, sent_at
             FROM apns_tokens ORDER BY registered_at, token, env",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(TokenRow {
                token: ApnsToken {
                    token: r.get(0)?,
                    env: match r.get_ref(1)?.as_str()? {
                        "sandbox" => ApnsEnv::Sandbox,
                        _ => ApnsEnv::Production,
                    },
                    kind: match r.get_ref(2)?.as_str()? {
                        "start" => TokenKind::Start,
                        "update" => TokenKind::Update,
                        _ => TokenKind::Alert,
                    },
                    device_id: r.get(3)?,
                    activity_id: r.get(4)?,
                    pinned: r.get(5)?,
                },
                registered_at: r.get(6)?,
                sent: r.get(7)?,
                sent_at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn apns_claim(&self, row: &TokenRow, sent: Option<&str>, at: i64) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE apns_tokens SET sent = ?1, sent_at = ?2
             WHERE token = ?3 AND env = ?4 AND kind = ?5 AND sent IS ?6 AND sent_at = ?7 AND pinned = ?8",
            params![
                sent,
                at,
                row.token.token,
                row.token.env.as_str(),
                row.token.kind.as_str(),
                row.sent,
                row.sent_at,
                row.token.pinned
            ],
        )?;
        Ok(n > 0)
    }

    pub(crate) fn apns_prune(&self, row: &TokenRow) -> Result<bool> {
        let n = self.conn.execute(
            "DELETE FROM apns_tokens WHERE token = ?1 AND env = ?2 AND kind = ?3 AND registered_at = ?4
             AND pinned = ?5",
            params![
                row.token.token,
                row.token.env.as_str(),
                row.token.kind.as_str(),
                row.registered_at,
                row.token.pinned
            ],
        )?;
        Ok(n > 0)
    }

    pub(crate) fn apns_new_asks(&self, now: i64) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, id FROM asks WHERE status = 'open' AND created_at > ?1
             AND id NOT IN (SELECT id FROM apns_asks) ORDER BY created_at, rowid",
        )?;
        let rows = stmt.query_map(params![now.saturating_sub(NEW_ASK_SECS)], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        let mut fresh: Vec<(String, String)> = rows.collect::<rusqlite::Result<_>>()?;
        if fresh.is_empty() {
            return Ok(fresh);
        }
        self.in_immediate_tx(|s| {
            s.conn.execute(
                "DELETE FROM apns_asks WHERE id NOT IN (SELECT id FROM asks WHERE status = 'open')",
                [],
            )?;
            let mut claim = s.conn.prepare("INSERT OR IGNORE INTO apns_asks (id) VALUES (?1)")?;
            let mut mine = Vec::new();
            for ask in fresh.drain(..) {
                if claim.execute(params![ask.1])? > 0 {
                    mine.push(ask);
                }
            }
            Ok(mine)
        })
    }

    pub(crate) fn apns_set_warning(&self, kind: Warning, scope: &str, active: bool, now: i64) -> Result<bool> {
        let kind = kind.as_str();
        let was: Option<(bool, bool)> = self
            .conn
            .prepare_cached("SELECT active, pending FROM apns_warnings WHERE kind = ?1 AND scope = ?2")?
            .query_row(params![kind, scope], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (was_active, was_pending) = was.unwrap_or_default();
        if was_active == active && !was_pending {
            return Ok(false);
        }
        self.in_immediate_tx(|s| {
            let last: Option<i64> = s.conn.query_row(
                "SELECT MAX(alerted_at) FROM apns_warnings WHERE kind = ?1",
                params![kind],
                |r| r.get(0),
            )?;
            let quiet = last.is_some_and(|at| (0..WARNING_QUIET_SECS).contains(&now.saturating_sub(at)));
            let alert = active && !quiet;
            s.conn.execute(
                "INSERT INTO apns_warnings (kind, scope, active, pending, alerted_at) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(kind, scope) DO UPDATE SET active = excluded.active, pending = excluded.pending,
                    alerted_at = MAX(alerted_at, excluded.alerted_at)",
                params![kind, scope, active, active && quiet, if alert { now } else { 0 }],
            )?;
            if alert {
                s.conn
                    .execute("UPDATE apns_warnings SET pending = 0 WHERE kind = ?1", params![kind])?;
            }
            Ok(alert)
        })
    }

    pub(crate) fn apns_warnings(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT kind, scope FROM apns_warnings WHERE active = 1 ORDER BY kind, scope")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
