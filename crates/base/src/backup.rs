#![allow(
    clippy::print_stderr,
    reason = "the backup stream reports what it does to stderr, which its service keeps in backup.log"
)]

pub mod copies;
pub mod health;
pub mod status;
pub mod stream;

use crate::config::{expand_tilde, home_dir, BackupConfig, Config};
use crate::lockfile::{try_acquire, LockGuard};
use anyhow::{anyhow, Context, Result};
use status::Origin;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const MOST_LINKS: usize = 40;

/// The settings file that `drover backup stream` gives to Litestream.
#[must_use]
pub fn config_path() -> PathBuf {
    home_dir().join(".config/drover/backup/litestream.yml")
}

pub(crate) fn status_path(cfg: &Config) -> PathBuf {
    cfg.state_db.with_file_name("backup-status.json")
}

pub(crate) fn databases(cfg: &Config, backup: &BackupConfig) -> Result<Vec<PathBuf>> {
    one_place(&config_path())?;
    let extra = backup.extra_dbs.iter().map(|p| expand_tilde(p));
    let mut dbs = Vec::new();
    for db in std::iter::once(cfg.state_db.clone()).chain(extra) {
        plain(&db)?;
        dbs.push(one_place(&db)?);
    }
    keep_own_files_apart(cfg, backup, &dbs)?;
    keep_databases_apart(&dbs)?;
    Ok(dbs)
}

fn keep_own_files_apart(cfg: &Config, backup: &BackupConfig, dbs: &[PathBuf]) -> Result<()> {
    let (status, config) = (status_path(cfg), config_path());
    let own_files = [status, config.with_extension("lock"), config];
    for db in dbs {
        if let Some(own) = same_among(&own_files, db)? {
            return Err(anyhow!(
                "[backup] cannot stream {}: the stream keeps its own data in {}; rename the database",
                db.display(),
                own.display()
            ));
        }
    }
    for (setting, key) in [
        ("access_key_file", &backup.access_key_file),
        ("secret_key_file", &backup.secret_key_file),
        ("ssec_key_file", &backup.ssec_key_file),
    ] {
        let key = expand_tilde(key);
        if let Some(own) = same_among(&own_files, &key)? {
            return Err(anyhow!(
                "[backup] cannot use `{setting}` {}: the stream would overwrite it with its own data in {}; move the key",
                key.display(),
                own.display()
            ));
        }
    }
    Ok(())
}

fn keep_databases_apart(dbs: &[PathBuf]) -> Result<()> {
    let (mut names, mut folders) = (BTreeMap::new(), BTreeMap::new());
    for (i, db) in dbs.iter().enumerate() {
        if let Some(first) = same_among(dbs.iter().take(i), db)? {
            return Err(anyhow!(
                "[backup] cannot stream both {} and {}: they are the same database; remove one from `extra_dbs`",
                first.display(),
                db.display()
            ));
        }
        if let Some(first) = names.insert(log_name(db), db) {
            return Err(clash(first, db, "file name, which is all that Litestream logs"));
        }
        if let Some(first) = folders.insert(folder(i, db), db) {
            return Err(clash(first, db, "folder in the bucket"));
        }
    }
    Ok(())
}

pub(crate) fn origins(cfg: &Config, backup: &BackupConfig) -> Result<Vec<(PathBuf, Origin)>> {
    let origin = |(i, db): (usize, PathBuf)| {
        let origin = Origin {
            database: real(&db)?.to_string_lossy().into_owned(),
            endpoint: backup.endpoint.clone(),
            bucket: backup.bucket.clone(),
            folder: folder(i, &db),
        };
        Ok((db, origin))
    };
    databases(cfg, backup)?.into_iter().enumerate().map(origin).collect()
}

fn plain(db: &Path) -> Result<&str> {
    db.to_str()
        .filter(|text| !text.contains(char::is_control))
        .ok_or_else(|| {
            let shown = db.to_string_lossy();
            anyhow!(
                "[backup] cannot stream {}: its path has characters that are not plain text",
                shown.escape_debug()
            )
        })
}

fn same_among<'a>(files: impl IntoIterator<Item = &'a PathBuf>, file: &Path) -> Result<Option<&'a PathBuf>> {
    for other in files {
        if same_file(other, file)? {
            return Ok(Some(other));
        }
    }
    Ok(None)
}

fn id(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

fn cleaned(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        if part == Component::ParentDir {
            out.pop();
        } else {
            out.push(part);
        }
    }
    out
}

fn one_place(path: &Path) -> Result<PathBuf> {
    let read_by_litestream = cleaned(&std::path::absolute(path)?);
    let (opened, read) = (real(path)?, real(&read_by_litestream)?);
    if opened == read {
        return Ok(read_by_litestream);
    }
    Err(anyhow!(
        "[backup] cannot stream with {}: it has a `..` after a symbolic link, so it is {}, but Litestream would use {}; write the path without `..`",
        path.display(),
        opened.display(),
        read.display()
    ))
}

