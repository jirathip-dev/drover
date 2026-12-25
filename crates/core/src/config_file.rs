use crate::config::{parse_without_values, Config};
use crate::lockfile::{self, LockGuard, Mode};
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use toml::{Spanned, Table, Value};

#[derive(Deserialize)]
struct Doc {
    #[serde(default)]
    repo: BTreeMap<String, Spanned<Entry>>,
}

#[derive(Deserialize)]
struct Entry {
    paused: Option<Spanned<bool>>,
}

pub(crate) fn real(path: &Path) -> Result<PathBuf> {
    path.canonicalize()
        .or_else(|_| std::path::absolute(path))
        .with_context(|| format!("resolving config {}", path.display()))
}

pub(crate) fn beside(path: &Path, suffix: &str) -> Result<PathBuf> {
    let path = real(path)?;
    let name = path.file_name().context("the config path names no file")?;
    Ok(path.with_file_name(format!(".{}.{suffix}", name.to_string_lossy())))
}

pub(crate) fn lock(path: &Path) -> Result<LockGuard> {
    lockfile::acquire(&beside(path, "lock")?, Mode::Exclusive)
}

pub(crate) fn write(path: &Path, body: &str) -> Result<()> {
    replace(path, body, None).map(|_| ())
}

fn replace(path: &Path, body: &str, seen: Option<&str>) -> Result<bool> {
    let (path, tmp) = (real(path)?, beside(path, "tmp")?);
    drop(fs::remove_file(&tmp));
    let done = write_new(&tmp, &path, body).and_then(|()| {
        if seen.is_some_and(|seen| read(&path).is_ok_and(|now| now != seen)) {
            return Ok(false);
        }
        fs::rename(&tmp, &path)?;
        Ok(true)
    });
    if !matches!(done, Ok(true)) {
        drop(fs::remove_file(&tmp));
    } else if let Some(dir) = path.parent() {
        drop(File::open(dir).and_then(|dir| dir.sync_all()));
    }
    done.with_context(|| format!("saving config {}", path.display()))
}

fn write_new(tmp: &Path, like: &Path, body: &str) -> Result<()> {
    let mode = fs::metadata(like).ok().map(|m| m.permissions());
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(mode) = &mode {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(mode.mode());
    }
    let mut file = options.open(tmp)?;
    if let Some(mode) = mode {
        file.set_permissions(mode)?;
    }
    file.write_all(body.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))
}

pub(crate) fn set_paused(path: &Path, repo: &str, paused: bool) -> Result<LockGuard> {
    let guard = lock(path)?;
    loop {
        let raw = read(path)?;
        let next = with_paused(&raw, repo, paused).with_context(|| format!("config {}", path.display()))?;
        if next == raw || replace(path, &next, Some(&raw))? {
            return Ok(guard);
        }
    }
}

fn with_paused(raw: &str, repo: &str, paused: bool) -> Result<String> {
    parse_without_values::<Config>(raw)?.checked()?;
    let doc: Doc = parse_without_values(raw)?;
    let entry = doc
        .repo
        .get(repo)
        .ok_or_else(|| anyhow!("the file has no repo `{repo}`"))?;
    let candidates = match &entry.get_ref().paused {
        Some(flag) => vec![splice(raw, flag.span(), &paused.to_string())],
        None if !paused => return Ok(raw.into()),
        None => insertions(raw, repo, entry.span()),
    };
    let mut want: Table = parse_without_values(raw)?;
    want.get_mut("repo")
        .and_then(|repos| repos.get_mut(repo))
        .and_then(Value::as_table_mut)
        .map(|table| table.insert("paused".into(), paused.into()));
    candidates
        .into_iter()
        .flatten()
        .find(|text| text.parse::<Table>().is_ok_and(|got| got == want))
        .ok_or_else(|| anyhow!("cannot set `paused` for repo `{repo}`; add a `[repo.{repo}]` table by hand"))
}

fn splice(raw: &str, at: Range<usize>, text: &str) -> Option<String> {
    Some(format!("{}{text}{}", raw.get(..at.start)?, raw.get(at.end..)?))
}

fn insertions(raw: &str, repo: &str, at: Range<usize>) -> Vec<Option<String>> {
    let table = raw.get(at.clone()).unwrap_or_default();
    let line = raw.get(..at.start).and_then(|s| s.rfind('\n')).map_or(0, |n| n + 1);
    let beside = if table.starts_with('{') {
        let inside = at.start + 1;
        splice(raw, inside..inside, " paused = true,")
    } else if table.starts_with('[') {
        match raw.get(at.end..).and_then(|s| s.find('\n')) {
            Some(n) => splice(raw, at.end + n + 1..at.end + n + 1, "paused = true\n"),
            None => Some(format!("{raw}\npaused = true\n")),
        }
    } else {
        let key = raw.get(line..at.end).unwrap_or_default();
        splice(raw, line..line, &format!("{key}.paused = true\n"))
    };
    let own = format!("{raw}\n[repo.{}]\npaused = true\n", Value::from(repo));
    vec![beside, Some(own)]
}

#[cfg(test)]
mod tests;
