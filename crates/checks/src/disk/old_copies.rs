use super::evict::Trash;
use super::usage::has_recent_mtime;
use super::{activity, checkout_locks, disposable, only_ignored, real_dir, registration, relative, IDLE};
use crate::worktree::hold::{is_live_cwd, worktree_hold};
use std::collections::BTreeMap;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

mod contents;
mod locked;
mod owners;
mod sources;
mod spent;

/// Old copies of programs and libraries removed from the build folder of one issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldCopies {
    pub copies: usize,
    /// Relative paths to the Cargo profiles that held the copies.
    pub profiles: Vec<String>,
    pub bytes: u64,
}

impl OldCopies {
    pub fn event(&self) -> serde_json::Value {
        serde_json::json!({"old_copies": self.copies, "removed": self.profiles, "bytes": self.bytes})
    }
}

fn idle(path: &Path, volume: &Metadata, now: SystemTime) -> bool {
    path.symlink_metadata().is_ok_and(|meta| {
        disposable(&meta, volume, now)
            && (meta.is_file() || meta.is_dir() && has_recent_mtime(path, now, IDLE.as_secs()) == Some(false))
    })
}

fn take(copy: &[PathBuf], volume: &Metadata, now: SystemTime, trash: &mut Trash) -> bool {
    let Some((first, rest)) = copy.split_first() else {
        return false;
    };
    if !copy.iter().all(|path| idle(path, volume, now)) || !trash.take(first) {
        return false;
    }
    for path in rest {
        trash.take(path);
    }
    true
}

/// Remove the copies in an issue's build folder that Cargo cannot use again, unless something uses the folder. The paths of live lanes are read only when there is something to remove.
pub fn clear(
    root: &Path,
    wt: &Path,
    lanes: impl FnOnce() -> Option<Vec<PathBuf>>,
    now: SystemTime,
) -> Option<OldCopies> {
    let target = wt.join("target");
    let inside = target.ancestors().take_while(|dir| *dir != root).all(real_dir);
    if !wt.starts_with(root) || !inside || spent::copies(wt, &target).ok()?.is_empty() {
        return None;
    }
    let bare = wt.with_file_name("repo.git");
    if is_live_cwd(&lanes()?, wt)
        || registration(&bare, wt).is_some()
        || worktree_hold(wt, None).is_some()
        || activity::in_use(wt) != Some(false)
    {
        return None;
    }
    let locks = checkout_locks(wt)?;
    only_ignored(wt, &target)?;
    let volume = root.symlink_metadata().ok()?;
    let mut by_profile: BTreeMap<PathBuf, Vec<Vec<PathBuf>>> = BTreeMap::new();
    for copy in spent::copies(wt, &target).ok()? {
        by_profile.entry(copy.profile).or_default().push(copy.paths);
    }
    let mut trash = Trash::new(root);
    let mut done = OldCopies {
        copies: 0,
        profiles: Vec::new(),
        bytes: 0,
    };
    for (profile, copies) in by_profile {
        if locks.verify(&profile.join(".cargo-lock")).is_none() {
            continue;
        }
        let taken = copies
            .iter()
            .filter(|copy| take(copy, &volume, now, &mut trash))
            .count();
        if taken > 0 {
            done.copies += taken;
            done.profiles.push(relative(root, &profile));
        }
    }
    trash.keep_locked(locks);
    done.bytes = trash.empty();
    (done.copies > 0).then_some(done)
}

#[cfg(all(test, unix))]
mod tests;