fn same_file(a: &Path, b: &Path) -> Result<bool> {
    if let (Some(a), Some(b)) = (id(a), id(b)) {
        return Ok(a == b);
    }
    let (a, b) = (real(a)?, real(b)?);
    Ok(a.parent() == b.parent() && log_name(&a).eq_ignore_ascii_case(&log_name(&b)))
}

fn real(path: &Path) -> Result<PathBuf> {
    let (mut reached, mut rest) = (PathBuf::new(), std::path::absolute(path)?);
    for _ in 0..=MOST_LINKS {
        match next_link(&mut reached, &rest) {
            Some(target) => rest = target,
            None => return Ok(canonical(&reached)),
        }
    }
    Err(anyhow!(
        "[backup] cannot use {}: it leads through more than {MOST_LINKS} symbolic links; correct the link",
        path.display()
    ))
}

fn next_link(reached: &mut PathBuf, rest: &Path) -> Option<PathBuf> {
    let mut parts = rest.components();
    while let Some(part) = parts.next() {
        if part == Component::ParentDir {
            reached.pop();
            continue;
        }
        reached.push(part);
        if let Ok(target) = std::fs::read_link(&reached) {
            reached.pop();
            return Some(target.join(parts.as_path()));
        }
    }
    None
}

fn canonical(path: &Path) -> PathBuf {
    let found = path.ancestors().find_map(|dir| {
        let found = std::fs::canonicalize(dir).ok()?;
        let missing = path.strip_prefix(dir).ok()?;
        Some(found.components().chain(missing.components()).collect())
    });
    found.unwrap_or_else(|| path.to_path_buf())
}

fn clash(first: &Path, second: &Path, same: &str) -> anyhow::Error {
    anyhow!(
        "[backup] cannot stream both {} and {}: they have the same {same}; rename one or remove it from `extra_dbs`",
        first.display(),
        second.display()
    )
}

pub(crate) fn log_name(db: &Path) -> String {
    db.file_name()
        .map_or_else(String::new, |f| f.to_string_lossy().into_owned())
}

fn folder(position: usize, db: &Path) -> String {
    let name = match db.file_stem().and_then(|s| s.to_str()) {
        _ if position == 0 => "drover",
        Some(stem) => stem,
        None => "extra",
    };
    format!("{name}-stream")
}

pub(crate) fn section(cfg: &Config) -> Result<&BackupConfig> {
    cfg.backup
        .as_ref()
        .ok_or_else(|| anyhow!("no [backup] section configured in drover.toml"))
}

/// Fails when the configured databases and key files cannot be used together, whatever runs now.
pub fn check_databases(cfg: &Config) -> Result<()> {
    databases(cfg, section(cfg)?).map(drop)
}

/// Write the Litestream settings for `drover.db` and `extra_dbs`, unless a running stream holds them.
pub fn install(cfg: &Config) -> Result<PathBuf> {
    let path = config_path();
    let settings = settings(cfg)?;
    let _no_stream = lock(&path)?;
    write_settings(&path, &settings)?;
    Ok(path)
}

pub(crate) fn lock(config: &Path) -> Result<LockGuard> {
    try_acquire(&config.with_extension("lock"))?.ok_or_else(|| {
        anyhow!(
            "a `drover backup stream` already runs with {}; stop it first (each start writes these settings again)",
            config.display()
        )
    })
}

pub(crate) fn write_settings(path: &Path, settings: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, settings).with_context(|| format!("writing {}", path.display()))
}

pub(crate) fn settings(cfg: &Config) -> Result<String> {
    let b = section(cfg)?;
    let mut yml = String::from(
        "# Generated by `drover backup install`; `drover backup stream` injects R2 + SSE-C keys via env only.\n\
         # Drover reads the uploads from the debug lines and keeps those out of its own log.\n\
         logging:\n  level: debug\ndbs:\n",
    );
    for (i, db) in databases(cfg, b)?.iter().enumerate() {
        yml.push_str(&format!(
            "  - path: {}\n    truncate-page-n: 25450\n    replica:\n      type: s3\n      bucket: {}\n      path: {}\n      endpoint: {}\n      region: auto\n      force-path-style: true\n      sync-interval: {}\n      sse-customer-algorithm: AES256\n      sse-customer-key: ${{DROVER_BACKUP_SSE_C_KEY}}\n",
            quoted(plain(db)?),
            quoted(&b.bucket),
            quoted(&folder(i, db)),
            quoted(&b.endpoint),
            quoted(&b.sync_interval),
        ));
    }
    Ok(yml)
}

fn quoted(value: &str) -> String {
    let mut out = String::from('"');
    for c in value.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            ' '..='~' if c != '$' => out.push(c),
            _ => out.push_str(&format!("\\U{:08X}", u32::from(c))),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests;
