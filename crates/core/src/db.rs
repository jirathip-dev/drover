mod apns;
mod ask_images;
mod batch;
mod bundle;
mod needs_you;
pub(crate) mod outbound;
mod pets;

pub(crate) use bundle::{NewBundle, TakeOut};

use crate::drive::{LAST_FAILURE_HEAD_NOTE, LAST_FAILURE_NOTE};
use crate::flow::{stage_feedback_key, PreImplStage};
use crate::mirror_watch::intake;
use crate::model::{
    allocate_fresh_branch, claim_wait_reason, is_park_answer, match_offered_adopt_pr, offered_adopt_prs,
    resolve_ask_choice, AgentKeyInfo, AskRecord, EventRecord, HostPr, IssueStage, LandHold, QueueEntry, RecentDoneItem,
    SpikeDecision, SpikeState, WorkflowState, APPROVE_STAGE_OPTION, BODY_ASK_KIND, DEFAULT_CLAIM_TTL_SECS, FLEET_SCOPE,
    MERGE_ASK_KIND, PARK_OPTION, REQUEST_REVISIONS_OPTION, RETRY_IMPL_OPTION, RETRY_MERGE_OPTION, ROUND_GRANT_ANSWERS,
    ROUND_GRANT_PHRASES, START_FRESH_PR_OPTION,
};
use crate::push::PushSubscription;
use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Most events one [`Store::list_events`] call returns.
pub const MAX_EVENTS_PAGE: usize = 500;

