use super::evict::{cargo_dirs, claim, Candidate, Eviction, Trash, Verdict, CARGO_DIRS, UNVERIFIED};
use super::targets::{idle, lookup};
use super::{activity, issue_number, only_ignored, real_dir, relative, Inventory};
use crate::config::Config;
use crate::db::StoreAccess;
use anyhow::Result;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const KEEP: [&str; 3] = ["gatekeeper", "nextest", "tmp"];
const DEPTH: u8 = 3;
const IN_USE: &str = "a process uses it, or the processes could not be read";

/// Build output removed from the folder of one merged issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    pub repo: String,
    pub issue: u64,
    /// Relative paths to the emptied Cargo profiles, or to single directories of a profile that was only partly emptied.
    pub removed: Vec<String>,
    /// Relative paths to the directories that could not be moved and are still there.
    pub kept: Vec<String>,
    pub bytes: u64,
}

impl Cleared {
    pub fn event(&self) -> serde_json::Value {
        serde_json::json!({"removed": self.removed, "kept": self.kept, "bytes": self.bytes})
    }
}

pub(super) fn profiles(target: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    find_profiles(target, DEPTH, false, &mut found)?;
    found.sort();
    Ok(found)
}

fn find_profiles(dir: &Path, depth: u8, in_profile: bool, found: &mut Vec<PathBuf>) -> io::Result<()> {
    let Some(next) = depth.checked_sub(1) else {
        return Ok(());
    };
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let output = in_profile && CARGO_DIRS.iter().any(|output| name == *output);
        let report = KEEP.iter().any(|keep| name == *keep);
        let top = depth == DEPTH && !in_profile;
        if output || !entry.file_type()?.is_dir() || report && top {
            continue;
        }
        let sub = entry.path();
        let locked = match lookup(&sub.join(".cargo-lock"))? {
            Some(meta) if !meta.is_file() => return Err(ErrorKind::InvalidData.into()),
            meta => meta.is_some(),
        };
        if report && !locked {
            continue;
        }
        find_profiles(&sub, if locked { DEPTH } else { next }, locked, found)?;
        if locked {
            found.push(sub);
        }
    }
    Ok(())
}

/// Clear the build output of merged issues whose folders nothing uses, one folder at a time while `wanted`. `evict` checks a folder again and moves its output aside; the files are deleted after it returns.
pub fn reclaim(
    cfg: &Config,
    store: StoreAccess<'_>,
    lanes: impl FnOnce() -> Option<Vec<PathBuf>>,
    mut wanted: impl FnMut() -> bool,
    mut evict: impl FnMut(&Candidate, &mut Trash) -> Result<Option<Verdict>>,
    mut record: impl FnMut(&Cleared) -> Result<()>,
) -> Result<Vec<Cleared>> {
    let mut cleared = Vec::new();
    let root = &cfg.work_dir;
    if candidates(root, &Inventory::load(cfg, store, Vec::new())?).is_empty() {
        return Ok(cleared);
    }
    let Some(paths) = lanes() else { return Ok(cleared) };
    let inventory = Inventory::load(cfg, store, paths)?;
    for candidate in candidates(root, &inventory) {
        if !wanted() {
            break;
        }
        if !ready(&candidate, &inventory, SystemTime::now()) {
            continue;
        }
        let mut trash = Trash::new(root);
        match evict(&candidate, &mut trash)? {
            None => break,
            Some(Verdict::Removed) => {}
            Some(_) => continue,
        }
        if let Some(done) = finish(root, &candidate, &mut trash) {
            record(&done)?;
            cleared.push(done);
        }
    }
    Ok(cleared)
}

fn candidates(root: &Path, inventory: &Inventory) -> Vec<Candidate> {
    if !real_dir(root) {
        return Vec::new();
    }
    let mut found = Vec::new();
    for owner in inventory.merged.keys() {
        let (Some(dir), Some(name)) = (owner.parent(), owner.file_name().and_then(|n| n.to_str())) else {
            continue;
        };
        if dir.parent() != Some(root) || !real_dir(dir) {
            continue;
        }
        for name in [name.to_owned(), format!("{name}-ratchet-base")] {
            let path = dir.join(&name);
            let target = path.join("target");
            if !real_dir(&path) || !real_dir(&target) || inventory.in_use(&path, &name) {
                continue;
            }
            let Ok(profiles) = profiles(&target) else { continue };
            if profiles.iter().any(|profile| cargo_dirs(profile).next().is_some()) {
                found.push(Candidate {
                    base: dir.join("repo.git"),
                    path,
                    kind: Eviction::Merged(profiles),
                });
            }
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

fn ready(candidate: &Candidate, inventory: &Inventory, now: SystemTime) -> bool {
    inventory.merged_hold(&candidate.base, &candidate.path).is_none()
        && idle(&candidate.path, now)
        && activity::in_use(&candidate.path) == Some(false)
}

pub(super) fn busy(wt: &Path) -> Option<&'static str> {
    if !idle(wt, SystemTime::now()) {
        return Some(UNVERIFIED);
    }
    (activity::in_use(wt) != Some(false)).then_some(IN_USE)
}

pub(super) fn discard(candidate: &Candidate, known: &[PathBuf], trash: &mut Trash) -> Verdict {
    let locks = match claim(&candidate.path, true) {
        Ok(locks) => locks,
        Err(why) => return Verdict::held(why),
    };
    let now = SystemTime::now();
    let safe = known.iter().all(|profile| {
        candidate.idle_profile(profile, &locks, trash, now) && only_ignored(&candidate.path, profile).is_some()
    });
    let unchanged = || profiles(&candidate.path.join("target")).is_ok_and(|found| found == known);
    if !safe || !unchanged() {
        return Verdict::held(UNVERIFIED);
    }
    let moved = known
        .iter()
        .flat_map(|profile| cargo_dirs(profile))
        .filter(|dir| trash.take(dir))
        .count();
    trash.keep_locked(locks);
    if moved > 0 {
        Verdict::Removed
    } else {
        Verdict::held(super::evict::STUCK)
    }
}

fn finish(root: &Path, candidate: &Candidate, trash: &mut Trash) -> Option<Cleared> {
    let Eviction::Merged(profiles) = &candidate.kind else {
        return None;
    };
    let (mut removed, mut kept) = (Vec::new(), Vec::new());
    for profile in profiles {
        let gone = trash.moved.iter().filter(|dir| dir.parent() == Some(profile));
        let left: Vec<PathBuf> = cargo_dirs(profile).collect();
        if left.is_empty() {
            removed.extend(gone.take(1).map(|_| relative(root, profile)));
        } else {
            removed.extend(gone.map(|dir| relative(root, dir)));
            kept.extend(left.iter().map(|dir| relative(root, dir)));
        }
    }
    Some(Cleared {
        repo: candidate.path.parent()?.file_name()?.to_str()?.to_owned(),
        issue: issue_number(candidate.path.file_name()?.to_str()?)?,
        removed,
        kept,
        bytes: trash.empty(),
    })
}

#[cfg(all(test, unix))]
mod tests;
