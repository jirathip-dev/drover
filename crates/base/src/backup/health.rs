use super::copies::{running, Replicator, Uses};
use super::status::{Database, Origin, Status};
use super::{config_path, log_name, origins, section, status_path};
use crate::config::Config;
use crate::schedule::now_ts;
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const NOT_STARTED: &str = "no stream has started with this database and bucket yet";

/// The Litestreams that replicate now: `One` and `Many` use Drover's settings or may use them, `Foreign` ones are not known to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Streams {
    None,
    Foreign(Vec<i32>),
    One(i32),
    Many(Vec<i32>),
}

/// Which Litestreams replicate on this host, judged by their settings file.
pub fn streams() -> Result<Streams> {
    Ok(sort(&running()?, &config_path()))
}

fn sort(all: &[Replicator], config: &Path) -> Streams {
    let using = |least: Uses| -> Vec<i32> {
        let enough = all.iter().filter(|r| r.uses(config) >= least);
        enough.map(|r| r.pid).collect()
    };
    if all.is_empty() {
        return Streams::None;
    }
    if using(Uses::Likely).is_empty() {
        return Streams::Foreign(using(Uses::No));
    }
    match using(Uses::Unknown).as_slice() {
        [one] => Streams::One(*one),
        many => Streams::Many(many.to_vec()),
    }
}

/// Each database by its logged name, with what is wrong with its uploads, if anything.
pub fn uploads(cfg: &Config) -> Result<Vec<(String, Option<String>)>> {
    let b = section(cfg)?;
    let origins = origins(cfg, b)?;
    let status = Status::load(&status_path(cfg))?.unwrap_or_default();
    let judge = |(db, origin): &(PathBuf, Origin)| {
        let why = match status.history(db, origin) {
            Some(seen) => problem(seen, written_at(db), now_ts(), b.max_lag_secs),
            None => written_at(db).map(|_| NOT_STARTED.into()),
        };
        (log_name(db), why)
    };
    Ok(origins.iter().map(judge).collect())
}

/// The databases whose sync errors have repeated for `max_lag_secs`, each with the time they began.
pub fn failing(cfg: &Config, now: i64) -> Result<Vec<(String, i64)>> {
    let Some(b) = cfg.backup.as_ref() else {
        return Ok(Vec::new());
    };
    let origins = origins(cfg, b)?;
    let status = Status::load(&status_path(cfg))?.unwrap_or_default();
    let failing = |(db, origin): &(PathBuf, Origin)| {
        let since = status.history(db, origin)?.failing(now, b.max_lag_secs)?.since;
        Some((log_name(db), since))
    };
    Ok(origins.iter().filter_map(failing).collect())
}

fn problem(seen: &Database, written: Option<i64>, now: i64, max_lag: u32) -> Option<String> {
    if let Some(streak) = seen.failing(now, max_lag) {
        let mins = now.saturating_sub(streak.since) / 60;
        return Some(format!(
            "{} sync errors in {mins} min, the last: {}",
            streak.count, streak.error
        ));
    }
    let limit = i64::from(max_lag);
    let written = written?;
    match seen.uploaded_at {
        Some(at) if written.saturating_sub(at) > limit => Some(format!(
            "the newest upload is {} s older than the newest write (limit {limit} s)",
            written.saturating_sub(at)
        )),
        None if now.saturating_sub(seen.first_started_at) > limit => Some("no upload has succeeded yet".into()),
        _ => None,
    }
}

fn written_at(db: &Path) -> Option<i64> {
    let secs = |p: &Path| {
        let written = std::fs::metadata(p).and_then(|m| m.modified()).ok()?;
        i64::try_from(written.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()
    };
    secs(&db.with_file_name(format!("{}-wal", log_name(db)))).max(secs(db))
}

#[cfg(test)]
mod tests;