const SCHEMA_VERSION: i64 = 3;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS events (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        ts INTEGER NOT NULL,
        repo TEXT NOT NULL,
        issue INTEGER,
        kind TEXT NOT NULL,
        actor TEXT NOT NULL,
        data TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS outbound_ci (
        repo TEXT NOT NULL,
        destination TEXT NOT NULL,
        sha TEXT NOT NULL,
        source_seq INTEGER NOT NULL,
        started INTEGER NOT NULL,
        state TEXT NOT NULL CHECK (state IN ('reserved','accepted','done')),
        remote_id INTEGER,
        passed INTEGER,
        PRIMARY KEY (repo, destination, sha, source_seq)
    );
    CREATE INDEX IF NOT EXISTS idx_outbound_ci_budget ON outbound_ci (repo, started) WHERE source_seq = 0;
    CREATE INDEX IF NOT EXISTS idx_outbound_ci_active ON outbound_ci (repo) WHERE state != 'done';

    CREATE INDEX IF NOT EXISTS idx_events_repo_seq ON events (repo, seq DESC);
    CREATE INDEX IF NOT EXISTS idx_events_repo_kind ON events (repo, kind);
    CREATE INDEX IF NOT EXISTS idx_events_kind_ts ON events (kind, ts DESC, seq DESC);

    CREATE TABLE IF NOT EXISTS queue_items (
        repo TEXT NOT NULL,
        issue INTEGER NOT NULL,
        position INTEGER NOT NULL,
        stage TEXT NOT NULL DEFAULT 'queued',
        round INTEGER NOT NULL DEFAULT 0,
        blocked_by TEXT NOT NULL DEFAULT '[]',
        lane TEXT,
        pr_number INTEGER,
        pr_url TEXT,
        pr_draft INTEGER NOT NULL DEFAULT 0,
        issue_url TEXT,
        title TEXT,
        head_sha TEXT,
        failed_heads TEXT NOT NULL DEFAULT '[]',
        last_verdict TEXT,
        waiting TEXT,
        updated_at INTEGER NOT NULL,
        workflow TEXT NOT NULL DEFAULT '{}',
        claimed_by TEXT,
        claimed_until INTEGER,
        PRIMARY KEY (repo, issue)
    );
    CREATE INDEX IF NOT EXISTS idx_queue_order ON queue_items (repo, position ASC);
    CREATE INDEX IF NOT EXISTS idx_queue_active_order
        ON queue_items (repo, position ASC, issue ASC)
        WHERE stage NOT IN ('merged', 'closed');

    CREATE TABLE IF NOT EXISTS asks (
        id TEXT PRIMARY KEY,
        repo TEXT NOT NULL,
        issue INTEGER,
        kind TEXT NOT NULL,
        question TEXT NOT NULL,
        options TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'open',
        answer TEXT,
        answered_by TEXT,
        created_at INTEGER NOT NULL,
        answered_at INTEGER,
        drive_owned INTEGER NOT NULL DEFAULT 0,
        images TEXT NOT NULL DEFAULT '[]'
    );
    CREATE INDEX IF NOT EXISTS idx_asks_status ON asks (status, created_at ASC);

    CREATE TABLE IF NOT EXISTS agent_keys (
        name TEXT PRIMARY KEY,
        token_hash TEXT NOT NULL UNIQUE,
        created_at INTEGER NOT NULL,
        revoked_at INTEGER,
        read_only INTEGER NOT NULL DEFAULT 0
    );

    CREATE TABLE IF NOT EXISTS followup_seen (
        repo TEXT NOT NULL,
        line TEXT NOT NULL,
        first_seen INTEGER NOT NULL,
        PRIMARY KEY (repo, line)
    );

    CREATE TABLE IF NOT EXISTS push_subscriptions (
        endpoint TEXT PRIMARY KEY,
        p256dh TEXT NOT NULL,
        auth TEXT NOT NULL,
        label TEXT,
        created_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS push_vapid (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        private_key TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS push_escalations (
        repo TEXT PRIMARY KEY,
        rate_limited INTEGER NOT NULL,
        recovery INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS lane_watch (
        lane TEXT PRIMARY KEY,
        fingerprint TEXT NOT NULL,
        changed_at INTEGER NOT NULL,
        nudged INTEGER NOT NULL DEFAULT 0,
        respawns INTEGER NOT NULL DEFAULT 0,
        since INTEGER NOT NULL DEFAULT 0,
        is_job INTEGER NOT NULL DEFAULT 0
    );

    CREATE TABLE IF NOT EXISTS active_accounts (
        provider TEXT PRIMARY KEY,
        account TEXT NOT NULL,
        updated_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS trusted_authors (
        repo TEXT NOT NULL,
        author TEXT NOT NULL,
        added_by TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        PRIMARY KEY (repo, author)
    );

    CREATE TABLE IF NOT EXISTS ci_edit_approvals (
        repo TEXT NOT NULL,
        issue INTEGER NOT NULL,
        head_sha TEXT NOT NULL,
        approved INTEGER NOT NULL,
        decided_by TEXT NOT NULL,
        decided_at INTEGER NOT NULL,
        PRIMARY KEY (repo, issue, head_sha)
    );

    CREATE TABLE IF NOT EXISTS land_holds (
        scope TEXT PRIMARY KEY,
        reason TEXT NOT NULL,
        actor TEXT NOT NULL,
        since INTEGER NOT NULL
    );";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct JobHistory {
    pub last_completed_ts: Option<i64>,
    pub last_error_ts: Option<i64>,
    pub consecutive_errors: u32,
}

pub struct Store {
    conn: Connection,
    is_memory: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum StoreAccess<'a> {
    Direct(&'a Store),
    Locked(&'a Mutex<Store>),
}

impl StoreAccess<'_> {
    pub(crate) fn with<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        match self {
            Self::Direct(s) => f(s),
            Self::Locked(m) => {
                let guard = m.lock().map_err(|_| anyhow!("store lock poisoned"))?;
                f(&guard)
            }
        }
    }
}

pub(crate) enum PendingDriveAsk<'a> {
    Standard {
        kind: &'a str,
        question: &'a str,
        options: &'a [String],
        images: &'a [String],
        waiting: Option<&'a str>,
    },
    StageApproval {
        stage: PreImplStage,
        question: &'a str,
        images: &'a [String],
    },
}

pub(crate) struct SpawnClaim {
    pub(crate) prev_waiting: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpectedPrState {
    pub pr_number: Option<u64>,
    pub pr_head_branch: Option<String>,
    pub head_sha: Option<String>,
}

impl ExpectedPrState {
    pub(crate) fn from_entry(entry: &QueueEntry) -> Self {
        Self {
            pr_number: entry.pr_number,
            pr_head_branch: entry.workflow.pr_head_branch.clone(),
            head_sha: entry.head_sha.clone(),
        }
    }

    pub(crate) fn matches(&self, fresh: &QueueEntry) -> bool {
        self.pr_number == fresh.pr_number
            && self.pr_head_branch == fresh.workflow.pr_head_branch
            && self.head_sha == fresh.head_sha
    }
}

pub(crate) struct StoppedLane {
    pub(crate) repo: String,
    pub(crate) issue: u64,
    pub(crate) parked: bool,
    prev_stage: IssueStage,
    prev_waiting: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaneWatch {
    /// When its output fingerprint last changed (or it was nudged), unix seconds.
    pub changed_at: i64,
    /// It has been nudged since it was (re)spawned or last recovered.
    pub nudged: bool,
    /// Stall respawns of the lane under this name since it last recovered.
    pub respawns: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LaneSpawnMeta {
    pub branch: Option<String>,
    pub pr_number: Option<u64>,
    pub since: Option<i64>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening sqlite db {}", path.display()))?;
        Self::init(conn, false)
    }

    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn, true)
    }

    pub(crate) fn path(&self) -> Option<PathBuf> {
        self.conn.path().filter(|p| !p.is_empty()).map(PathBuf::from)
    }

    pub(crate) fn data_version(&self) -> Result<i64> {
        if self.is_memory {
            return Ok(0);
        }
        let external: i64 = self
            .conn
            .prepare_cached("PRAGMA data_version")?
            .query_row([], |r| r.get(0))?;
        Ok(external)
    }

    pub(crate) fn state_version(&self) -> Result<(u64, i64)> {
        let local = self.conn.total_changes();
        let external = self.data_version()?;
        Ok((local, external))
    }

    pub(crate) fn open_reader(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening sqlite reader {}", path.display()))?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "query_only", true)?;
        conn.pragma_update(None, "cache_size", -128)?;
        Ok(Self { conn, is_memory: false })
    }

    fn init(conn: Connection, is_memory: bool) -> Result<Self> {
        conn.set_prepared_statement_cache_capacity(8);
        if is_memory {
            conn.pragma_update(None, "cache_size", -16)?;
            conn.pragma_update(None, "synchronous", "OFF")?;
            conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        } else {
            conn.pragma_update(None, "busy_timeout", 5000)?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "cache_size", -128)?;
        }
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(apns::SCHEMA)?;
        conn.execute_batch(ask_images::SCHEMA)?;
        conn.execute_batch(batch::SCHEMA)?;
        conn.execute_batch(bundle::SCHEMA)?;
        conn.execute_batch(needs_you::SCHEMA)?;
        conn.execute_batch(pets::SCHEMA)?;
        if !is_memory {
            let user_ver: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if user_ver < SCHEMA_VERSION {
                add_column_if_missing(&conn, "queue_items", "workflow", "TEXT NOT NULL DEFAULT '{}'")?;
                add_column_if_missing(&conn, "queue_items", "pr_draft", "INTEGER NOT NULL DEFAULT 0")?;
                add_column_if_missing(&conn, "queue_items", "claimed_by", "TEXT")?;
                add_column_if_missing(&conn, "queue_items", "claimed_until", "INTEGER")?;
                add_column_if_missing(&conn, "asks", "drive_owned", "INTEGER NOT NULL DEFAULT 0")?;
                add_column_if_missing(&conn, "asks", "images", "TEXT NOT NULL DEFAULT '[]'")?;
                add_column_if_missing(&conn, "lane_watch", "since", "INTEGER NOT NULL DEFAULT 0")?;
                add_column_if_missing(&conn, "lane_watch", "is_job", "INTEGER NOT NULL DEFAULT 0")?;
                add_column_if_missing(&conn, "agent_keys", "read_only", "INTEGER NOT NULL DEFAULT 0")?;
                conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
        }
        Ok(Self { conn, is_memory })
    }

    #[must_use]
    pub fn now_ts() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
    }

    pub(crate) fn followup_first_seen(&self, repo: &str, lines: &[String], now: i64) -> Result<Vec<i64>> {
        let known: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT line FROM followup_seen WHERE repo = ?1")?;
            let rows = stmt.query_map(params![repo], |r| r.get(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        for gone in known.iter().filter(|k| !lines.contains(k)) {
            self.conn.execute(
                "DELETE FROM followup_seen WHERE repo = ?1 AND line = ?2",
                params![repo, gone],
            )?;
        }
        let mut out = Vec::with_capacity(lines.len());
        for line in lines {
            self.conn.execute(
                "INSERT OR IGNORE INTO followup_seen (repo, line, first_seen) VALUES (?1, ?2, ?3)",
                params![repo, line, now],
            )?;
            out.push(self.conn.query_row(
                "SELECT first_seen FROM followup_seen WHERE repo = ?1 AND line = ?2",
                params![repo, line],
                |r| r.get(0),
            )?);
        }
        Ok(out)
    }

    pub fn append_event(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        actor: &str,
        data: &Value,
    ) -> Result<EventRecord> {
        self.append_event_at(Self::now_ts(), repo, issue, kind, actor, data)
    }

    pub fn append_event_at(
        &self,
        ts: i64,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        actor: &str,
        data: &Value,
    ) -> Result<EventRecord> {
        let json = serde_json::to_string(data)?;
        self.conn
            .prepare_cached("INSERT INTO events (ts, repo, issue, kind, actor, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?
            .execute(params![
                ts,
                repo,
                issue.map(|n| i64::try_from(n).unwrap_or(0)),
                kind,
                actor,
                json
            ])?;
        let seq = self.conn.last_insert_rowid();
        Ok(EventRecord {
            seq,
            ts,
            repo: repo.to_string(),
            issue,
            kind: kind.to_string(),
            actor: actor.to_string(),
            data: data.clone(),
        })
    }

    pub(crate) fn conflict_attempt(&self, entry: &QueueEntry) -> Result<Vec<EventRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, ts, repo, issue, kind, actor, data FROM events
             WHERE repo = ?1 AND issue = ?2
             AND kind IN ('lane-ended', 'spawn-fix', 'update-conflict', 'conflict-resumed', 'pure-update', 'queued', 'dequeued')
             ORDER BY seq DESC LIMIT 3",
        )?;
        let rows = stmt.query_map(params![entry.repo, i64::try_from(entry.issue)?], parse_event_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn update_failure_recorded(&self, repo: &str, issue: u64, data: &Value) -> Result<bool> {
        let last = self
            .conn
            .query_row(
                "SELECT seq, ts, repo, issue, kind, actor, data FROM events
                 WHERE repo = ?1 AND issue = ?2
                 AND kind IN ('update-failed', 'update-conflict', 'update-noop', 'pure-update', 'conflict-resumed',
                              'spawn-fix', 'lane-ended', 'queued', 'dequeued')
                 ORDER BY seq DESC LIMIT 1",
                params![repo, i64::try_from(issue)?],
                parse_event_row,
            )
            .optional()?;
        Ok(last.is_some_and(|event| event.kind == "update-failed" && event.data == *data))
    }

    pub(crate) fn merge_retry_answered(&self, repo: &str, issue: u64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM events e JOIN asks a ON a.id = json_extract(e.data, '$.id')
                 WHERE e.repo = ?1 AND e.issue = ?2 AND e.kind = 'ask-answered'
                 AND EXISTS (SELECT 1 FROM json_each(a.options) WHERE value = ?3)
                 AND e.seq > (SELECT COALESCE(MAX(seq), 0) FROM events WHERE repo = ?1 AND issue = ?2
                              AND kind IN ('spawn-impl', 'spawn-fix', 'lane-ended', 'queued', 'dequeued')))",
            params![repo, i64::try_from(issue)?, RETRY_MERGE_OPTION],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn last_lane_end(&self, repo: &str, issue: u64, lanes: &[String]) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MAX(ts) FROM events
             WHERE repo = ?1 AND issue = ?2 AND kind IN ('lane-ended', 'lane-stalled', 'account-rotated')
             AND json_extract(data, '$.lane') IN (SELECT value FROM json_each(?3))",
            params![repo, i64::try_from(issue)?, serde_json::to_string(lanes)?],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn fix_attempts(&self, repo: &str, issue: u64, head: &str, reason: &str) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM events
             WHERE repo = ?1 AND issue = ?2 AND kind = 'spawn-fix'
             AND json_extract(data, '$.head_sha') = ?3
             AND substr(json_extract(data, '$.reason'), 1, length(?4)) = ?4",
            params![repo, i64::try_from(issue)?, head, reason],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n)?)
    }

    pub(crate) fn restore_conflict(
        &self,
        before: &QueueEntry,
        after: &QueueEntry,
        merge: &str,
        actor: &str,
    ) -> Result<bool> {
        self.in_immediate_tx(|s| {
            if s.queue_get(&before.repo, before.issue)?.as_ref() != Some(before)
                || s.has_open_ask(&before.repo, before.issue)?
                || !s.queue_save_drive_in_tx(before, after, &ExpectedPrState::from_entry(before), false)?
            {
                return Ok(false);
            }
            let data = serde_json::json!({"pr": before.pr_number, "head_sha": before.head_sha, "round": before.round,
                "files": after.workflow.update_conflict.as_ref().map(|c| &c.files),
                "extra": after.workflow.update_conflict.as_ref().map_or_default(|c| c.extra.as_slice()),
                "merge": merge});
            s.append_event(&before.repo, Some(before.issue), "conflict-resumed", actor, &data)?;
            Ok(true)
        })
    }

    pub(crate) fn has_event(&self, repo: &str, issue: u64, kind: &str) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM events WHERE repo = ?1 AND issue = ?2 AND kind = ?3",
            params![repo, i64::try_from(issue)?, kind],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub(crate) fn last_job_run_ts(&self, repo: &str, kind: &str) -> Result<Option<i64>> {
        Ok(self.job_history(repo, kind)?.last_completed_ts)
    }

    pub(crate) fn job_history(&self, repo: &str, kind: &str) -> Result<JobHistory> {
        let mut stmt = self
            .conn
            .prepare("SELECT ts, data FROM events WHERE repo = ?1 AND kind = ?2 ORDER BY ts DESC, seq DESC")?;
        let mut rows = stmt.query(params![repo, kind])?;
        let mut last_error_ts = None;
        let mut consecutive_errors = 0u32;
        let mut last_completed_ts = None;
        while let Some(row) = rows.next()? {
            let ts: i64 = row.get(0)?;
            let data: String = row.get(1)?;
            let v: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
            if crate::ops::is_ratchet_job_skipped_event(kind, &v) {
                continue;
            }
            if v.get("status").and_then(Value::as_str) == Some("deferred") {
                continue;
            }
            let errored = v.get("status").and_then(Value::as_str) == Some("error") || v.get("error").is_some();
            if errored {
                if last_error_ts.is_none() {
                    last_error_ts = Some(ts);
                }
                consecutive_errors = consecutive_errors.saturating_add(1);
            } else {
                last_completed_ts = Some(ts);
                break;
            }
        }
        Ok(JobHistory {
            last_completed_ts,
            last_error_ts,
            consecutive_errors,
        })
    }

    pub(crate) fn merged_stats(&self, now: i64) -> Result<(usize, Vec<usize>, usize, f64)> {
        let day: i64 = 86_400;
        let since_7d = now - 7 * day;
        let since_1d = now - day;
        let mut stmt = self
            .conn
            .prepare("SELECT ts, data FROM events WHERE kind = 'merged' AND ts >= ?1 ORDER BY ts ASC")?;
        let rows = stmt.query_map(params![since_7d], |r| {
            let ts: i64 = r.get(0)?;
            let data: String = r.get(1)?;
            Ok((ts, data))
        })?;
        let mut daily = vec![0usize; 7];
        let mut total = 0usize;
        let mut today = 0usize;
        let mut rounds_sum = 0.0f64;
        let mut rounds_n = 0usize;
        for row in rows {
            let (ts, data_raw) = row?;
            total += 1;
            if ts >= since_1d {
                today += 1;
            }
            let age_days = ((now - ts).max(0) / day).min(6);
            let idx = usize::try_from(6 - age_days).unwrap_or(6);
            if let Some(slot) = daily.get_mut(idx) {
                *slot += 1;
            }
            if let Ok(v) = serde_json::from_str::<Value>(&data_raw) {
                if let Some(r) = v.get("round").and_then(Value::as_u64) {
                    if r > 0 {
                        rounds_sum += f64::from(u32::try_from(r).unwrap_or(u32::MAX));
                        rounds_n += 1;
                    }
                }
            }
        }
        let avg_rounds = if rounds_n > 0 {
            ((rounds_sum / f64::from(u32::try_from(rounds_n).unwrap_or(1))) * 10.0).round() / 10.0
        } else {
            1.0
        };
        Ok((total, daily, today, avg_rounds))
    }

    /// Issues with a `merged` event in the past `done_hours` hours, newest first (deduplicated per `(repo, issue)`).
    pub fn recent_done(&self, repo: Option<&str>, done_hours: u64) -> Result<Vec<RecentDoneItem>> {
        self.recent_done_at(repo, done_hours, Self::now_ts())
    }

    pub(crate) fn recent_done_at(&self, repo: Option<&str>, done_hours: u64, now: i64) -> Result<Vec<RecentDoneItem>> {
        if done_hours == 0 {
            return Ok(Vec::new());
        }
        let window_secs = i64::try_from(done_hours).unwrap_or(i64::MAX).saturating_mul(3600);
        let cutoff = now.saturating_sub(window_secs);
        let mut seen: HashSet<(String, u64)> = HashSet::new();
        let mut out = Vec::new();
        if let Some(r) = repo {
            let mut stmt = self.conn.prepare_cached(
                "SELECT e.repo, e.issue, e.ts, e.data, q.title, q.pr_number, q.head_sha
                 FROM events e
                 LEFT JOIN queue_items q ON q.repo = e.repo AND q.issue = e.issue
                 WHERE e.kind = 'merged' AND e.issue IS NOT NULL AND e.ts >= ?1 AND e.repo = ?2
                 ORDER BY e.ts DESC, e.seq DESC",
            )?;
            let rows = stmt.query_map(params![cutoff, r], read_recent_done_raw)?;
            for row in rows {
                if let Some(item) = build_recent_done_item(row?) {
                    if seen.insert((item.repo.clone(), item.issue)) {
                        out.push(item);
                    }
                }
            }
        } else {
            let mut stmt = self.conn.prepare_cached(
                "SELECT e.repo, e.issue, e.ts, e.data, q.title, q.pr_number, q.head_sha
                 FROM events e
                 LEFT JOIN queue_items q ON q.repo = e.repo AND q.issue = e.issue
                 WHERE e.kind = 'merged' AND e.issue IS NOT NULL AND e.ts >= ?1
                 ORDER BY e.ts DESC, e.seq DESC",
            )?;
            let rows = stmt.query_map(params![cutoff], read_recent_done_raw)?;
            for row in rows {
                if let Some(item) = build_recent_done_item(row?) {
                    if seen.insert((item.repo.clone(), item.issue)) {
                        out.push(item);
                    }
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn lane_spawn_meta(&self, lane: &str, repo: Option<&str>, issue: Option<u64>) -> Result<LaneSpawnMeta> {
        let mut meta = LaneSpawnMeta::default();
        let mut args: Vec<rusqlite::types::Value> = vec![lane.to_string().into()];
        let repo_clause = if let Some(r) = repo {
            args.push(r.to_string().into());
            " AND repo = ?2"
        } else {
            ""
        };
        let sql = format!(
            "SELECT ts, data FROM events
             WHERE (kind LIKE 'spawn-%' OR kind = 'spike-started')
               AND json_extract(data, '$.lane') = ?1{repo_clause}
             ORDER BY seq DESC LIMIT 1"
        );
        let row: Option<(i64, String)> = self
            .conn
            .prepare(&sql)?
            .query_row(rusqlite::params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((ts, data_raw)) = row {
            if ts > 0 {
                meta.since = Some(ts);
            }
            if let Ok(v) = serde_json::from_str::<Value>(&data_raw) {
                meta.branch = v
                    .get("branch")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                meta.pr_number = v.get("pr").or_else(|| v.get("pr_number")).and_then(Value::as_u64);
            }
        }
        if meta.branch.is_none() {
            if let (Some(r), Some(num)) = (repo, issue.and_then(|n| i64::try_from(n).ok())) {
                let branch: Option<String> = self
                    .conn
                    .prepare(
                        "SELECT json_extract(data, '$.branch') FROM events
                         WHERE repo = ?1 AND issue = ?2
                           AND (kind LIKE 'spawn-%' OR kind = 'spike-started')
                           AND json_extract(data, '$.branch') IS NOT NULL
                         ORDER BY seq DESC LIMIT 1",
                    )?
                    .query_row(params![r, num], |r| r.get(0))
                    .optional()?
                    .flatten();
                meta.branch = branch.filter(|s| !s.is_empty());
            }
        }
        Ok(meta)
    }

    /// The latest `limit` events (at most 500), newest first. Shorthand for [`Self::list_events`] with no cursor or kind filter.
    pub fn recent_events(&self, repo: Option<&str>, limit: usize) -> Result<Vec<EventRecord>> {
        self.list_events(repo, None, &[], limit)
    }

    /// Up to `limit` events (at most 500), newest `seq` first.
    pub fn list_events(
        &self,
        repo: Option<&str>,
        before_seq: Option<i64>,
        kinds: &[String],
        limit: usize,
    ) -> Result<Vec<EventRecord>> {
        let lim = i64::try_from(limit.min(MAX_EVENTS_PAGE)).unwrap_or(100);
        if before_seq.is_none() && kinds.is_empty() {
            let mut out = Vec::with_capacity(limit.min(MAX_EVENTS_PAGE));
            if let Some(r) = repo {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT seq, ts, repo, issue, kind, actor, data FROM events WHERE repo = ?1 ORDER BY seq DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![r, lim], parse_event_row)?;
                for row in rows {
                    out.push(row?);
                }
            } else {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT seq, ts, repo, issue, kind, actor, data FROM events ORDER BY seq DESC LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![lim], parse_event_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            return Ok(out);
        }
        let mut clauses: Vec<&str> = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(r) = repo {
            clauses.push("repo = ?");
            args.push(r.to_string().into());
        }
        if let Some(seq) = before_seq {
            clauses.push("seq < ?");
            args.push(seq.into());
        }
        if !kinds.is_empty() {
            clauses.push("kind IN (SELECT value FROM json_each(?))");
            args.push(serde_json::to_string(kinds)?.into());
        }
        args.push(lim.into());
        let filter = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let sql =
            format!("SELECT seq, ts, repo, issue, kind, actor, data FROM events {filter} ORDER BY seq DESC LIMIT ?");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), parse_event_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub(crate) fn events_of_kinds(&self, repo: &str, kinds: &[&str]) -> Result<Vec<EventRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, ts, repo, issue, kind, actor, data
             FROM events WHERE repo = ?1 AND kind IN (SELECT value FROM json_each(?2)) ORDER BY seq ASC",
        )?;
        let kinds_json = serde_json::to_string(kinds)?;
        let rows = stmt.query_map(params![repo, kinds_json], parse_event_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub(crate) fn events_of_kind_all_repos(&self, kind: &str) -> Result<Vec<EventRecord>> {
        let mut stmt = self
            .conn
            .prepare("SELECT seq, ts, repo, issue, kind, actor, data FROM events WHERE kind = ?1 ORDER BY seq ASC")?;
        let rows = stmt.query_map(params![kind], parse_event_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub(crate) fn latest_events_of_kind_per_repo(&self, kind: &str) -> Result<Vec<EventRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT e.seq, e.ts, e.repo, e.issue, e.kind, e.actor, e.data
             FROM events e
             JOIN (
                 SELECT repo, MAX(seq) AS max_seq
                 FROM events
                 WHERE kind = ?1
                 GROUP BY repo
             ) latest ON e.repo = latest.repo AND e.seq = latest.max_seq
             ORDER BY e.seq ASC",
        )?;
        let rows = stmt.query_map(params![kind], parse_event_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn queue_insert_if_missing_with_event(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        actor: &str,
        front: bool,
    ) -> Result<(QueueEntry, Option<EventRecord>)> {
        let now = Self::now_ts();
        let issue_i64 = i64::try_from(issue).unwrap_or(0);
        self.in_immediate_tx(|s| {
            if let Some(existing) = s.queue_get(repo, issue)? {
                return Ok((existing, None));
            }
            s.ensure_not_bundled(repo, issue)?;
            let pos = if front {
                let min_pos: Option<i64> = s.conn.query_row(
                    "SELECT MIN(position) FROM queue_items WHERE repo = ?1 AND stage NOT IN ('merged', 'closed')",
                    params![repo],
                    |r| r.get(0),
                )?;
                min_pos.map_or(0, |m| m.saturating_sub(10))
            } else {
                let max_pos: i64 = s.conn.query_row(
                    "SELECT COALESCE(MAX(position), 0) FROM queue_items WHERE repo = ?1",
                    params![repo],
                    |r| r.get(0),
                )?;
                max_pos + 10
            };
            s.conn
                .prepare_cached(
                    "INSERT INTO queue_items (repo, issue, position, stage, title, issue_url, updated_at)
                     VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)",
                )?
                .execute(params![repo, issue_i64, pos, title, issue_url, now])?;
            let mut data = if front {
                serde_json::json!({"position": pos, "title": title, "priority": "front"})
            } else {
                serde_json::json!({"position": pos, "title": title})
            };
            if !labels.is_empty() {
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("labels".into(), serde_json::json!(labels));
                }
            }
            let ev = s.append_event(repo, Some(issue), "queued", actor, &data)?;
            let entry = s
                .queue_get(repo, issue)?
                .ok_or_else(|| anyhow!("queue item missing after insert"))?;
            Ok((entry, Some(ev)))
        })
    }

    pub fn queue_add(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        actor: &str,
    ) -> Result<QueueEntry> {
        Ok(self
            .queue_insert_if_missing_with_event(repo, issue, title, issue_url, &[], actor, false)?
            .0)
    }

    pub(crate) fn queue_add_labeled(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        actor: &str,
    ) -> Result<QueueEntry> {
        Ok(self
            .queue_insert_if_missing_with_event(repo, issue, title, issue_url, labels, actor, false)?
            .0)
    }

    pub(crate) fn queue_add_labeled_with_event(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        actor: &str,
    ) -> Result<(QueueEntry, Option<EventRecord>)> {
        self.queue_insert_if_missing_with_event(repo, issue, title, issue_url, labels, actor, false)
    }

    pub(crate) fn queue_add_front_labeled(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        actor: &str,
    ) -> Result<QueueEntry> {
        Ok(self
            .queue_insert_if_missing_with_event(repo, issue, title, issue_url, labels, actor, true)?
            .0)
    }

    pub(crate) fn queue_add_front_labeled_with_event(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        actor: &str,
    ) -> Result<(QueueEntry, Option<EventRecord>)> {
        self.queue_insert_if_missing_with_event(repo, issue, title, issue_url, labels, actor, true)
    }

    /// Queue `issue` as a spike (drover#2): one time-boxed lane on `spike.branch`, never a PR or merge.
    pub fn queue_add_spike(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        spike: SpikeState,
        actor: &str,
    ) -> Result<QueueEntry> {
        Ok(self
            .queue_add_spike_with_event(repo, issue, title, issue_url, spike, actor)?
            .0)
    }

    pub(crate) fn queue_add_spike_with_event(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        spike: SpikeState,
        actor: &str,
    ) -> Result<(QueueEntry, Option<EventRecord>)> {
        let now = Self::now_ts();
        let issue_i64 = i64::try_from(issue).unwrap_or(0);
        self.in_immediate_tx(|s| {
            if let Some(existing) = s.queue_get(repo, issue)? {
                if existing.workflow.spike.is_some() {
                    return Ok((existing, None));
                }
                return Err(anyhow!(
                    "{repo}#{issue} is already queued as a normal issue ({}); `drover queue rm {repo} {issue}` first to run it as a spike",
                    existing.stage.as_str()
                ));
            }
            s.ensure_not_bundled(repo, issue)?;
            let max_pos: i64 = s.conn.query_row(
                "SELECT COALESCE(MAX(position), 0) FROM queue_items WHERE repo = ?1",
                params![repo],
                |r| r.get(0),
            )?;
            let pos = max_pos + 10;
            let (branch, timebox) = (spike.branch.clone(), spike.timebox_secs);
            let workflow = serde_json::to_string(&WorkflowState {
                spike: Some(spike),
                ..WorkflowState::default()
            })?;
            s.conn.execute(
                "INSERT INTO queue_items (repo, issue, position, stage, title, issue_url, updated_at, workflow)
                 VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7)",
                params![repo, issue_i64, pos, title, issue_url, now, workflow],
            )?;
            let ev = s.append_event(
                repo,
                Some(issue),
                "queued",
                actor,
                &serde_json::json!({"position": pos, "title": title, "spike": {"branch": branch, "timebox_secs": timebox}}),
            )?;
            let entry = s
                .queue_get(repo, issue)?
                .ok_or_else(|| anyhow!("queue item missing after insert"))?;
            Ok((entry, Some(ev)))
        })
    }

    /// Queue `issue` of `repo` adopting an existing open PR (`--from-pr` / `POST /api/v1/queue/adopt`).
    pub fn queue_add_from_pr(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        pr: &HostPr,
        actor: &str,
    ) -> Result<QueueEntry> {
        if !pr.same_repo {
            return Err(anyhow!(
                "PR #{} is from a fork or unverified head repository and cannot be adopted",
                pr.number
            ));
        }
        let now = Self::now_ts();
        self.in_immediate_tx(|s| {
            s.ensure_pr_untracked_by_others(repo, issue, pr)?;
            let wait_text = pr.draft.then(|| format!("PR #{} is draft", pr.number));
            let released_claim = if let Some(existing) = s.queue_get(repo, issue)? {
                let prev_claim = existing.claimed_by.clone().zip(existing.claimed_until);
                s.queue_adopt_into_existing(existing, title, issue_url, pr, now)?;
                prev_claim
            } else {
                s.queue_insert_adopted_pr(
                    repo,
                    issue,
                    title,
                    issue_url,
                    labels,
                    pr,
                    wait_text.as_deref(),
                    actor,
                    now,
                )?;
                None
            };
            if let Some((prev_by, prev_until)) = released_claim {
                s.append_event(
                    repo,
                    Some(issue),
                    "unclaimed",
                    actor,
                    &serde_json::json!({
                        "actor": actor,
                        "claimed_by": prev_by,
                        "claimed_until": prev_until,
                        "reason": "from-pr",
                        "pr": pr.number,
                    }),
                )?;
            }
            s.append_event(
                repo,
                Some(issue),
                "pr-adopted",
                actor,
                &serde_json::json!({
                    "pr": pr.number,
                    "head_branch": pr.head_branch,
                    "base_branch": pr.base_branch,
                    "draft": pr.draft,
                    "source": "from-pr",
                }),
            )?;
            s.queue_get(repo, issue)?
                .ok_or_else(|| anyhow!("queue item missing after insert"))
        })
    }

    pub(crate) fn queue_adopt_pr_drive(&self, entry: &mut QueueEntry, pr: &HostPr, actor: &str) -> Result<bool> {
        if !pr.same_repo {
            return Ok(false);
        }
        let now = Self::now_ts();
        self.in_immediate_tx(|s| {
            let Some(fresh) = s.queue_get(&entry.repo, entry.issue)? else {
                return Ok(false);
            };
            if fresh.stage != IssueStage::Queued
                || fresh.has_claim()
                || fresh.pr_number.is_some()
                || fresh.lane.is_some()
                || fresh.waiting.as_deref() == Some("starting lane")
                || fresh.workflow.spike.is_some()
                || fresh.workflow.skip_auto_adopt
                || fresh.workflow.declined_prs.contains(&pr.number)
                || s.has_open_ask(&entry.repo, entry.issue)?
            {
                return Ok(false);
            }
            if s.ensure_pr_untracked_by_others(&entry.repo, entry.issue, pr).is_err() {
                return Ok(false);
            }
            let expected_pr = ExpectedPrState::from_entry(&fresh);
            let mut updated = fresh.clone();
            apply_adopted_pr_to_entry(&mut updated, pr, now)?;
            let saved = s.queue_save_drive_in_tx(&fresh, &updated, &expected_pr, false)?;
            if saved {
                s.append_event(
                    &entry.repo,
                    Some(entry.issue),
                    "pr-adopted",
                    actor,
                    &serde_json::json!({
                        "pr": pr.number,
                        "head_branch": pr.head_branch,
                        "base_branch": pr.base_branch,
                        "draft": pr.draft,
                        "source": "auto",
                    }),
                )?;
                *entry = updated;
            }
            Ok(saved)
        })
    }

    fn find_other_pr_owner(
        &self,
        repo: &str,
        issue: u64,
        pr_number: Option<u64>,
        head_branch: Option<&str>,
    ) -> Result<Option<u64>> {
        if pr_number.is_none() && head_branch.is_none() {
            return Ok(None);
        }
        let active = self.queue_list(Some(repo), false)?;
        Ok(active
            .iter()
            .find(|e| {
                e.issue != issue
                    && ((pr_number.is_some() && e.pr_number == pr_number)
                        || (head_branch.is_some() && e.workflow.pr_head_branch.as_deref() == head_branch))
            })
            .map(|e| e.issue))
    }

    fn ensure_pr_untracked_by_others(&self, repo: &str, issue: u64, pr: &HostPr) -> Result<()> {
        if let Some(other_issue) =
            self.find_other_pr_owner(repo, issue, Some(pr.number), Some(pr.head_branch.as_str()))?
        {
            return Err(anyhow!(
                "PR #{} (`{}`) is already tracked by {repo}#{other_issue}",
                pr.number,
                pr.head_branch
            ));
        }
        let mut active = self.queue_list(Some(repo), false)?;
        self.show_bundles(Some(repo), &mut active)?;
        if let Some(bundle) = crate::bundle::building(issue, pr, &active) {
            return Err(anyhow!(
                "PR #{} (`{}`) belongs to the bundle {repo}#{bundle}",
                pr.number,
                pr.head_branch
            ));
        }
        Ok(())
    }

    fn queue_adopt_into_existing(
        &self,
        mut existing: QueueEntry,
        title: Option<&str>,
        issue_url: Option<&str>,
        pr: &HostPr,
        now: i64,
    ) -> Result<()> {
        apply_adopted_pr_to_entry(&mut existing, pr, now)?;
        if existing.title.is_none() {
            existing.title = title.map(ToString::to_string);
        }
        if existing.issue_url.is_none() {
            existing.issue_url = issue_url.map(ToString::to_string);
        }
        self.queue_upsert(&existing)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "insert helper mirrors queue_add_from_pr fields"
    )]
    fn queue_insert_adopted_pr(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        pr: &HostPr,
        wait_text: Option<&str>,
        actor: &str,
        now: i64,
    ) -> Result<()> {
        self.ensure_not_bundled(repo, issue)?;
        let issue_i64 = i64::try_from(issue).unwrap_or(0);
        let pr_i64 = i64::try_from(pr.number).unwrap_or(0);
        let max_pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), 0) FROM queue_items WHERE repo = ?1",
            params![repo],
            |r| r.get(0),
        )?;
        let pos = max_pos + 10;
        let workflow = serde_json::to_string(&WorkflowState {
            pr_head_branch: Some(pr.head_branch.clone()),
            ..WorkflowState::default()
        })?;
        self.conn.execute(
            "INSERT INTO queue_items (
                repo, issue, position, stage, pr_number, pr_url, pr_draft,
                issue_url, title, head_sha, waiting, updated_at, workflow
             ) VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                repo,
                issue_i64,
                pos,
                pr_i64,
                pr.url,
                i64::from(pr.draft),
                issue_url,
                title,
                pr.head_sha,
                wait_text,
                now,
                workflow,
            ],
        )?;
        let mut qdata = serde_json::json!({"position": pos, "title": title, "from_pr": pr.number});
        if !labels.is_empty() {
            if let Some(obj) = qdata.as_object_mut() {
                obj.insert("labels".into(), serde_json::json!(labels));
            }
        }
        self.append_event(repo, Some(issue), "queued", actor, &qdata)?;
        Ok(())
    }

    pub(crate) fn queue_mark_pr_ready(&self, repo: &str, pr_number: u64, actor: &str) -> Result<Option<u64>> {
        let now = Self::now_ts();
        let pr_i64 = i64::try_from(pr_number).unwrap_or(0);
        let draft_wait = format!("PR #{pr_number} is draft");
        self.in_immediate_tx(|s| {
            let issue_opt: Option<i64> = s
                .conn
                .query_row(
                    "SELECT issue FROM queue_items
                     WHERE repo = ?1 AND pr_number = ?2 AND stage NOT IN ('merged', 'closed')
                     LIMIT 1",
                    params![repo, pr_i64],
                    |r| r.get(0),
                )
                .optional()?;
            let matched = issue_opt.and_then(|n| u64::try_from(n).ok());
            if let Some(issue) = matched {
                let issue_i64 = i64::try_from(issue).unwrap_or(0);
                s.conn.execute(
                    "UPDATE queue_items
                     SET pr_draft = 0,
                         waiting = CASE WHEN waiting = ?3 THEN NULL ELSE waiting END,
                         updated_at = ?4
                     WHERE repo = ?1 AND issue = ?2",
                    params![repo, issue_i64, draft_wait, now],
                )?;
            }
            s.append_event(
                repo,
                matched,
                "pr-ready",
                actor,
                &serde_json::json!({ "pr": pr_number }),
            )?;
            Ok(matched)
        })
    }

    pub fn queue_get(&self, repo: &str, issue: u64) -> Result<Option<QueueEntry>> {
        let issue_i64 = i64::try_from(issue).unwrap_or(0);
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, issue, position, stage, round, blocked_by, lane, pr_number, pr_url, pr_draft,
                    issue_url, title, head_sha, failed_heads, last_verdict, waiting, updated_at, workflow,
                    claimed_by, claimed_until
             FROM queue_items WHERE repo = ?1 AND issue = ?2",
        )?;
        stmt.query_row(params![repo, issue_i64], parse_queue_row)
            .optional()
            .map_err(Into::into)
    }

    pub fn queue_list(&self, repo: Option<&str>, include_terminal: bool) -> Result<Vec<QueueEntry>> {
        let mut out = Vec::new();
        match (repo, include_terminal) {
            (Some(r), true) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT repo, issue, position, stage, round, blocked_by, lane, pr_number, pr_url, pr_draft,
                            issue_url, title, head_sha, failed_heads, last_verdict, waiting, updated_at, workflow,
                            claimed_by, claimed_until
                     FROM queue_items WHERE repo = ?1 ORDER BY position ASC, issue ASC",
                )?;
                let rows = stmt.query_map(params![r], parse_queue_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (Some(r), false) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT repo, issue, position, stage, round, blocked_by, lane, pr_number, pr_url, pr_draft,
                            issue_url, title, head_sha, failed_heads, last_verdict, waiting, updated_at, workflow,
                            claimed_by, claimed_until
                     FROM queue_items WHERE repo = ?1 AND stage NOT IN ('merged', 'closed')
                     ORDER BY position ASC, issue ASC",
                )?;
                let rows = stmt.query_map(params![r], parse_queue_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, true) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT repo, issue, position, stage, round, blocked_by, lane, pr_number, pr_url, pr_draft,
                            issue_url, title, head_sha, failed_heads, last_verdict, waiting, updated_at, workflow,
                            claimed_by, claimed_until
                     FROM queue_items ORDER BY repo ASC, position ASC, issue ASC",
                )?;
                let rows = stmt.query_map([], parse_queue_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, false) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT repo, issue, position, stage, round, blocked_by, lane, pr_number, pr_url, pr_draft,
                            issue_url, title, head_sha, failed_heads, last_verdict, waiting, updated_at, workflow,
                            claimed_by, claimed_until
                     FROM queue_items WHERE stage NOT IN ('merged', 'closed')
                     ORDER BY repo ASC, position ASC, issue ASC",
                )?;
                let rows = stmt.query_map([], parse_queue_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn queue_list_drive_candidates(
        &self,
        repo: &str,
        follow_through_waiting: &str,
    ) -> Result<Vec<QueueEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, issue, position, stage, round, blocked_by, lane, pr_number, pr_url, pr_draft,
                    issue_url, title, head_sha, failed_heads, last_verdict, waiting, updated_at, workflow,
                    claimed_by, claimed_until
             FROM queue_items
             WHERE repo = ?1
               AND (stage NOT IN ('merged', 'closed') OR lane IS NOT NULL OR (stage = 'merged' AND waiting = ?2))
             ORDER BY position ASC, issue ASC",
        )?;
        let rows = stmt.query_map(params![repo, follow_through_waiting], parse_queue_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub(crate) fn queue_done_issue_numbers(&self, repo: &str, follow_through_waiting: &str) -> Result<HashSet<u64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT issue FROM queue_items
             WHERE repo = ?1 AND stage IN ('merged', 'closed')
               AND (stage != 'merged' OR waiting IS NULL OR waiting != ?2)
               AND NOT EXISTS (SELECT 1 FROM bundle_issues b
                               WHERE b.repo = queue_items.repo AND b.bundle = queue_items.issue AND b.state = 'in')",
        )?;
        let rows = stmt.query_map(params![repo, follow_through_waiting], |r| r.get::<_, i64>(0))?;
        let mut out = HashSet::new();
        for row in rows {
            if let Ok(n) = u64::try_from(row?) {
                out.insert(n);
            }
        }
        out.extend(self.bundle_done(repo)?);
        Ok(out)
    }

    pub(crate) fn queue_find_by_lane(&self, lane: &str) -> Result<Option<(String, u64)>> {
        let row: Option<(String, i64)> = self
            .conn
            .prepare("SELECT repo, issue FROM queue_items WHERE lane = ?1 LIMIT 1")?
            .query_row(params![lane], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(row.and_then(|(repo, issue)| u64::try_from(issue).ok().map(|n| (repo, n))))
    }

    pub(crate) fn queue_clear_lane(&self, lane: &str) -> Result<Option<(String, u64)>> {
        self.in_immediate_tx(|s| {
            let found = s.queue_find_by_lane(lane)?;
            if found.is_some() {
                s.conn.execute(
                    "UPDATE queue_items SET lane = NULL, updated_at = ?2 WHERE lane = ?1",
                    params![lane, Self::now_ts()],
                )?;
            }
            Ok(found)
        })
    }

    pub(crate) fn queue_remember_cloud_left(&self, repo: &str, issue: Option<u64>, left: &str) -> Result<()> {
        self.in_immediate_tx(|s| {
            let entry = issue.map(|n| s.queue_get(repo, n)).transpose()?.flatten();
            let Some(mut entry) = entry.filter(|e| !e.workflow.cloud_late) else {
                return Ok(());
            };
            crate::cloud::close::remember_left(&mut entry, left);
            entry.workflow.cloud_unclosed = None;
            s.queue_upsert(&entry)
        })
    }

    pub(crate) fn queue_kill_unclosed(&self, lane: &str, note: &str, actor: &str) -> Result<()> {
        self.in_immediate_tx(|s| {
            let Some((repo, issue)) = s.queue_find_by_lane(lane)? else {
                return Ok(());
            };
            let Some(mut entry) = s.queue_get(&repo, issue)? else {
                return Ok(());
            };
            let before = crate::cloud::close::mark_unclosed(&mut entry, true, note.into());
            s.queue_upsert(&entry)?;
            if before.is_none() {
                let data = serde_json::json!({"lane": lane, "note": note});
                s.append_event(&repo, Some(issue), "cloud-unclosed", actor, &data)?;
            }
            Ok(())
        })
    }

    pub(crate) fn queue_stop_lane(&self, lane: &str, actor: &str) -> Result<Option<StoppedLane>> {
        self.in_immediate_tx(|s| {
            let Some((repo, issue)) = s.queue_find_by_lane(lane)? else {
                return Ok(None);
            };
            let Some(entry) = s.queue_get(&repo, issue)? else {
                return Ok(None);
            };
            let now = Self::now_ts();
            let issue_i64 = i64::try_from(issue).unwrap_or(0);
            let parked = !entry.stage.is_terminal();
            if parked {
                let waiting = format!("stopped by {actor}");
                s.conn.execute(
                    "UPDATE queue_items SET lane = NULL, stage = ?3, waiting = ?4, updated_at = ?5
                     WHERE repo = ?1 AND issue = ?2 AND lane = ?6",
                    params![repo, issue_i64, IssueStage::Parked.as_str(), waiting, now, lane],
                )?;
            } else {
                s.conn.execute(
                    "UPDATE queue_items SET lane = NULL, updated_at = ?3
                     WHERE repo = ?1 AND issue = ?2 AND lane = ?4",
                    params![repo, issue_i64, now, lane],
                )?;
            }
            Ok(Some(StoppedLane {
                repo,
                issue,
                parked,
                prev_stage: entry.stage,
                prev_waiting: entry.waiting,
            }))
        })
    }

    pub(crate) fn queue_restore_stopped_lane(&self, lane: &str, stopped: &StoppedLane) -> Result<()> {
        self.in_immediate_tx(|s| {
            let Some(fresh) = s.queue_get(&stopped.repo, stopped.issue)? else {
                return Ok(());
            };
            if fresh.lane.is_some() || (stopped.parked && fresh.stage != IssueStage::Parked) {
                return Ok(());
            }
            let issue_i64 = i64::try_from(stopped.issue).unwrap_or(0);
            s.conn.execute(
                "UPDATE queue_items SET lane = ?3, stage = ?4, waiting = ?5, updated_at = ?6
                 WHERE repo = ?1 AND issue = ?2",
                params![
                    stopped.repo,
                    issue_i64,
                    lane,
                    stopped.prev_stage.as_str(),
                    stopped.prev_waiting,
                    Self::now_ts(),
                ],
            )?;
            Ok(())
        })
    }

    pub fn queue_upsert(&self, entry: &QueueEntry) -> Result<()> {
        let blocked = serde_json::to_string(&entry.blocked_by)?;
        let failed = serde_json::to_string(&entry.failed_heads)?;
        let workflow = serde_json::to_string(&entry.workflow)?;
        self.conn
            .prepare_cached(
                "INSERT INTO queue_items (
                repo, issue, position, stage, round, blocked_by, lane, pr_number, pr_url, pr_draft,
                issue_url, title, head_sha, failed_heads, last_verdict, waiting, updated_at, workflow,
                claimed_by, claimed_until
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
             ON CONFLICT(repo, issue) DO UPDATE SET
                position = excluded.position,
                stage = excluded.stage,
                round = excluded.round,
                blocked_by = excluded.blocked_by,
                lane = excluded.lane,
                pr_number = excluded.pr_number,
                pr_url = excluded.pr_url,
                pr_draft = excluded.pr_draft,
                issue_url = COALESCE(excluded.issue_url, queue_items.issue_url),
                title = COALESCE(excluded.title, queue_items.title),
                head_sha = excluded.head_sha,
                failed_heads = excluded.failed_heads,
                last_verdict = excluded.last_verdict,
                waiting = excluded.waiting,
                updated_at = excluded.updated_at,
                workflow = excluded.workflow,
                claimed_by = excluded.claimed_by,
                claimed_until = excluded.claimed_until",
            )?
            .execute(params![
                entry.repo,
                i64::try_from(entry.issue).unwrap_or(0),
                entry.position,
                entry.stage.as_str(),
                i64::from(entry.round),
                blocked,
                entry.lane,
                entry.pr_number.map(|n| i64::try_from(n).unwrap_or(0)),
                entry.pr_url,
                i64::from(entry.pr_draft),
                entry.issue_url,
                entry.title,
                entry.head_sha,
                failed,
                entry.last_verdict,
                entry.waiting,
                entry.updated_at,
                workflow,
                entry.claimed_by,
                entry.claimed_until,
            ])?;
        Ok(())
    }

    pub(crate) fn in_immediate_tx<R>(&self, f: impl FnOnce(&Self) -> Result<R>) -> Result<R> {
        if !self.conn.is_autocommit() {
            return f(self);
        }
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match f(self) {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                drop(self.conn.execute_batch("ROLLBACK"));
                Err(e)
            }
        }
    }

    pub(crate) fn queue_get_with_open_ask(&self, repo: &str, issue: u64) -> Result<Option<(QueueEntry, bool)>> {
        self.conn.execute_batch("BEGIN")?;
        let res = (|| {
            let Some(entry) = self.queue_get(repo, issue)? else {
                return Ok(None);
            };
            let open_ask = self.has_open_ask(repo, issue)?;
            Ok(Some((entry, open_ask)))
        })();
        match res {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                drop(self.conn.execute_batch("ROLLBACK"));
                Err(e)
            }
        }
    }

    pub(crate) fn queue_save_drive(&self, entry: &QueueEntry) -> Result<bool> {
        let expected_pr = ExpectedPrState::from_entry(entry);
        self.queue_save_drive_expected(entry, &expected_pr)
    }

    pub(crate) fn queue_save_drive_expected(&self, entry: &QueueEntry, expected_pr: &ExpectedPrState) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let Some(fresh) = s.queue_get(&entry.repo, entry.issue)? else {
                return Ok(false);
            };
            s.queue_save_drive_in_tx(&fresh, entry, expected_pr, false)
        })
    }

    pub(crate) fn queue_replace_check_wait(
        &self,
        repo: &str,
        issue: u64,
        expected_pr: &ExpectedPrState,
        from: &str,
        to: &str,
    ) -> Result<bool> {
        self.queue_edit_check_wait(repo, issue, expected_pr, from, |e| e.waiting = Some(to.to_string()))
    }

    pub(crate) fn queue_edit_check_wait(
        &self,
        repo: &str,
        issue: u64,
        expected_pr: &ExpectedPrState,
        from: &str,
        edit: impl FnOnce(&mut QueueEntry),
    ) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let Some(fresh) = s.queue_get(repo, issue)? else {
                return Ok(false);
            };
            if fresh.stage != IssueStage::Checking || fresh.lane.is_some() || fresh.waiting.as_deref() != Some(from) {
                return Ok(false);
            }
            let mut entry = fresh.clone();
            edit(&mut entry);
            entry.updated_at = Self::now_ts();
            s.queue_save_drive_in_tx(&fresh, &entry, expected_pr, false)
        })
    }

    fn drive_save_allowed(
        &self,
        fresh: &QueueEntry,
        entry: &QueueEntry,
        expected_pr: &ExpectedPrState,
        allow_enter_waiting_ask: bool,
    ) -> Result<bool> {
        if !expected_pr.matches(fresh) {
            return Ok(false);
        }
        if !allow_enter_waiting_ask && entry.stage == IssueStage::WaitingAsk && fresh.stage != IssueStage::WaitingAsk {
            return Ok(false);
        }
        if entry.stage == IssueStage::Parked && fresh.stage != IssueStage::Parked {
            return Ok(false);
        }
        if fresh.stage == IssueStage::Parked && !matches!(entry.stage, IssueStage::Parked | IssueStage::Merged) {
            return Ok(false);
        }
        let now = Self::now_ts();
        if fresh.is_claimed_at(now) && !entry.is_claimed_at(now) && entry.stage != IssueStage::Merged {
            return Ok(false);
        }
        let pr_changed =
            entry.pr_number != fresh.pr_number || entry.workflow.pr_head_branch != fresh.workflow.pr_head_branch;
        let other_owner = if pr_changed {
            self.find_other_pr_owner(
                &entry.repo,
                entry.issue,
                entry.pr_number,
                entry.workflow.pr_head_branch.as_deref(),
            )?
            .is_some()
        } else {
            false
        };
        Ok(!other_owner)
    }

    pub(crate) fn queue_save_drive_in_tx(
        &self,
        fresh: &QueueEntry,
        entry: &QueueEntry,
        expected_pr: &ExpectedPrState,
        allow_enter_waiting_ask: bool,
    ) -> Result<bool> {
        if !self.drive_save_allowed(fresh, entry, expected_pr, allow_enter_waiting_ask)? {
            return Ok(false);
        }
        let mut workflow = entry.workflow.clone();
        workflow.keep_taken_out(fresh.workflow.taken_out.as_ref());
        if entry.stage.is_terminal() || matches!(entry.stage, IssueStage::WaitingAsk | IssueStage::Parked) {
            workflow.stall_retry = None;
        }
        match fresh.workflow.notes.get(crate::amend::OWNER_NOTES_KEY) {
            Some(notes) => {
                workflow
                    .notes
                    .insert(crate::amend::OWNER_NOTES_KEY.to_string(), notes.clone());
            }
            None => {
                workflow.notes.remove(crate::amend::OWNER_NOTES_KEY);
            }
        }
        let failed = serde_json::to_string(&entry.failed_heads)?;
        let workflow_json = serde_json::to_string(&workflow)?;
        let updated = self.conn.execute(
            "UPDATE queue_items SET
                stage = ?3,
                round = ?4,
                lane = ?5,
                pr_number = ?6,
                pr_url = ?7,
                pr_draft = ?8,
                issue_url = COALESCE(?9, issue_url),
                title = COALESCE(?10, title),
                head_sha = ?11,
                failed_heads = ?12,
                last_verdict = ?13,
                waiting = ?14,
                updated_at = ?15,
                workflow = ?16,
                claimed_by = CASE WHEN ?17 THEN NULL ELSE claimed_by END,
                claimed_until = CASE WHEN ?17 THEN NULL ELSE claimed_until END
             WHERE repo = ?1 AND issue = ?2",
            params![
                entry.repo,
                i64::try_from(entry.issue).unwrap_or(0),
                entry.stage.as_str(),
                i64::from(entry.round),
                entry.lane,
                entry.pr_number.map(|n| i64::try_from(n).unwrap_or(0)),
                entry.pr_url,
                i64::from(entry.pr_draft),
                entry.issue_url,
                entry.title,
                entry.head_sha,
                failed,
                entry.last_verdict,
                entry.waiting.as_deref(),
                entry.updated_at,
                workflow_json,
                entry.stage.is_terminal(),
            ],
        )?;
        Ok(updated > 0)
    }

    pub(crate) fn queue_claim_spawn<S: BuildHasher>(
        &self,
        repo: &str,
        issue: u64,
        expected_stage: IssueStage,
        target_stage: IssueStage,
        expected_pr: &ExpectedPrState,
        done_issues: &HashSet<u64, S>,
    ) -> Result<Option<SpawnClaim>> {
        self.in_immediate_tx(|s| {
            let Some(fresh) = s.queue_get(repo, issue)? else {
                return Ok(None);
            };
            if fresh.stage != expected_stage
                || fresh.lane.is_some()
                || fresh.is_claimed_at(Self::now_ts())
                || !expected_pr.matches(&fresh)
            {
                return Ok(None);
            }
            if s.has_open_ask(repo, issue)? {
                return Ok(None);
            }
            if !crate::flow::unresolved_blockers(&fresh, done_issues).is_empty() {
                return Ok(None);
            }
            let prev_waiting = fresh.waiting;
            let issue_i64 = i64::try_from(issue).unwrap_or(0);
            s.conn.execute(
                "UPDATE queue_items SET stage = ?3, waiting = ?4, updated_at = ?5 WHERE repo = ?1 AND issue = ?2",
                params![
                    repo,
                    issue_i64,
                    target_stage.as_str(),
                    Some("starting lane"),
                    Self::now_ts(),
                ],
            )?;
            Ok(Some(SpawnClaim { prev_waiting }))
        })
    }

    pub(crate) fn queue_release_spawn(
        &self,
        repo: &str,
        issue: u64,
        target_stage: IssueStage,
        expected_stage: IssueStage,
        prev_waiting: Option<&str>,
    ) -> Result<()> {
        self.in_immediate_tx(|s| {
            let Some(fresh) = s.queue_get(repo, issue)? else {
                return Ok(());
            };
            if fresh.stage != target_stage || fresh.lane.is_some() {
                return Ok(());
            }
            let issue_i64 = i64::try_from(issue).unwrap_or(0);
            s.conn.execute(
                "UPDATE queue_items SET stage = ?3, waiting = ?4, updated_at = ?5 WHERE repo = ?1 AND issue = ?2",
                params![repo, issue_i64, expected_stage.as_str(), prev_waiting, Self::now_ts(),],
            )?;
            Ok(())
        })
    }

    pub(crate) fn queue_expect_late_cloud_lane(&self, repo: &str, issue: u64) -> Result<()> {
        self.in_immediate_tx(|s| {
            let Some(mut fresh) = s.queue_get(repo, issue)? else {
                return Ok(());
            };
            fresh.workflow.cloud_late = true;
            s.queue_upsert(&fresh)
        })
    }

    pub(crate) fn queue_hold_cloud_fallback(
        &self,
        entry: &mut QueueEntry,
        claimed: IssueStage,
        back_to: IssueStage,
        waiting: &str,
        event: &Value,
        actor: &str,
    ) -> Result<()> {
        entry.workflow.cloud_tried = true;
        entry.waiting = Some(waiting.to_string());
        self.in_immediate_tx(|s| {
            let Some(mut fresh) = s.queue_get(&entry.repo, entry.issue)? else {
                return Ok(());
            };
            fresh.workflow.cloud_tried = true;
            if fresh.stage == claimed && fresh.lane.is_none() {
                fresh.stage = back_to;
                fresh.waiting = Some(waiting.to_string());
            }
            fresh.updated_at = Self::now_ts();
            s.queue_upsert(&fresh)?;
            s.append_event(&entry.repo, Some(entry.issue), "cloud-fallback", actor, event)?;
            Ok(())
        })
    }

    pub(crate) fn queue_commit_spawn(
        &self,
        entry: &QueueEntry,
        expected_pr: &ExpectedPrState,
        event: Option<(&str, &serde_json::Value)>,
        actor: &str,
    ) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let Some(fresh) = s.queue_get(&entry.repo, entry.issue)? else {
                return Ok(false);
            };
            if fresh.stage != entry.stage || !expected_pr.matches(&fresh) {
                return Ok(false);
            }
            let saved = s.queue_save_drive_in_tx(&fresh, entry, expected_pr, false)?;
            if saved {
                if let Some(name) = entry.lane.as_deref() {
                    if let Some(retry) = fresh
                        .workflow
                        .stall_retry
                        .filter(|r| name == r.lane && entry.pr_number == r.pr && entry.head_sha == r.head)
                    {
                        s.lane_watch_resume(name, entry.updated_at, retry.respawns)?;
                    } else {
                        s.lane_watch_forget(name)?;
                    }
                }
                if let Some((kind, data)) = event {
                    s.append_event(&entry.repo, Some(entry.issue), kind, actor, data)?;
                }
            }
            Ok(saved)
        })
    }

    pub(crate) fn queue_save_drive_wait(
        &self,
        entry: &QueueEntry,
        expected_stage: IssueStage,
        expected_pr: &ExpectedPrState,
        require_open_ask: bool,
        reset_for_new_pr: bool,
    ) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let Some(mut fresh) = s.queue_get(&entry.repo, entry.issue)? else {
                return Ok(false);
            };
            if fresh.stage != expected_stage
                || !expected_pr.matches(&fresh)
                || fresh.claimed_by != entry.claimed_by
                || fresh.claimed_until != entry.claimed_until
            {
                return Ok(false);
            }
            if require_open_ask && !s.has_open_ask(&entry.repo, entry.issue)? {
                return Ok(false);
            }
            let pr_changed =
                entry.pr_number != fresh.pr_number || entry.workflow.pr_head_branch != fresh.workflow.pr_head_branch;
            if pr_changed
                && s.find_other_pr_owner(
                    &entry.repo,
                    entry.issue,
                    entry.pr_number,
                    entry.workflow.pr_head_branch.as_deref(),
                )?
                .is_some()
            {
                return Ok(false);
            }
            Ok(s.exec_drive_wait_update(&mut fresh, entry, reset_for_new_pr)? > 0)
        })
    }

    fn exec_drive_wait_update(
        &self,
        fresh: &mut QueueEntry,
        entry: &QueueEntry,
        reset_for_new_pr: bool,
    ) -> Result<usize> {
        let pr_num = entry.pr_number.map(|n| i64::try_from(n).unwrap_or(0));
        let issue_i64 = i64::try_from(entry.issue).unwrap_or(0);
        let pr_draft = i64::from(entry.pr_draft);
        let reset_round = reset_for_new_pr && fresh.pr_number != entry.pr_number;
        if sync_drive_wait_workflow(&mut fresh.workflow, &entry.workflow, reset_round) {
            let workflow_json = serde_json::to_string(&fresh.workflow)?;
            let round = if reset_round { 0 } else { i64::from(fresh.round) };
            Ok(self.conn.execute(
                "UPDATE queue_items SET
                    round = ?3, pr_number = ?4, pr_url = ?5, pr_draft = ?6, head_sha = ?7,
                    last_verdict = ?8, waiting = ?9, updated_at = ?10, workflow = ?11
                 WHERE repo = ?1 AND issue = ?2",
                params![
                    entry.repo,
                    issue_i64,
                    round,
                    pr_num,
                    entry.pr_url,
                    pr_draft,
                    entry.head_sha,
                    entry.last_verdict,
                    entry.waiting,
                    entry.updated_at,
                    workflow_json,
                ],
            )?)
        } else {
            Ok(self.conn.execute(
                "UPDATE queue_items SET
                    pr_number = ?3, pr_url = ?4, pr_draft = ?5, head_sha = ?6,
                    last_verdict = ?7, waiting = ?8, updated_at = ?9
                 WHERE repo = ?1 AND issue = ?2",
                params![
                    entry.repo,
                    issue_i64,
                    pr_num,
                    entry.pr_url,
                    pr_draft,
                    entry.head_sha,
                    entry.last_verdict,
                    entry.waiting,
                    entry.updated_at,
                ],
            )?)
        }
    }

    pub(crate) fn queue_save_drive_with_ask(
        &self,
        entry: &mut QueueEntry,
        ask: Option<PendingDriveAsk<'_>>,
        forget_lane: Option<&str>,
        events: &[(&str, serde_json::Value)],
        actor: &str,
    ) -> Result<Option<(AskRecord, bool)>> {
        let expected_pr = ExpectedPrState::from_entry(entry);
        self.queue_save_drive_with_ask_expected(entry, &expected_pr, ask, forget_lane, events, actor)
    }

    pub(crate) fn queue_save_drive_with_ask_expected(
        &self,
        entry: &mut QueueEntry,
        expected_pr: &ExpectedPrState,
        ask: Option<PendingDriveAsk<'_>>,
        forget_lane: Option<&str>,
        events: &[(&str, serde_json::Value)],
        actor: &str,
    ) -> Result<Option<(AskRecord, bool)>> {
        self.in_immediate_tx(|s| {
            if let Some(lane) = forget_lane {
                s.lane_watch_forget(lane)?;
            }
            let Some(fresh) = s.queue_get(&entry.repo, entry.issue)? else {
                return Ok(None);
            };
            if !s.drive_save_allowed(&fresh, entry, expected_pr, ask.is_some())? {
                return Ok(None);
            }
            for (kind, data) in events {
                s.append_event(&entry.repo, Some(entry.issue), kind, actor, data)?;
            }
            let opened = if let Some(spec) = ask {
                let (rec, created, wait_text) = match spec {
                    PendingDriveAsk::Standard {
                        kind,
                        question,
                        options,
                        images,
                        waiting,
                    } => {
                        let (rec, created) = s.open_or_reuse_ask_in_tx(
                            &entry.repo,
                            Some(entry.issue),
                            kind,
                            question,
                            options,
                            images,
                            actor,
                        )?;
                        let wait_text = waiting.map_or_else(|| format!("ask {}", rec.id), ToOwned::to_owned);
                        (rec, created, wait_text)
                    }
                    PendingDriveAsk::StageApproval {
                        stage,
                        question,
                        images,
                    } => {
                        let (rec, created) =
                            s.open_stage_approval_ask(&entry.repo, entry.issue, stage, question, images, actor)?;
                        let wait_text = format!("ask {}", rec.id);
                        (rec, created, wait_text)
                    }
                };
                entry.stage = IssueStage::WaitingAsk;
                entry.waiting = Some(wait_text);
                Some((rec, created))
            } else {
                None
            };
            s.queue_save_drive_in_tx(&fresh, entry, expected_pr, opened.is_some())?;
            Ok(opened)
        })
    }

    pub(crate) fn queue_unblock_rethink_child(
        &self,
        repo: &str,
        issue: u64,
        blocker: u64,
        actor: &str,
    ) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let Some(mut fresh) = s.queue_get(repo, issue)? else {
                return Ok(false);
            };
            let before = fresh.blocked_by.len();
            fresh.blocked_by.retain(|b| *b != blocker);
            if fresh.blocked_by.len() == before {
                return Ok(false);
            }
            let issue_i64 = i64::try_from(issue).unwrap_or(0);
            s.conn.execute(
                "UPDATE queue_items SET blocked_by = ?1, updated_at = ?2 WHERE repo = ?3 AND issue = ?4",
                params![
                    serde_json::to_string(&fresh.blocked_by)?,
                    Self::now_ts(),
                    repo,
                    issue_i64
                ],
            )?;
            s.append_event(
                repo,
                Some(issue),
                "rethink-unblocked",
                actor,
                &serde_json::json!({"rethink": blocker}),
            )?;
            Ok(true)
        })
    }

    pub(crate) fn queue_close_rethink_child(
        &self,
        repo: &str,
        issue: u64,
        blocker: u64,
        pr_number: u64,
        closed_on_host: bool,
        actor: &str,
    ) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let fresh = s.queue_get(repo, issue)?;
            let updated = if let Some(mut entry) = fresh {
                entry.blocked_by.retain(|b| *b != blocker);
                let issue_i64 = i64::try_from(issue).unwrap_or(0);
                s.conn.execute(
                    "UPDATE queue_items SET stage = 'closed', waiting = NULL, blocked_by = ?1, updated_at = ?2
                     WHERE repo = ?3 AND issue = ?4",
                    params![
                        serde_json::to_string(&entry.blocked_by)?,
                        Self::now_ts(),
                        repo,
                        issue_i64
                    ],
                )? > 0
            } else {
                false
            };
            if updated || closed_on_host {
                s.append_event(
                    repo,
                    Some(issue),
                    "rethink-closed-child",
                    actor,
                    &serde_json::json!({"rethink": blocker, "pr": pr_number, "closed": closed_on_host}),
                )?;
            }
            Ok(updated)
        })
    }

    pub(crate) fn queue_update_workflow<R>(
        &self,
        repo: &str,
        issue: u64,
        f: impl FnOnce(&QueueEntry, &mut WorkflowState) -> Result<R>,
    ) -> Result<Option<R>> {
        self.in_immediate_tx(|s| {
            let Some(entry) = s.queue_get(repo, issue)? else {
                return Ok(None);
            };
            let mut wf = entry.workflow.clone();
            let out = f(&entry, &mut wf)?;
            s.conn.execute(
                "UPDATE queue_items SET workflow = ?3, updated_at = ?4 WHERE repo = ?1 AND issue = ?2",
                params![
                    repo,
                    i64::try_from(issue).unwrap_or(0),
                    serde_json::to_string(&wf)?,
                    Self::now_ts()
                ],
            )?;
            Ok(Some(out))
        })
    }

    pub fn queue_remove(&self, repo: &str, issue: u64, actor: &str) -> Result<bool> {
        Ok(self.queue_remove_with_event(repo, issue, actor)?.0)
    }

    pub(crate) fn queue_remove_with_event(
        &self,
        repo: &str,
        issue: u64,
        actor: &str,
    ) -> Result<(bool, Option<EventRecord>)> {
        let issue_i64 = i64::try_from(issue).unwrap_or(0);
        let n = self
            .conn
            .prepare_cached("DELETE FROM queue_items WHERE repo = ?1 AND issue = ?2")?
            .execute(params![repo, issue_i64])?;
        let ev = if n > 0 {
            self.bundle_blockers(repo, issue, &[])?;
            self.prune_spike_images()?;
            Some(self.append_event(repo, Some(issue), "dequeued", actor, &serde_json::json!({}))?)
        } else {
            None
        };
        Ok((n > 0, ev))
    }

    pub fn queue_reorder(&self, repo: &str, ordered_issues: &[u64], actor: &str) -> Result<()> {
        self.in_immediate_tx(|s| {
            let now = Self::now_ts();
            for (idx, &issue) in ordered_issues.iter().enumerate() {
                let pos = i64::try_from((idx + 1) * 10).unwrap_or(10);
                let issue_i64 = i64::try_from(issue).unwrap_or(0);
                s.conn.execute(
                    "UPDATE queue_items SET position = ?1, updated_at = ?2 WHERE repo = ?3 AND issue = ?4",
                    params![pos, now, repo, issue_i64],
                )?;
            }
            s.append_event(
                repo,
                None,
                "queue-reordered",
                actor,
                &serde_json::json!({"order": ordered_issues}),
            )?;
            Ok(())
        })
    }

    pub fn queue_set_blockers(&self, repo: &str, issue: u64, blockers: &[u64], actor: &str) -> Result<()> {
        let _ = self.queue_set_blockers_with_event(repo, issue, blockers, actor)?;
        Ok(())
    }

    pub(crate) fn queue_set_blockers_with_event(
        &self,
        repo: &str,
        issue: u64,
        blockers: &[u64],
        actor: &str,
    ) -> Result<(QueueEntry, EventRecord)> {
        self.in_immediate_tx(|s| {
            let written = s.queue_write_blockers(repo, issue, blockers, actor)?;
            s.ensure_no_bundle_loop(repo, issue)?;
            Ok(written)
        })
    }

    fn queue_write_blockers(
        &self,
        repo: &str,
        issue: u64,
        blockers: &[u64],
        actor: &str,
    ) -> Result<(QueueEntry, EventRecord)> {
        self.in_immediate_tx(|s| {
            let Some(mut entry) = s.queue_get(repo, issue)? else {
                return Err(anyhow!("{repo}#{issue} is not queued"));
            };
            let normalized = s.bundle_blockers(repo, issue, blockers)?;
            let now = Self::now_ts();
            let issue_i64 = i64::try_from(issue).unwrap_or(0);
            s.conn
                .prepare_cached(
                    "UPDATE queue_items SET blocked_by = ?1, updated_at = ?2 WHERE repo = ?3 AND issue = ?4",
                )?
                .execute(params![serde_json::to_string(&normalized)?, now, repo, issue_i64])?;
            let ev = s.append_event(
                repo,
                Some(issue),
                "blockers-updated",
                actor,
                &serde_json::json!({"blocked_by": normalized}),
            )?;
            entry.blocked_by = normalized;
            entry.updated_at = now;
            Ok((entry, ev))
        })
    }

    /// Park (`parked`) a `queued` issue so drive skips it, or return a `parked` one to `queued`.
    pub fn queue_set_parked(&self, repo: &str, issue: u64, parked: bool, actor: &str) -> Result<bool> {
        Ok(self.queue_set_parked_with_event(repo, issue, parked, actor)?.0)
    }

    pub(crate) fn queue_set_parked_with_event(
        &self,
        repo: &str,
        issue: u64,
        parked: bool,
        actor: &str,
    ) -> Result<(bool, Option<QueueEntry>, Option<EventRecord>)> {
        self.in_immediate_tx(|s| {
            let mut entry = s
                .queue_get(repo, issue)?
                .ok_or_else(|| anyhow!("{repo}#{issue} is not queued"))?;
            let (from, to) = if parked {
                (IssueStage::Queued, IssueStage::Parked)
            } else {
                (IssueStage::Parked, IssueStage::Queued)
            };
            if entry.stage == to {
                return Ok((false, None, None));
            }
            if entry.stage != from {
                return Err(anyhow!(
                    "{repo}#{issue} is {}, not {}",
                    entry.stage.as_str(),
                    from.as_str()
                ));
            }
            let now = Self::now_ts();
            let waiting = parked.then(|| format!("parked by {actor}"));
            let issue_i64 = i64::try_from(issue).unwrap_or(0);
            if !parked && entry.pr_number.is_none() {
                entry.workflow.clear_impl_retry();
                let workflow_json = serde_json::to_string(&entry.workflow)?;
                s.conn
                    .prepare_cached(
                        "UPDATE queue_items SET stage = ?1, waiting = ?2, updated_at = ?3, workflow = ?4
                         WHERE repo = ?5 AND issue = ?6",
                    )?
                    .execute(params![to.as_str(), waiting, now, workflow_json, repo, issue_i64])?;
            } else {
                s.conn
                    .prepare_cached(
                        "UPDATE queue_items SET stage = ?1, waiting = ?2, updated_at = ?3 WHERE repo = ?4 AND issue = ?5",
                    )?
                    .execute(params![to.as_str(), waiting, now, repo, issue_i64])?;
            }
            let kind = if parked { "parked" } else { "unparked" };
            let ev = s.append_event(repo, Some(issue), kind, actor, &serde_json::json!({}))?;
            entry.stage = to;
            entry.waiting = waiting;
            entry.updated_at = now;
            Ok((true, Some(entry), Some(ev)))
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "claim helper mirrors queue_add_from_pr metadata plus lease params"
    )]
    pub(crate) fn queue_claim_with_event(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        by: &str,
        ttl_secs: Option<u64>,
        force: bool,
        open_ready_pr: Option<u64>,
        actor: &str,
    ) -> Result<(QueueEntry, EventRecord)> {
        let by = by.trim();
        if by.is_empty() {
            return Err(anyhow!("claim actor (`by`) must not be empty"));
        }
        let ttl_secs = ttl_secs.unwrap_or(DEFAULT_CLAIM_TTL_SECS);
        if ttl_secs == 0 {
            return Err(anyhow!("claim TTL must be greater than zero"));
        }
        let ttl_i64 = i64::try_from(ttl_secs).map_err(|_| anyhow!("claim TTL is too large"))?;
        let now = Self::now_ts();
        let claimed_until = now
            .checked_add(ttl_i64)
            .ok_or_else(|| anyhow!("claim TTL overflows timestamp"))?;
        let wait_text = claim_wait_reason(by, claimed_until);
        self.in_immediate_tx(|s| {
            if let Some(existing) = s.queue_get(repo, issue)? {
                return s.queue_claim_existing(
                    existing,
                    title,
                    issue_url,
                    by,
                    ttl_secs,
                    claimed_until,
                    &wait_text,
                    force,
                    open_ready_pr,
                    actor,
                    now,
                );
            }
            if !force {
                if let Some(pr) = open_ready_pr {
                    return Err(anyhow!(
                        "{repo}#{issue} already has open PR #{pr} on the host; pass --force to override"
                    ));
                }
            }
            s.queue_claim_insert(
                repo,
                issue,
                title,
                issue_url,
                by,
                ttl_secs,
                claimed_until,
                &wait_text,
                force,
                actor,
                now,
            )
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper splits queue_claim_with_event for readability"
    )]
    fn queue_claim_existing(
        &self,
        mut existing: QueueEntry,
        title: Option<&str>,
        issue_url: Option<&str>,
        by: &str,
        ttl_secs: u64,
        claimed_until: i64,
        wait_text: &str,
        force: bool,
        open_ready_pr: Option<u64>,
        actor: &str,
        now: i64,
    ) -> Result<(QueueEntry, EventRecord)> {
        let same_actor = existing.claimed_by.as_deref() == Some(by);
        validate_claim_existing(&existing, same_actor, force, open_ready_pr, now)?;
        if existing.title.is_none() {
            existing.title = title.map(ToString::to_string);
        }
        if existing.issue_url.is_none() {
            existing.issue_url = issue_url.map(ToString::to_string);
        }
        if !same_actor
            && force
            && existing.lane.is_none()
            && existing.pr_number.is_none()
            && !matches!(existing.stage, IssueStage::Parked | IssueStage::WaitingAsk)
        {
            existing.stage = IssueStage::Queued;
        }
        existing.claimed_by = Some(by.to_string());
        existing.claimed_until = Some(claimed_until);
        existing.waiting = Some(wait_text.to_string());
        existing.updated_at = now;
        self.queue_upsert(&existing)?;
        let ev = self.append_event(
            &existing.repo,
            Some(existing.issue),
            "claimed",
            actor,
            &serde_json::json!({
                "actor": actor,
                "claimed_by": by,
                "claimed_until": claimed_until,
                "ttl_secs": ttl_secs,
                "renewed": same_actor,
                "forced": force,
                "created": false,
            }),
        )?;
        Ok((existing, ev))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper splits queue_claim_with_event for readability"
    )]
    fn queue_claim_insert(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        by: &str,
        ttl_secs: u64,
        claimed_until: i64,
        wait_text: &str,
        force: bool,
        actor: &str,
        now: i64,
    ) -> Result<(QueueEntry, EventRecord)> {
        self.ensure_not_bundled(repo, issue)?;
        let issue_i64 = i64::try_from(issue).unwrap_or(0);
        let max_pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), 0) FROM queue_items WHERE repo = ?1",
            params![repo],
            |r| r.get(0),
        )?;
        let pos = max_pos + 10;
        self.conn.execute(
            "INSERT INTO queue_items (
                repo, issue, position, stage, title, issue_url, waiting, updated_at, claimed_by, claimed_until
             ) VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                repo,
                issue_i64,
                pos,
                title,
                issue_url,
                wait_text,
                now,
                by,
                claimed_until,
            ],
        )?;
        let ev = self.append_event(
            repo,
            Some(issue),
            "claimed",
            actor,
            &serde_json::json!({
                "actor": actor,
                "claimed_by": by,
                "claimed_until": claimed_until,
                "ttl_secs": ttl_secs,
                "renewed": false,
                "forced": force,
                "created": true,
            }),
        )?;
        let entry = self
            .queue_get(repo, issue)?
            .ok_or_else(|| anyhow!("queue item missing after claim insert"))?;
        Ok((entry, ev))
    }

    pub(crate) fn queue_unclaim_with_event(
        &self,
        repo: &str,
        issue: u64,
        by: Option<&str>,
        force: bool,
        issue_closed: bool,
        actor: &str,
    ) -> Result<(QueueEntry, EventRecord)> {
        let req_by = by.map(str::trim).filter(|s| !s.is_empty());
        let now = Self::now_ts();
        self.in_immediate_tx(|s| {
            let mut existing = s
                .queue_get(repo, issue)?
                .ok_or_else(|| anyhow!("{repo}#{issue} is not queued"))?;
            existing.check_unclaim(req_by, force)?;
            let (prev_by, prev_until) = (existing.claimed_by.clone(), existing.claimed_until);
            let settled = s.end_claim(&mut existing, issue_closed, now)?;
            s.queue_upsert(&existing)?;
            let ev = s.append_event(
                repo,
                Some(issue),
                "unclaimed",
                actor,
                &serde_json::json!({
                    "actor": actor,
                    "claimed_by": prev_by,
                    "claimed_until": prev_until,
                    "by": req_by,
                    "forced": force,
                    "issue_closed": settled,
                }),
            )?;
            Ok((existing, ev))
        })
    }

    fn end_claim(&self, entry: &mut QueueEntry, issue_closed: bool, now: i64) -> Result<bool> {
        let idle = !entry.stage.is_terminal()
            && entry.lane.is_none()
            && !matches!(entry.stage, IssueStage::Parked | IssueStage::WaitingAsk);
        let settled = issue_closed && idle && !self.has_open_ask(&entry.repo, entry.issue)?;
        entry.claimed_by = None;
        entry.claimed_until = None;
        entry.waiting = settled.then(|| "issue closed on the host".into());
        if settled {
            entry.stage = IssueStage::Closed;
        } else if idle && entry.pr_number.is_none() {
            entry.stage = IssueStage::Queued;
        }
        entry.updated_at = now;
        Ok(settled)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "expiry rechecks the holder and deadline it was decided on"
    )]
    pub(crate) fn queue_expire_claim(
        &self,
        repo: &str,
        issue: u64,
        expected_by: &str,
        expected_until: i64,
        now: i64,
        issue_closed: bool,
        actor: &str,
    ) -> Result<Option<QueueEntry>> {
        self.in_immediate_tx(|s| {
            let Some(mut fresh) = s.queue_get(repo, issue)? else {
                return Ok(None);
            };
            if fresh.claimed_by.as_deref() != Some(expected_by)
                || fresh.claimed_until != Some(expected_until)
                || now < expected_until
            {
                return Ok(None);
            }
            if s.end_claim(&mut fresh, issue_closed, now)? != issue_closed {
                return Ok(None);
            }
            s.queue_upsert(&fresh)?;
            s.append_event(
                repo,
                Some(issue),
                "claim-expired",
                actor,
                &serde_json::json!({
                    "claimed_by": expected_by,
                    "claimed_until": expected_until,
                    "issue_closed": issue_closed,
                }),
            )?;
            Ok(Some(fresh))
        })
    }

    pub(crate) fn land_hold_set(&self, scope: &str, held: bool, reason: &str, actor: &str) -> Result<bool> {
        let n = if held {
            self.conn.execute(
                "INSERT OR IGNORE INTO land_holds (scope, reason, actor, since) VALUES (?1, ?2, ?3, ?4)",
                params![scope, reason, actor, Self::now_ts()],
            )?
        } else {
            self.conn
                .execute("DELETE FROM land_holds WHERE scope = ?1", params![scope])?
        };
        if n > 0 {
            let kind = if held { "land-paused" } else { "land-resumed" };
            let repo = if scope == FLEET_SCOPE { "drover" } else { scope };
            self.append_event(
                repo,
                None,
                kind,
                actor,
                &serde_json::json!({"scope": scope, "reason": reason}),
            )?;
        }
        Ok(n > 0)
    }

    /// Every merge hold in place, fleet-wide first.
    pub fn land_holds(&self) -> Result<Vec<LandHold>> {
        let mut stmt = self
            .conn
            .prepare("SELECT scope, reason, actor, since FROM land_holds ORDER BY scope = ?1 DESC, scope ASC")?;
        let rows = stmt.query_map(params![FLEET_SCOPE], |r| {
            Ok(LandHold {
                scope: r.get(0)?,
                reason: r.get(1)?,
                actor: r.get(2)?,
                since: r.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub(crate) fn land_hold_for(&self, repo: &str) -> Result<Option<LandHold>> {
        Ok(self
            .land_holds()?
            .into_iter()
            .find(|h| h.scope == FLEET_SCOPE || h.scope == repo))
    }

    pub fn create_ask(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        question: &str,
        options: &[String],
        actor: &str,
    ) -> Result<AskRecord> {
        Ok(self
            .create_ask_with_event(repo, issue, kind, question, options, actor)?
            .0)
    }

    pub(crate) fn create_ask_with_event(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        question: &str,
        options: &[String],
        actor: &str,
    ) -> Result<(AskRecord, EventRecord)> {
        self.in_immediate_tx(|s| s.insert_ask_with_event(repo, issue, kind, question, options, &[], actor, false))
    }

    #[allow(clippy::too_many_arguments, reason = "one column per argument of the asks row")]
    fn insert_ask(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        question: &str,
        options: &[String],
        images: &[String],
        actor: &str,
        drive_owned: bool,
    ) -> Result<AskRecord> {
        Ok(self
            .insert_ask_with_event(repo, issue, kind, question, options, images, actor, drive_owned)?
            .0)
    }

    #[allow(clippy::too_many_arguments, reason = "one column per argument of the asks row")]
    fn insert_ask_with_event(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        question: &str,
        options: &[String],
        images: &[String],
        actor: &str,
        drive_owned: bool,
    ) -> Result<(AskRecord, EventRecord)> {
        let now = Self::now_ts();
        let next_n: i64 = self
            .conn
            .prepare_cached(
                "SELECT COALESCE(MAX(CASE WHEN id LIKE 'q%' THEN CAST(SUBSTR(id, 2) AS INTEGER) ELSE 0 END), 0) + 1 FROM asks",
            )?
            .query_row([], |r| r.get(0))?;
        let id = format!("q{next_n}");
        let opts_json = serde_json::to_string(options)?;
        let images_json = serde_json::to_string(images)?;
        self.conn
            .prepare_cached(
                "INSERT INTO asks (id, repo, issue, kind, question, options, status, created_at, drive_owned, images)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', ?7, ?8, ?9)",
            )?
            .execute(params![
                id,
                repo,
                issue.map(|n| i64::try_from(n).unwrap_or(0)),
                kind,
                question,
                opts_json,
                now,
                drive_owned,
                images_json
            ])?;
        let logged = if kind == intake::ASK_KIND {
            intake::WITHHELD
        } else {
            question
        };
        let ev = self.append_event(
            repo,
            issue,
            "ask-opened",
            actor,
            &serde_json::json!({"id": id, "kind": kind, "question": logged, "options": options, "images": images}),
        )?;
        Ok((
            AskRecord {
                id,
                repo: repo.to_string(),
                issue,
                kind: kind.to_string(),
                question: question.to_string(),
                options: options.to_vec(),
                status: "open".to_string(),
                answer: None,
                answered_by: None,
                created_at: now,
                answered_at: None,
                images: images.to_vec(),
            },
            ev,
        ))
    }

    fn open_or_reuse_ask_in_tx(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        question: &str,
        options: &[String],
        images: &[String],
        actor: &str,
    ) -> Result<(AskRecord, bool)> {
        if let Some(existing) = self.find_open_ask(repo, issue, kind)? {
            return Ok((existing, false));
        }
        Ok((
            self.insert_ask(repo, issue, kind, question, options, images, actor, true)?,
            true,
        ))
    }

    /// Drive's owner approval ask for a finished `design` / `architect` stage (`kind` is the stage name), with its mockup `images` attached.
    pub fn open_stage_approval_ask(
        &self,
        repo: &str,
        issue: u64,
        stage: PreImplStage,
        question: &str,
        images: &[String],
        actor: &str,
    ) -> Result<(AskRecord, bool)> {
        let kind = stage.as_str();
        self.in_immediate_tx(|s| {
            if let Some(existing) = s.find_open_ask(repo, Some(issue), kind)? {
                return Ok((existing, false));
            }
            let options = [APPROVE_STAGE_OPTION, REQUEST_REVISIONS_OPTION, PARK_OPTION].map(String::from);
            Ok((
                s.insert_ask(repo, Some(issue), kind, question, &options, images, actor, true)?,
                true,
            ))
        })
    }

    pub(crate) fn has_open_ask(&self, repo: &str, issue: u64) -> Result<bool> {
        let issue_i = i64::try_from(issue).map_err(|e| anyhow!("issue number {issue} out of range: {e}"))?;
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM asks WHERE repo = ?1 AND issue = ?2 AND status = 'open' LIMIT 1",
                params![repo, issue_i],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub(crate) fn get_ask(&self, id: &str) -> Result<Option<AskRecord>> {
        self.conn
            .query_row(
                "SELECT id, repo, issue, kind, question, options, status, answer, answered_by, created_at, answered_at, images
                 FROM asks WHERE id = ?1",
                params![id],
                parse_ask_row,
            )
            .optional()
            .map_err(Into::into)
    }

    fn find_open_ask(&self, repo: &str, issue: Option<u64>, kind: &str) -> Result<Option<AskRecord>> {
        let Some(issue_n) = issue else {
            return Ok(None);
        };
        let issue_i = i64::try_from(issue_n).map_err(|e| anyhow!("issue number {issue_n} out of range: {e}"))?;
        self.conn
            .query_row(
                "SELECT id, repo, issue, kind, question, options, status, answer, answered_by, created_at, answered_at, images
                 FROM asks WHERE repo = ?1 AND issue = ?2 AND kind = ?3 AND status = 'open' AND drive_owned = 1
                 ORDER BY created_at ASC, rowid ASC LIMIT 1",
                params![repo, issue_i, kind],
                parse_ask_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Returns all open asks — BOTH per-issue and fleet-wide (`issue: None`) — consistently across CLI, `/api/v1/asks`, MCP, and UI (fixes v1's `#3406` hidden thread-ask bug by design).
    pub fn list_asks(&self, repo: Option<&str>, open_only: bool) -> Result<Vec<AskRecord>> {
        let mut out = Vec::new();
        match (repo, open_only) {
            (Some(r), true) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT id, repo, issue, kind, question, options, status, answer, answered_by, created_at, answered_at, images
                     FROM asks WHERE repo = ?1 AND status = 'open' ORDER BY created_at ASC",
                )?;
                let rows = stmt.query_map(params![r], parse_ask_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (Some(r), false) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT id, repo, issue, kind, question, options, status, answer, answered_by, created_at, answered_at, images
                     FROM asks WHERE repo = ?1 ORDER BY created_at ASC",
                )?;
                let rows = stmt.query_map(params![r], parse_ask_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, true) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT id, repo, issue, kind, question, options, status, answer, answered_by, created_at, answered_at, images
                     FROM asks WHERE status = 'open' ORDER BY created_at ASC",
                )?;
                let rows = stmt.query_map([], parse_ask_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, false) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT id, repo, issue, kind, question, options, status, answer, answered_by, created_at, answered_at, images
                     FROM asks ORDER BY created_at ASC",
                )?;
                let rows = stmt.query_map([], parse_ask_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
        }
        Ok(out)
    }

    pub fn answer_ask(&self, id: &str, choice: &str, actor: &str) -> Result<AskRecord> {
        self.answer_ask_with_pr(id, choice, actor, None)
    }

    pub(crate) fn answer_ask_with_pr(
        &self,
        id: &str,
        choice: &str,
        actor: &str,
        adopted_pr: Option<&HostPr>,
    ) -> Result<AskRecord> {
        Ok(self.answer_ask_with_pr_delta(id, choice, actor, adopted_pr)?.0)
    }

    pub(crate) fn answer_ask_with_pr_delta(
        &self,
        id: &str,
        choice: &str,
        actor: &str,
        adopted_pr: Option<&HostPr>,
    ) -> Result<(AskRecord, Option<QueueEntry>, Vec<EventRecord>)> {
        let now = Self::now_ts();
        self.in_immediate_tx(|s| {
            let existing = s.get_ask(id)?.ok_or_else(|| anyhow!("ask `{id}` not found"))?;
            if existing.status != "open" {
                return Err(anyhow!("ask `{id}` is already {}", existing.status));
            }
            let resolved = resolve_ask_choice(&existing.options, choice);
            let drive_owned = s.is_drive_owned(id)?;
            let validated_pr = if drive_owned && existing.kind == "pr-adopt" {
                validate_pr_adopt_resolution(&existing, &resolved, adopted_pr)?
            } else {
                None
            };
            s.conn
                .prepare_cached(
                    "UPDATE asks SET status = 'answered', answer = ?1, answered_by = ?2, answered_at = ?3 WHERE id = ?4",
                )?
                .execute(params![resolved, actor, now, id])?;
            let mut events = Vec::with_capacity(2);
            events.push(s.append_event(
                &existing.repo,
                existing.issue,
                "ask-answered",
                actor,
                &serde_json::json!({"id": id, "answer": resolved}),
            )?);
            let updated_queue =
                s.apply_answer_to_queue(&existing, &resolved, validated_pr, drive_owned, actor, now, &mut events)?;
            s.prune_spike_images()?;
            let images = s.get_ask(id)?.map_or_default(|a| a.images);
            Ok((
                AskRecord {
                    status: "answered".into(),
                    answer: Some(resolved),
                    answered_by: Some(actor.to_string()),
                    answered_at: Some(now),
                    images,
                    ..existing
                },
                updated_queue,
                events,
            ))
        })
    }

    fn apply_answer_to_queue(
        &self,
        ask: &AskRecord,
        resolved: &str,
        validated_pr: Option<&HostPr>,
        drive_owned: bool,
        actor: &str,
        now: i64,
        events: &mut Vec<EventRecord>,
    ) -> Result<Option<QueueEntry>> {
        let Some(issue_n) = ask.issue else {
            return Ok(None);
        };
        let Some(mut entry) = self.queue_get(&ask.repo, issue_n)? else {
            return Ok(None);
        };
        if entry.stage != IssueStage::WaitingAsk {
            return Ok(None);
        }
        self.apply_spike_answer(&mut entry, ask, resolved, actor, events)?;
        if drive_owned && ask.kind == MERGE_ASK_KIND {
            entry.workflow.merge_retry = None;
        }
        if drive_owned && ask.kind == BODY_ASK_KIND {
            entry.workflow.body_gate = None;
        }
        if is_park_answer(resolved) {
            entry.stage = IssueStage::Parked;
            entry.waiting = Some(format!("parked by ask {}", ask.id));
            entry.updated_at = now;
            self.queue_upsert(&entry)?;
            events.push(self.append_event(
                &ask.repo,
                Some(issue_n),
                "parked",
                actor,
                &serde_json::json!({"ask": ask.id, "answer": resolved}),
            )?);
        } else {
            let mut keep_waiting = false;
            if drive_owned {
                if is_round_grant_answer(resolved, &ask.options) {
                    entry.round = entry.round.saturating_sub(1);
                }
                if is_retry_impl_answer(resolved) {
                    entry.workflow.clear_impl_retry();
                }
                if let Some(stage) =
                    PreImplStage::from_role(&ask.kind).filter(|_| ask.options.iter().any(|o| o == APPROVE_STAGE_OPTION))
                {
                    self.apply_stage_approval(&mut entry, stage, ask, resolved, actor, events)?;
                }
                if ask.kind == "pr-adopt" {
                    keep_waiting =
                        self.apply_pr_adopt_answer(&mut entry, ask, resolved, validated_pr, actor, now, events)?;
                }
            }
            entry.stage = IssueStage::Queued;
            if !keep_waiting {
                entry.waiting = None;
            }
            entry.updated_at = now;
            self.queue_upsert(&entry)?;
        }
        Ok(Some(entry))
    }

    fn apply_spike_answer(
        &self,
        entry: &mut QueueEntry,
        ask: &AskRecord,
        resolved: &str,
        actor: &str,
        events: &mut Vec<EventRecord>,
    ) -> Result<()> {
        let Some(spike) = entry.workflow.spike.as_mut().filter(|sp| sp.findings.is_some()) else {
            return Ok(());
        };
        if let Some(decision) = SpikeDecision::from_answer(resolved) {
            spike.decision = Some(decision);
            events.push(self.append_event(
                &ask.repo,
                Some(entry.issue),
                "spike-decided",
                actor,
                &serde_json::json!({"ask": ask.id, "decision": decision}),
            )?);
        }
        Ok(())
    }

    fn apply_pr_adopt_answer(
        &self,
        entry: &mut QueueEntry,
        ask: &AskRecord,
        resolved: &str,
        validated_pr: Option<&HostPr>,
        actor: &str,
        now: i64,
        events: &mut Vec<EventRecord>,
    ) -> Result<bool> {
        if resolved.trim().eq_ignore_ascii_case(START_FRESH_PR_OPTION) {
            entry.workflow.skip_auto_adopt = true;
            let mut declined_branches = Vec::new();
            for (pr_num, branch) in offered_adopt_prs(&ask.options) {
                if !entry.workflow.declined_prs.contains(&pr_num) {
                    entry.workflow.declined_prs.push(pr_num);
                }
                if let Some(b) = branch {
                    declined_branches.push(b);
                }
            }
            let default_branch = format!("drover/issue-{}", entry.issue);
            if declined_branches.iter().any(|b| b == &default_branch) {
                let active = self.queue_list(Some(&ask.repo), false)?;
                let branch = allocate_fresh_branch(entry.issue, |cand| {
                    declined_branches.iter().any(|b| b == cand)
                        || active.iter().any(|e| {
                            e.issue != entry.issue
                                && (e.workflow.pr_head_branch.as_deref() == Some(cand)
                                    || e.workflow.impl_branch.as_deref() == Some(cand))
                        })
                });
                entry.workflow.impl_branch = Some(branch);
            }
            return Ok(false);
        }
        let pr = validated_pr
            .ok_or_else(|| anyhow!("PR adoption answer `{resolved}` requires live host validation before applying"))?;
        self.ensure_pr_untracked_by_others(&ask.repo, entry.issue, pr)?;
        apply_adopted_pr_to_entry(entry, pr, now)?;
        events.push(self.append_event(
            &ask.repo,
            Some(entry.issue),
            "pr-adopted",
            actor,
            &serde_json::json!({
                "pr": pr.number,
                "head_branch": pr.head_branch,
                "base_branch": pr.base_branch,
                "draft": pr.draft,
                "source": "ask",
                "ask": ask.id,
            }),
        )?);
        Ok(entry.waiting.is_some())
    }

    fn apply_stage_approval(
        &self,
        entry: &mut QueueEntry,
        stage: PreImplStage,
        ask: &AskRecord,
        resolved: &str,
        actor: &str,
        events: &mut Vec<EventRecord>,
    ) -> Result<()> {
        let name = stage.as_str();
        if resolved.trim().eq_ignore_ascii_case(APPROVE_STAGE_OPTION) {
            events.push(self.append_event(
                &ask.repo,
                Some(entry.issue),
                "stage-approved",
                actor,
                &serde_json::json!({"stage": name, "ask": ask.id}),
            )?);
            return Ok(());
        }
        let feedback = if resolved.trim().eq_ignore_ascii_case(REQUEST_REVISIONS_OPTION) {
            "The owner requested revisions without further detail: review and improve the previous notes.".to_string()
        } else {
            resolved.trim().to_string()
        };
        entry.workflow.done.retain(|d| !d.eq_ignore_ascii_case(name));
        entry.workflow.notes.insert(stage_feedback_key(stage), feedback);
        entry.round = 0;
        events.push(self.append_event(
            &ask.repo,
            Some(entry.issue),
            "stage-revisions-requested",
            actor,
            &serde_json::json!({"stage": name, "ask": ask.id, "answer": resolved}),
        )?);
        Ok(())
    }

    pub(crate) fn is_drive_owned(&self, id: &str) -> Result<bool> {
        let owned: Option<Option<i64>> = self
            .conn
            .query_row("SELECT drive_owned FROM asks WHERE id = ?1", params![id], |r| r.get(0))
            .optional()?;
        Ok(owned.flatten().is_some_and(|o| o != 0))
    }

    pub fn create_agent_key(&self, name: &str, read_only: bool) -> Result<String> {
        let now = Self::now_ts();
        let raw_token = generate_token(name, now);
        let hash = hash_token(&raw_token);
        self.conn.execute(
            "INSERT INTO agent_keys (name, token_hash, created_at, revoked_at, read_only)
             VALUES (?1, ?2, ?3, NULL, ?4)
             ON CONFLICT(name) DO UPDATE SET token_hash = excluded.token_hash, created_at = excluded.created_at,
                revoked_at = NULL, read_only = excluded.read_only",
            params![name, hash, now, read_only],
        )?;
        Ok(raw_token)
    }

    pub fn verify_agent_key(&self, token: &str) -> Result<Option<AgentKeyInfo>> {
        let hash = hash_token(token);
        self.conn
            .query_row(
                "SELECT name, created_at, revoked_at, read_only FROM agent_keys WHERE token_hash = ?1 AND revoked_at IS NULL",
                params![hash],
                agent_key,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_agent_keys(&self) -> Result<Vec<AgentKeyInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, created_at, revoked_at, read_only FROM agent_keys ORDER BY name ASC")?;
        let rows = stmt.query_map([], agent_key)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn revoke_agent_key(&self, name: &str) -> Result<bool> {
        let now = Self::now_ts();
        let n = self.conn.execute(
            "UPDATE agent_keys SET revoked_at = ?1 WHERE name = ?2 AND revoked_at IS NULL",
            params![now, name],
        )?;
        Ok(n > 0)
    }

    /// Adds or replaces the subscription for its endpoint.
    pub fn push_subscribe(&self, sub: &PushSubscription) -> Result<PushSubscription> {
        let now = Self::now_ts();
        self.conn.execute(
            "INSERT INTO push_subscriptions (endpoint, p256dh, auth, label, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(endpoint) DO UPDATE SET
                p256dh = excluded.p256dh, auth = excluded.auth, label = excluded.label, created_at = excluded.created_at",
            params![sub.endpoint, sub.p256dh, sub.auth, sub.label, now],
        )?;
        Ok(PushSubscription {
            created_at: now,
            ..sub.clone()
        })
    }

    pub fn push_unsubscribe(&self, endpoint: &str) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM push_subscriptions WHERE endpoint = ?1", params![endpoint])?;
        Ok(n > 0)
    }

    pub fn push_subscriptions(&self) -> Result<Vec<PushSubscription>> {
        let mut stmt = self.conn.prepare(
            "SELECT endpoint, p256dh, auth, label, created_at FROM push_subscriptions ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PushSubscription {
                endpoint: r.get(0)?,
                p256dh: r.get(1)?,
                auth: r.get(2)?,
                label: r.get(3)?,
                created_at: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub(crate) fn push_vapid_key_or_insert(&self, fresh: &str) -> Result<String> {
        self.conn.execute(
            "INSERT OR IGNORE INTO push_vapid (id, private_key, created_at) VALUES (1, ?1, ?2)",
            params![fresh, Self::now_ts()],
        )?;
        self.push_vapid_key()?
            .ok_or_else(|| anyhow!("VAPID key missing after insert"))
    }

    pub(crate) fn push_escalation_swap(
        &self,
        repo: &str,
        rate_limited: Option<bool>,
        recovery: bool,
    ) -> Result<((bool, bool), (bool, bool))> {
        let existing: Option<(bool, bool)> = self
            .conn
            .prepare_cached("SELECT rate_limited, recovery FROM push_escalations WHERE repo = ?1")?
            .query_row(params![repo], |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?)))
            .optional()?;
        let before = existing.unwrap_or_default();
        let now = (rate_limited.unwrap_or(before.0), recovery);
        if (existing.is_some() && before == now) || (existing.is_none() && now == (false, false)) {
            return Ok((before, now));
        }
        self.conn
            .prepare_cached(
                "INSERT INTO push_escalations (repo, rate_limited, recovery, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(repo) DO UPDATE SET
                rate_limited = excluded.rate_limited, recovery = excluded.recovery, updated_at = excluded.updated_at",
            )?
            .execute(params![repo, now.0, now.1, Self::now_ts()])?;
        Ok((before, now))
    }

    pub(crate) fn lane_watch_observe(
        &self,
        lane: &str,
        fingerprint: &str,
        now: i64,
        recover_secs: i64,
    ) -> Result<LaneWatch> {
        self.conn.execute(
            "INSERT INTO lane_watch (lane, fingerprint, changed_at, since) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(lane) DO UPDATE SET
                nudged = CASE WHEN fingerprint <> excluded.fingerprint AND excluded.changed_at - since >= ?4
                    THEN 0 ELSE nudged END,
                respawns = CASE WHEN fingerprint <> '' AND fingerprint <> excluded.fingerprint AND excluded.changed_at - since >= ?4
                    THEN 0 ELSE respawns END,
                since = CASE WHEN fingerprint = '' THEN excluded.changed_at ELSE since END,
                changed_at = CASE WHEN fingerprint = excluded.fingerprint THEN changed_at ELSE excluded.changed_at END,
                fingerprint = excluded.fingerprint",
            params![lane, fingerprint, now, recover_secs],
        )?;
        self.conn
            .query_row(
                "SELECT changed_at, nudged, respawns FROM lane_watch WHERE lane = ?1",
                params![lane],
                |r| {
                    Ok(LaneWatch {
                        changed_at: r.get(0)?,
                        nudged: r.get(1)?,
                        respawns: r.get(2)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    pub(crate) fn lane_watch_set(&self, lane: &str, changed_at: i64, nudged: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE lane_watch SET nudged = ?3, changed_at = ?2, since = ?2 WHERE lane = ?1",
            params![lane, changed_at, nudged],
        )?;
        Ok(())
    }

    pub(crate) fn lane_watch_resume(&self, lane: &str, now: i64, respawns: u32) -> Result<()> {
        self.conn.execute(
            "INSERT INTO lane_watch (lane, fingerprint, changed_at, nudged, respawns, since) VALUES (?1, '', ?2, 0, ?3, ?2)
             ON CONFLICT(lane) DO UPDATE SET
                fingerprint = '', changed_at = ?2, nudged = 0, respawns = ?3, since = ?2",
            params![lane, now, respawns],
        )?;
        Ok(())
    }

    pub(crate) fn lane_watch_observe_job(&self, lane: &str, fingerprint: &str, now: i64) -> Result<LaneWatch> {
        self.conn.execute(
            "INSERT INTO lane_watch (lane, fingerprint, changed_at, since, is_job) VALUES (?1, ?2, ?3, ?3, 1)
             ON CONFLICT(lane) DO UPDATE SET
                changed_at = CASE WHEN fingerprint = excluded.fingerprint THEN changed_at ELSE excluded.changed_at END,
                fingerprint = excluded.fingerprint,
                is_job = 1",
            params![lane, fingerprint, now],
        )?;
        self.conn
            .query_row(
                "SELECT changed_at, nudged, respawns FROM lane_watch WHERE lane = ?1",
                params![lane],
                |r| {
                    Ok(LaneWatch {
                        changed_at: r.get(0)?,
                        nudged: r.get(1)?,
                        respawns: r.get(2)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    pub(crate) fn lane_watch_forget(&self, lane: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM lane_watch WHERE lane = ?1", params![lane])?;
        self.lane_progress_forget(lane)
    }

    pub(crate) fn lane_watch_prune(&self) -> Result<()> {
        self.conn
            .prepare_cached(
                "DELETE FROM lane_watch WHERE is_job = 0 AND lane NOT IN (SELECT lane FROM queue_items WHERE lane IS NOT NULL)",
            )?
            .execute([])?;
        Ok(())
    }

    pub(crate) fn lane_watch_prune_jobs(&self, live_job_lanes: &[&str]) -> Result<()> {
        if live_job_lanes.is_empty() {
            self.conn
                .prepare_cached("DELETE FROM lane_watch WHERE is_job = 1")?
                .execute([])?;
        } else {
            let names_json = serde_json::to_string(live_job_lanes)?;
            self.conn
                .prepare_cached(
                    "DELETE FROM lane_watch WHERE is_job = 1 AND lane NOT IN (SELECT value FROM json_each(?1))",
                )?
                .execute(params![names_json])?;
        }
        Ok(())
    }

    pub(crate) fn active_account(&self, provider: &str) -> Result<Option<String>> {
        self.conn
            .prepare_cached("SELECT account FROM active_accounts WHERE provider = ?1")?
            .query_row(params![provider], |r| r.get(0))
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn all_active_accounts(&self) -> Result<BTreeMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT provider, account FROM active_accounts")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (provider, account) = row?;
            out.insert(provider, account);
        }
        Ok(out)
    }

    pub(crate) fn set_active_account(&self, provider: &str, account: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO active_accounts (provider, account, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(provider) DO UPDATE SET account = excluded.account, updated_at = excluded.updated_at",
            params![provider, account, Self::now_ts()],
        )?;
        Ok(())
    }

    pub fn push_vapid_key(&self) -> Result<Option<String>> {
        self.conn
            .query_row("SELECT private_key FROM push_vapid WHERE id = 1", [], |r| r.get(0))
            .optional()
            .map_err(Into::into)
    }
}

struct RecentDoneRaw {
    repo: String,
    issue: i64,
    merged_at: i64,
    data_raw: String,
    q_title: Option<String>,
    q_pr: Option<i64>,
    q_sha: Option<String>,
}

fn read_recent_done_raw(r: &rusqlite::Row<'_>) -> rusqlite::Result<RecentDoneRaw> {
    Ok(RecentDoneRaw {
        repo: r.get(0)?,
        issue: r.get(1)?,
        merged_at: r.get(2)?,
        data_raw: r.get(3)?,
        q_title: r.get(4)?,
        q_pr: r.get(5)?,
        q_sha: r.get(6)?,
    })
}

fn build_recent_done_item(raw: RecentDoneRaw) -> Option<RecentDoneItem> {
    let issue = u64::try_from(raw.issue).ok()?;
    let data: Value = serde_json::from_str(&raw.data_raw).unwrap_or(Value::Null);
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| raw.q_title.filter(|s| !s.is_empty()));
    let pr_number = data
        .get("pr")
        .or_else(|| data.get("pr_number"))
        .and_then(Value::as_u64)
        .or_else(|| raw.q_pr.and_then(|n| u64::try_from(n).ok()));
    let merge_sha = data
        .get("merge_sha")
        .or_else(|| data.get("head_sha"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| raw.q_sha.filter(|s| !s.is_empty()));
    Some(RecentDoneItem {
        repo: raw.repo,
        issue,
        title,
        pr_number,
        merge_sha,
        merged_at: raw.merged_at,
    })
}

fn validate_claim_existing(
    existing: &QueueEntry,
    same_actor: bool,
    force: bool,
    open_ready_pr: Option<u64>,
    now: i64,
) -> Result<()> {
    let (repo, issue) = (&existing.repo, existing.issue);
    if existing.stage.is_terminal() {
        return Err(anyhow!("{repo}#{issue} is already {}", existing.stage.as_str()));
    }
    if same_actor || force {
        return Ok(());
    }
    if existing.is_claimed_at(now) {
        let other = existing.claimed_by.as_deref().unwrap_or("unknown");
        let until = crate::host::format_utc_timestamp(existing.claimed_until.unwrap_or(now));
        return Err(anyhow!(
            "{repo}#{issue} is already claimed by {other} until {until}; pass --force to override"
        ));
    }
    if existing.lane.is_some() || existing.waiting.as_deref() == Some("starting lane") {
        return Err(anyhow!(
            "{repo}#{issue} has an active {} lane; pass --force to override",
            existing.stage.as_str()
        ));
    }
    if existing.stage.is_in_flight() {
        return Err(anyhow!(
            "{repo}#{issue} is already in active Drover stage `{}`; pass --force to override",
            existing.stage.as_str()
        ));
    }
    if let Some(pr) = existing.pr_number.filter(|_| !existing.pr_draft) {
        return Err(anyhow!(
            "{repo}#{issue} already tracks open PR #{pr}; pass --force to override"
        ));
    }
    if let Some(pr) = open_ready_pr {
        return Err(anyhow!(
            "{repo}#{issue} already has open PR #{pr} on the host; pass --force to override"
        ));
    }
    Ok(())
}

fn ensure_entry_adoptable(entry: &QueueEntry, pr: &HostPr) -> Result<()> {
    if !pr.same_repo {
        return Err(anyhow!(
            "PR #{} is from a fork or unverified head repository and cannot be adopted",
            pr.number
        ));
    }
    if entry.stage.is_terminal() {
        return Err(anyhow!(
            "{}#{} is already {}",
            entry.repo,
            entry.issue,
            entry.stage.as_str()
        ));
    }
    if entry.workflow.spike.is_some() {
        return Err(anyhow!(
            "{}#{} is a spike issue and cannot adopt a PR",
            entry.repo,
            entry.issue
        ));
    }
    if let Some(lane) = entry.lane.as_deref() {
        return Err(anyhow!(
            "{}#{} has an active {} lane (`{lane}`); stop it before adopting PR #{}",
            entry.repo,
            entry.issue,
            entry.stage.as_str(),
            pr.number
        ));
    }
    if entry.waiting.as_deref() == Some("starting lane") {
        return Err(anyhow!(
            "{}#{} is starting a {} lane; wait before adopting PR #{}",
            entry.repo,
            entry.issue,
            entry.stage.as_str(),
            pr.number
        ));
    }
    Ok(())
}

fn apply_adopted_pr_to_entry(entry: &mut QueueEntry, pr: &HostPr, now: i64) -> Result<()> {
    ensure_entry_adoptable(entry, pr)?;
    let had_claim = entry.has_claim();
    entry.claimed_by = None;
    entry.claimed_until = None;
    let pr_changed = entry.pr_number != Some(pr.number);
    let head_changed = entry.head_sha.as_deref() != Some(pr.head_sha.as_str());
    if pr_changed || head_changed || had_claim {
        if pr_changed || head_changed {
            entry.last_verdict = None;
            entry.workflow.verify = None;
            entry.workflow.update_conflict = None;
            entry.workflow.notes.remove(LAST_FAILURE_NOTE);
            entry.workflow.notes.remove(LAST_FAILURE_HEAD_NOTE);
            if pr_changed {
                entry.round = 0;
                entry.failed_heads.clear();
            }
        }
        if !matches!(entry.stage, IssueStage::Parked | IssueStage::WaitingAsk) {
            entry.stage = IssueStage::Queued;
        }
    }
    entry.pr_number = Some(pr.number);
    entry.pr_url = Some(pr.url.clone());
    entry.pr_draft = pr.draft;
    entry.head_sha = Some(pr.head_sha.clone());
    entry.workflow.pr_head_branch = Some(pr.head_branch.clone());
    entry.workflow.impl_branch = None;
    entry.workflow.skip_auto_adopt = false;
    entry.workflow.declined_prs.retain(|&n| n != pr.number);
    entry.workflow.clear_impl_retry();
    let draft_wait = pr.draft.then(|| format!("PR #{} is draft", pr.number));
    if entry.stage != IssueStage::Parked && (pr_changed || head_changed || draft_wait.is_some() || had_claim) {
        entry.waiting = draft_wait;
    }
    entry.updated_at = now;
    Ok(())
}

fn sync_drive_wait_workflow(fresh: &mut WorkflowState, entry: &WorkflowState, reset_round: bool) -> bool {
    let mut changed = reset_round;
    if reset_round {
        fresh.clear_impl_retry();
    }
    if fresh.pr_head_branch != entry.pr_head_branch {
        fresh.pr_head_branch.clone_from(&entry.pr_head_branch);
        changed = true;
    }
    if fresh.verify.is_some() && entry.verify.is_none() {
        fresh.verify = None;
        changed = true;
    }
    if fresh.update_conflict.is_some() && entry.update_conflict.is_none() {
        fresh.update_conflict = None;
        changed = true;
    }
    for key in [LAST_FAILURE_NOTE, LAST_FAILURE_HEAD_NOTE] {
        if !entry.notes.contains_key(key) && fresh.notes.remove(key).is_some() {
            changed = true;
        }
    }
    if fresh.heavy_bypasses != entry.heavy_bypasses {
        fresh.heavy_bypasses = entry.heavy_bypasses;
        changed = true;
    }
    changed
}

fn validate_pr_adopt_resolution<'a>(
    ask: &AskRecord,
    resolved: &str,
    adopted_pr: Option<&'a HostPr>,
) -> Result<Option<&'a HostPr>> {
    if is_park_answer(resolved) || resolved.trim().eq_ignore_ascii_case(START_FRESH_PR_OPTION) {
        return Ok(None);
    }
    let pr_num = match_offered_adopt_pr(&ask.options, resolved).ok_or_else(|| {
        anyhow!(
            "answer `{resolved}` does not match any offered PR option on ask `{}`",
            ask.id
        )
    })?;
    let pr = adopted_pr.filter(|p| p.number == pr_num).ok_or_else(|| {
        anyhow!(
            "PR #{pr_num} on ask `{}` requires live host validation before adoption",
            ask.id
        )
    })?;
    if !pr.same_repo {
        return Err(anyhow!(
            "PR #{} is from a fork or unverified head repository and cannot be adopted",
            pr.number
        ));
    }
    Ok(Some(pr))
}

pub(crate) fn is_round_grant_answer(answer: &str, options: &[String]) -> bool {
    let a = answer.trim();
    if ROUND_GRANT_ANSWERS.iter().any(|g| a.eq_ignore_ascii_case(g)) {
        return true;
    }
    let offers_round = |o: &str| {
        let lower = o.to_ascii_lowercase();
        ROUND_GRANT_PHRASES.iter().any(|p| lower.contains(p))
    };
    options
        .iter()
        .any(|o| o.trim().eq_ignore_ascii_case(a) && offers_round(o))
}

fn is_retry_impl_answer(answer: &str) -> bool {
    answer.trim().eq_ignore_ascii_case(RETRY_IMPL_OPTION)
}

fn hash_token(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    let bytes = h.finalize();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn generate_token(name: &str, now: i64) -> String {
    let pid = std::process::id();
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let mut h = Sha256::new();
    h.update(format!("{name}:{now}:{pid}:{nanos}").as_bytes());
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let mut buf = [0u8; 32];
        if std::io::Read::read_exact(&mut f, &mut buf).is_ok() {
            h.update(buf);
        }
    }
    let bytes = h.finalize();
    let mut hex = String::with_capacity(64);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("drv_{hex}")
}

fn row_str<'a>(r: &'a rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<&'a str> {
    r.get_ref(idx)?
        .as_str()
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e)))
}

fn parse_event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRecord> {
    let issue_opt: Option<i64> = r.get(3)?;
    let data_raw = row_str(r, 6)?;
    let data = serde_json::from_str(data_raw).unwrap_or(Value::Null);
    Ok(EventRecord {
        seq: r.get(0)?,
        ts: r.get(1)?,
        repo: r.get(2)?,
        issue: issue_opt.and_then(|n| u64::try_from(n).ok()),
        kind: r.get(4)?,
        actor: r.get(5)?,
        data,
    })
}

fn agent_key(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentKeyInfo> {
    Ok(AgentKeyInfo {
        name: r.get(0)?,
        created_at: r.get(1)?,
        revoked_at: r.get(2)?,
        read_only: r.get(3)?,
    })
}

fn add_column_if_missing(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for name in names {
        if name? == column {
            return Ok(());
        }
    }
    conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
    Ok(())
}

fn parse_queue_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<QueueEntry> {
    let issue_i64: i64 = r.get(1)?;
    let stage_s = row_str(r, 3)?;
    let round_i64: i64 = r.get(4)?;
    let blocked_raw = row_str(r, 5)?;
    let pr_opt: Option<i64> = r.get(7)?;
    let pr_draft_i64: i64 = r.get(9)?;
    let failed_raw = row_str(r, 13)?;
    let workflow_raw = row_str(r, 17)?;
    Ok(QueueEntry {
        repo: r.get(0)?,
        issue: u64::try_from(issue_i64).unwrap_or(0),
        position: r.get(2)?,
        stage: IssueStage::parse(stage_s),
        round: u32::try_from(round_i64).unwrap_or(0),
        blocked_by: if blocked_raw == "[]" {
            Vec::new()
        } else {
            json_column(5, blocked_raw)?
        },
        lane: r.get(6)?,
        pr_number: pr_opt.and_then(|n| u64::try_from(n).ok()),
        pr_url: r.get(8)?,
        pr_draft: pr_draft_i64 != 0,
        issue_url: r.get(10)?,
        title: r.get(11)?,
        head_sha: r.get(12)?,
        failed_heads: if failed_raw == "[]" {
            Vec::new()
        } else {
            json_column(13, failed_raw)?
        },
        last_verdict: r.get(14)?,
        waiting: r.get(15)?,
        updated_at: r.get(16)?,
        workflow: if workflow_raw == "{}" {
            WorkflowState::default()
        } else {
            json_column(17, workflow_raw)?
        },
        claimed_by: r.get(18)?,
        claimed_until: r.get(19)?,
        batch: None,
        checks_alone: None,
        bundle: None,
    })
}

fn json_column<T: serde::de::DeserializeOwned>(idx: usize, raw: &str) -> rusqlite::Result<T> {
    serde_json::from_str(raw)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e)))
}

fn parse_ask_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AskRecord> {
    let issue_opt: Option<i64> = r.get(2)?;
    let opts_raw = row_str(r, 5)?;
    let images_raw = row_str(r, 11)?;
    Ok(AskRecord {
        id: r.get(0)?,
        repo: r.get(1)?,
        issue: issue_opt.and_then(|n| u64::try_from(n).ok()),
        kind: r.get(3)?,
        question: r.get(4)?,
        options: if opts_raw == "[]" {
            Vec::new()
        } else {
            serde_json::from_str(opts_raw).unwrap_or_default()
        },
        status: r.get(6)?,
        answer: r.get(7)?,
        answered_by: r.get(8)?,
        created_at: r.get(9)?,
        answered_at: r.get(10)?,
        images: if images_raw == "[]" {
            Vec::new()
        } else {
            serde_json::from_str(images_raw).unwrap_or_default()
        },
    })
}

impl Store {
    pub fn list_trusted_authors(&self, repo: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT author FROM trusted_authors WHERE repo = ?1 ORDER BY author ASC")?;
        let rows = stmt.query_map(params![repo], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn add_trusted_author(&self, repo: &str, author: &str, actor: &str) -> Result<bool> {
        let clean = author.trim();
        anyhow::ensure!(!clean.is_empty(), "author name cannot be empty");
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO trusted_authors (repo, author, added_by, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![repo, clean, actor, Self::now_ts()],
        )?;
        Ok(changed > 0)
    }

    pub fn remove_trusted_author(&self, repo: &str, author: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM trusted_authors WHERE repo = ?1 AND LOWER(author) = LOWER(?2)",
            params![repo, author.trim()],
        )?;
        Ok(changed > 0)
    }

    pub(crate) fn ci_edit_approval(&self, repo: &str, issue: u64, head_sha: &str) -> Result<Option<bool>> {
        let row = self
            .conn
            .query_row(
                "SELECT approved FROM ci_edit_approvals WHERE repo = ?1 AND issue = ?2 AND head_sha = ?3",
                params![repo, i64::try_from(issue)?, head_sha],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(row.map(|v| v != 0))
    }

    pub(crate) fn record_ci_edit_decision(
        &self,
        repo: &str,
        issue: u64,
        head_sha: &str,
        approved: bool,
        actor: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO ci_edit_approvals (repo, issue, head_sha, approved, decided_by, decided_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(repo, issue, head_sha) DO UPDATE
               SET approved = excluded.approved, decided_by = excluded.decided_by, decided_at = excluded.decided_at",
            params![
                repo,
                i64::try_from(issue)?,
                head_sha,
                i64::from(approved),
                actor,
                Self::now_ts()
            ],
        )?;
        Ok(())
    }

    pub(crate) fn has_open_ci_edit_ask(&self, repo: &str, issue: u64, head_sha: &str) -> Result<bool> {
        let short = crate::ratchet::invariants::short_digest(head_sha);
        let found: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM asks WHERE repo = ?1 AND issue = ?2 AND kind = ?3 AND status = 'open' AND question LIKE ?4 LIMIT 1",
                params![
                    repo,
                    i64::try_from(issue)?,
                    crate::ci_guard::CI_EDIT_ASK_KIND,
                    format!("%{short}%")
                ],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Store {
    pub(crate) fn lane_watch_backdate(&self, lane: &str, secs: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE lane_watch SET changed_at = changed_at - ?2, since = since - ?2 WHERE lane = ?1",
            params![lane, secs],
        )?;
        Ok(())
    }
}

#[cfg(test)]
impl Store {
    pub(crate) fn lane_watch_backdate_silence(&self, lane: &str, secs: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE lane_watch SET changed_at = changed_at - ?2 WHERE lane = ?1",
            params![lane, secs],
        )?;
        Ok(())
    }

    pub(crate) fn open_or_reuse_ask(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        question: &str,
        options: &[String],
        actor: &str,
    ) -> Result<AskRecord> {
        let (ask, _) =
            self.in_immediate_tx(|s| s.open_or_reuse_ask_in_tx(repo, issue, kind, question, options, &[], actor))?;
        Ok(ask)
    }

    pub(crate) fn shift_event_timestamps_for_test(&self, delta_secs: i64) -> Result<()> {
        self.conn
            .execute("UPDATE events SET ts = ts + ?1", params![delta_secs])?;
        Ok(())
    }

    pub(crate) fn reader(&self) -> Result<Option<Self>> {
        let Some(path) = self.path() else {
            return Ok(None);
        };
        Self::open_reader(&path).map(Some)
    }
}
