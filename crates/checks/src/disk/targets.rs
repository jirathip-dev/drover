use super::IDLE;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(super) fn lookup(path: &Path) -> io::Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        found => found.map(Some),
    }
}

pub(super) fn targets(wt: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut stack = vec![wt.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = entry.file_name();
            if name == "target" && kind.is_symlink() {
                return Err(ErrorKind::InvalidData.into());
            }
            if !kind.is_dir() || name == ".git" {
                continue;
            }
            if name == "target" {
                found.push(entry.path());
            } else {
                stack.push(entry.path());
            }
        }
    }
    Ok(found)
}

pub(super) fn idle(wt: &Path, now: SystemTime) -> bool {
    targets(wt)
        .and_then(|dirs| unchanged(dirs, now))
        .is_ok_and(|unchanged| unchanged)
}

fn unchanged(mut stack: Vec<PathBuf>, now: SystemTime) -> io::Result<bool> {
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let meta = path.symlink_metadata()?;
            let profile = meta.is_dir() && lookup(&path.join(".cargo-lock"))?.is_some();
            let old = now.duration_since(meta.modified()?).is_ok_and(|age| age > IDLE);
            if !old && !profile {
                return Ok(false);
            }
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(true)
}
