use super::evict::{claim, Candidate, Eviction, Trash, Verdict, STUCK, UNVERIFIED};
use super::locks::MARKERS;
use super::targets::lookup;
use super::{disposable, merged, only_ignored, real_dir, Inventory, IDLE};
use crate::disk::usage::has_recent_mtime;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(super) const DEBUG: &str = "target/debug";

pub(super) fn spare(inventory: &Inventory) -> Vec<Candidate> {
    let candidate = |wt: &PathBuf| Candidate {
        base: wt.with_file_name("repo.git"),
        path: wt.clone(),
        kind: Eviction::Elsewhere,
    };
    let built = inventory.elsewhere.iter().filter(|wt| is_real(wt));
    built.map(candidate).collect()
}

fn is_real(wt: &Path) -> bool {
    let repo = wt.parent().is_some_and(real_dir);
    repo && ["", "target", DEBUG].iter().all(|dir| real_dir(&wt.join(dir)))
}

pub(super) fn unfit(candidate: &Candidate, inventory: &Inventory) -> Option<Verdict> {
    if !inventory.elsewhere.contains(&candidate.path) {
        return Some(Verdict::InUse);
    }
    inventory.hold(&candidate.base, &candidate.path).map(Verdict::Held)
}

pub(super) fn refusal(candidate: &Candidate, inventory: &Inventory, now: SystemTime) -> Option<Verdict> {
    unfit(candidate, inventory)
        .or_else(|| (!is_idle(&candidate.path, now)).then(|| Verdict::held(UNVERIFIED)))
        .or_else(|| merged::opened(&candidate.path).map(Verdict::held))
}

fn is_idle(wt: &Path, now: SystemTime) -> bool {
    let debug = wt.join(DEBUG);
    let same_volume = wt.symlink_metadata().is_ok_and(|volume| {
        debug
            .symlink_metadata()
            .is_ok_and(|meta| disposable(&meta, &volume, now))
    });
    is_real(wt)
        && same_volume
        && [&wt.join("target"), &debug]
            .into_iter()
            .all(|dir| matches!(holds_git(dir), Ok(false)))
        && has_recent_mtime(&debug, now, IDLE.as_secs()) == Some(false)
        && only_ignored(wt, &debug).is_some()
}

pub(super) fn discard(candidate: &Candidate, trash: &mut Trash) -> Verdict {
    let (wt, debug) = (&candidate.path, candidate.path.join(DEBUG));
    if let Some(why) = merged::opened(wt) {
        return Verdict::held(why);
    }
    let locks = match claim(wt, false) {
        Ok(locks) => locks,
        Err(why) => return Verdict::held(why),
    };
    let locked = locks.verify(&debug.join(".cargo-lock")).is_some();
    let (true, Ok(entries)) = (locked && is_idle(wt, SystemTime::now()), sorted(&debug)) else {
        return Verdict::held(UNVERIFIED);
    };
    for (path, keep) in entries {
        if keep || !is_real(wt) || !trash.take(&path) {
            trash.stayed.push(path);
        }
    }
    trash.keep_locked(locks);
    if trash.moved.is_empty() {
        Verdict::held(STUCK)
    } else {
        Verdict::Removed
    }
}

fn is_lock(path: &Path) -> bool {
    MARKERS.iter().any(|name| path.file_name() == Some(name.as_ref()))
}

fn sorted(debug: &Path) -> io::Result<Vec<(PathBuf, bool)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(debug)? {
        let path = entry?.path();
        if !is_lock(&path) {
            let keep = must_stay(&path)?;
            found.push((path, keep));
        }
    }
    found.sort();
    Ok(found)
}

pub(super) fn is_repository(dir: &Path) -> bool {
    let has = |name: &&str| dir.join(name).symlink_metadata().is_ok();
    has(&"objects") && ["HEAD", "refs", "config"].iter().any(has)
}

fn is_git_object(file: &Path) -> bool {
    let name = |path: &Path| Some(path.file_name()?.to_str()?.to_owned());
    let (Some(name), Some(dir)) = (name(file), file.parent().and_then(name)) else {
        return false;
    };
    let hex = |text: &str| text.bytes().all(|b| b.is_ascii_hexdigit());
    let loose = dir.len() == 2 && hex(&dir) && matches!(name.len(), 38 | 62) && hex(&name);
    loose || file.extension().is_some_and(|ext| ext == "pack")
}

fn holds_git(dir: &Path) -> io::Result<bool> {
    Ok(lookup(&dir.join(".git"))?.is_some() || is_repository(dir))
}

fn must_stay(path: &Path) -> io::Result<bool> {
    if !path.symlink_metadata()?.is_dir() {
        return Ok(is_git_object(path));
    }
    if holds_git(path)? {
        return Ok(true);
    }
    for entry in fs::read_dir(path)? {
        let path = entry?.path();
        if is_lock(&path) || path.ends_with(".fingerprint") || must_stay(&path)? {
            return Ok(true);
        }
    }
    Ok(false)
}
