use super::evict::{cargo_dirs, claim, Candidate, Eviction, Trash, Verdict, CARGO_DIRS, UNVERIFIED};
use super::targets::{idle, lookup};
use super::{activity, elsewhere, issue_number, only_ignored, real_dir, relative, scratch, Inventory, Live};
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

/// Build output removed for one issue, or for a scheduled job without one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    pub repo: String,
    pub issue: Option<u64>,
    /// Relative paths to the emptied Cargo profiles, or to single entries of a profile that was only partly emptied.
    pub removed: Vec<String>,
    /// Relative paths to the entries of a partly emptied profile that are still there.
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

/// What a pass may clear: the output of merged issues and the scratch folders of ended ones, or what an open issue can make again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    Merged,
    Spare,
}

/// Clear the build output of merged issues and the scratch folders of ended issues that nothing uses, and then the debug output of checkouts whose check runs on another machine and the build output in idle scratch folders, largest first, one folder at a time while `wanted`. `evict` checks a folder again and moves it aside; the files are deleted after it returns.
pub fn reclaim<L: Into<Live>>(
    cfg: &Config,
    store: StoreAccess<'_>,
    lanes: impl FnOnce() -> Option<L>,
    mut wanted: impl FnMut(Room) -> bool,
    mut evict: impl FnMut(&Candidate, &mut Trash) -> Result<Option<Verdict>>,
    mut record: impl FnMut(&Cleared) -> Result<()>,
) -> Result<Vec<Cleared>> {
    let root = &cfg.work_dir;
    let mut cleared = Vec::new();
    let known = Inventory::load(cfg, store, Live::default())?;
    let none_merged = candidates(root, &known).is_empty() && scratch::finished(root, &known).is_empty();
    if none_merged && !wanted(Room::Spare) {
        return Ok(cleared);
    }
    let Some(paths) = lanes() else { return Ok(cleared) };
    let inventory = Inventory::load(cfg, store, paths)?;
    for room in [Room::Merged, Room::Spare] {
        if room == Room::Spare && !wanted(room) {
            break;
        }
        let found = match room {
            Room::Merged => [candidates(root, &inventory), scratch::finished(root, &inventory)].concat(),
            Room::Spare => spare(root, &inventory),
        };
        for candidate in found {
            if !wanted(room) {
                break;
            }
            if candidate.hold(&inventory, SystemTime::now()).is_some() {
                continue;
            }
            let mut trash = Trash::new(root);
            match evict(&candidate, &mut trash)? {
                None => return Ok(cleared),
                Some(Verdict::Removed) => {}
                Some(_) => continue,
            }
            if let Some(done) = finish(root, &candidate, &mut trash) {
                record(&done)?;
                cleared.push(done);
            }
        }
    }
    Ok(cleared)
}

fn spare(root: &Path, inventory: &Inventory) -> Vec<Candidate> {
    let mut found: Vec<_> = elsewhere::spare(inventory)
        .into_iter()
        .chain(scratch::spare(root, inventory))
        .map(|candidate| (candidate.bytes(), candidate))
        .collect();
    found.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.path.cmp(&y.path)));
    found.into_iter().map(|(_, candidate)| candidate).collect()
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

pub(super) fn refusal(candidate: &Candidate, inventory: &Inventory, now: SystemTime) -> Option<Verdict> {
    let hold = inventory.merged_hold(&candidate.base, &candidate.path);
    let hold = hold.or_else(|| busy_at(&candidate.path, now).map(Into::into));
    hold.map(Verdict::Held)
}

pub(super) fn busy(wt: &Path) -> Option<&'static str> {
    busy_at(wt, SystemTime::now())
}

fn busy_at(wt: &Path, now: SystemTime) -> Option<&'static str> {
    if !idle(wt, now) {
        return Some(UNVERIFIED);
    }
    opened(wt)
}

pub(super) fn opened(wt: &Path) -> Option<&'static str> {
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
    let (mut removed, mut kept) = (Vec::new(), Vec::new());
    let profiles = if let Eviction::Merged(profiles) = &candidate.kind {
        profiles.as_slice()
    } else {
        if trash.stayed.is_empty() && candidate.kind == Eviction::Elsewhere {
            removed.push(relative(root, &candidate.path.join(elsewhere::DEBUG)));
        } else {
            removed.extend(trash.moved.iter().map(|path| relative(root, path)));
            kept.extend(trash.stayed.iter().map(|path| relative(root, path)));
        }
        &[]
    };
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
    let bytes = trash.empty();
    if bytes == 0 && matches!(candidate.kind, Eviction::Scratch(_)) {
        return None;
    }
    let issue = scratch::issue_of(&candidate.path);
    Some(Cleared {
        repo: candidate.base.parent()?.file_name()?.to_str()?.to_owned(),
        issue: issue.or_else(|| issue_number(candidate.path.file_name()?.to_str()?)),
        removed,
        kept,
        bytes,
    })
}

#[cfg(all(test, unix))]
mod tests;
