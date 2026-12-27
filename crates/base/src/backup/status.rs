use super::log_name;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::str::Chars;

const REPEATED: u32 = 3;
const ERROR_CHARS: usize = 300;
const MOST_LEFTOVERS: u32 = 1000;

/// What the stream saw of one kind of sync error since its last success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Streak {
    pub since: i64,
    pub count: u32,
    pub error: String,
}

/// The database file and the place in the bucket that a history belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// The path after all links.
    pub database: String,
    pub endpoint: String,
    pub bucket: String,
    pub folder: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Database {
    pub origin: Origin,
    /// When Litestream first started with this origin, in Unix seconds.
    pub first_started_at: i64,
    /// When an upload last succeeded or found nothing left to upload, in Unix seconds.
    pub uploaded_at: Option<i64>,
    /// Failures to read new writes out of the database.
    pub reading: Option<Streak>,
    /// Failures to send them to the bucket.
    pub uploading: Option<Streak>,
}

impl Database {
    /// The oldest run of errors that has repeated for `max_lag_secs`.
    #[must_use]
    pub fn failing(&self, now: i64, max_lag_secs: u32) -> Option<&Streak> {
        [&self.reading, &self.uploading]
            .into_iter()
            .flatten()
            .filter(|s| s.count >= REPEATED && now.saturating_sub(s.since) >= i64::from(max_lag_secs))
            .min_by_key(|s| s.since)
    }
}

/// What `drover backup stream` read from Litestream's log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// By file name, which is all that Litestream logs.
    pub databases: BTreeMap<String, Database>,
}

fn create_beside(path: &Path) -> Result<(File, PathBuf)> {
    for n in 0..MOST_LEFTOVERS {
        let next = path.with_file_name(format!(".{}.{}-{n}.tmp", log_name(path), std::process::id()));
        match File::create_new(&next) {
            Ok(file) => return Ok((file, next)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(anyhow!("every name for the unfinished file is taken"))
}

impl Status {
    /// The saved status, or `None` when no stream has saved one yet.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("reading {}", path.display()))
    }

    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_vec(self)?;
        let writing = || format!("writing {}", path.display());
        let (mut file, next) = create_beside(path).with_context(writing)?;
        let done = file.write_all(&text).and_then(|()| std::fs::rename(&next, path));
        if done.is_err() {
            drop(std::fs::remove_file(&next));
        }
        done.with_context(writing)
    }

    pub(crate) fn begin(&mut self, origins: &[(PathBuf, Origin)], now: i64) {
        let mut before = std::mem::take(&mut self.databases);
        for (db, origin) in origins {
            let name = log_name(db);
            let kept = before.remove(&name).filter(|d| d.origin == *origin);
            let database = kept.unwrap_or_else(|| Database {
                origin: origin.clone(),
                first_started_at: now,
                ..Database::default()
            });
            self.databases.insert(name, database);
        }
    }

    pub(crate) fn history(&self, db: &Path, origin: &Origin) -> Option<&Database> {
        self.databases.get(&log_name(db)).filter(|d| d.origin == *origin)
    }

    pub(crate) fn errors(&self) -> Vec<Option<&Streak>> {
        self.databases
            .values()
            .flat_map(|d| [d.reading.as_ref(), d.uploading.as_ref()])
            .collect()
    }

    pub(crate) fn note(&mut self, line: &str, now: i64) {
        let fields = fields(line);
        let field = |key: &str| fields.get(key).map(String::as_str);
        let (Some(msg), Some(db)) = (field("msg"), field("db")) else {
            return;
        };
        let name = Path::new(db).file_name().map_or(db.into(), |f| f.to_string_lossy());
        let entry = self.databases.entry(name.into_owned()).or_default();
        let error = field("error");
        let in_a_row = field("consecutive_errors").and_then(|n| n.parse().ok()).unwrap_or(1);
        match msg {
            "sync error" | "disk full while staging ltx file, replication paused until space is freed" => {
                extend(&mut entry.reading, error, in_a_row, now);
            }
            "monitor error" => extend(&mut entry.uploading, error, in_a_row, now),
            "sync recovered" => entry.reading = None,
            "db sync" if field("status") == Some("ok") => entry.reading = None,
            "replica sync recovered" => entry.uploading = None,
            "ltx file uploaded" => {
                entry.uploading = None;
                entry.uploaded_at = Some(now);
            }
            "replica sync"
                if entry.reading.is_none()
                    && field("txid.db").is_some()
                    && field("txid.db") == field("txid.replica") =>
            {
                entry.uploading = None;
                entry.uploaded_at = Some(now);
            }
            _ => {}
        }
    }
}

fn extend(streak: &mut Option<Streak>, error: Option<&str>, in_a_row: u32, now: i64) {
    let error = error.unwrap_or("no reason given").chars().take(ERROR_CHARS).collect();
    let (since, count) = streak.as_ref().map_or((now, 0), |s| (s.since, s.count));
    *streak = Some(Streak {
        since,
        count: count.saturating_add(1).max(in_a_row),
        error,
    });
}

pub(crate) fn fields(line: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut rest = line.trim();
    while let Some((key, after)) = rest.split_once('=') {
        let (value, left) = match after.strip_prefix('"') {
            Some(quoted) => unquote(quoted),
            None => after
                .split_once(' ')
                .map_or((after.to_string(), ""), |(v, left)| (v.to_string(), left)),
        };
        out.insert(key.trim().to_string(), value);
        rest = left;
    }
    out
}

fn unquote(quoted: &str) -> (String, &str) {
    let mut value = Vec::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => unescape(&mut chars, &mut value),
            _ => push(&mut value, c),
        }
    }
    (String::from_utf8_lossy(&value).into_owned(), chars.as_str())
}

fn unescape(chars: &mut Chars, value: &mut Vec<u8>) {
    let Some(kind) = chars.next() else {
        return;
    };
    let digits = match kind {
        'x' => 2,
        'u' => 4,
        'U' => 8,
        _ => {
            let plain = match kind {
                'a' => '\u{7}',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\u{b}',
                other => other,
            };
            return push(value, plain);
        }
    };
    let Some((hex, rest)) = chars.as_str().split_at_checked(digits) else {
        return push(value, kind);
    };
    let Ok(code) = u32::from_str_radix(hex, 16) else {
        return push(value, kind);
    };
    *chars = rest.chars();
    match u8::try_from(code) {
        Ok(byte) if kind == 'x' => value.push(byte),
        _ => push(value, char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)),
    }
}

fn push(value: &mut Vec<u8>, c: char) {
    value.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
}

#[cfg(test)]
mod tests;
