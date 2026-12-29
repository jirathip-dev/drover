use super::report::{HousekeepReport, StopReason};
use super::{
    disposable, elsewhere, issue_number, merged, only_ignored, real_dir, registration, relative, Held, Inventory,
};
use crate::git;
use crate::shed::HeldWorktree;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const PREFIX: &str = ".drover-evicted-";
pub(super) const CARGO_DIRS: [&str; 5] = [".fingerprint", "incremental", "deps", "build", "examples"];
pub(super) const BUILDING: &str = "a Cargo build or an unreadable target directory";
pub(super) const STUCK: &str = "could not be moved aside";
pub(super) const UNVERIFIED: &str = "recent or unverified build output";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eviction {
    Budget,
    Job,
    Orphan(u64),
    Har(u64),
    Subagent,
    Output(PathBuf),
    Merged(Vec<PathBuf>),
    Elsewhere,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Removed,
    Held(String),
    InUse,
}

impl Verdict {
    pub(super) fn held(why: &str) -> Self {
        Self::Held(why.into())
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub base: PathBuf,
    pub path: PathBuf,
    pub kind: Eviction,
}

pub type Evict<'a> = dyn FnMut(&[Candidate], &mut Trash) -> Vec<Verdict> + 'a;

pub struct Trash {
    root: PathBuf,
    dir: Option<PathBuf>,
    taken: usize,
    pub(super) moved: Vec<PathBuf>,
    pub(super) stayed: Vec<PathBuf>,
    locks: Option<Held>,
}

impl Trash {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            dir: None,
            taken: 0,
            moved: Vec::new(),
            stayed: Vec::new(),
            locks: None,
        }
    }

    fn slot(&mut self) -> Option<PathBuf> {
        if self.dir.is_none() {
            self.dir = super::outputs::private_dir(&self.root, PREFIX);
        }
        self.taken += 1;
        Some(self.dir.as_ref()?.join(self.taken.to_string()))
    }

    pub(super) fn take(&mut self, path: &Path) -> bool {
        let done = self.slot().is_some_and(|slot| fs::rename(path, slot).is_ok());
        if done {
            self.moved.push(path.to_path_buf());
        }
        done
    }

    pub(super) fn keep_locked(&mut self, locks: Held) {
        self.locks = Some(locks);
    }

    pub(super) fn empty(&mut self) -> u64 {
        let Some(dir) = self.dir.take() else { return 0 };
        let held = crate::disk::usage::freeable_bytes(&dir);
        drop(fs::remove_dir_all(&dir));
        self.locks = None;
        held.saturating_sub(crate::disk::usage::freeable_bytes(&dir))
    }
}

impl Drop for Trash {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            drop(fs::remove_dir_all(dir));
        }
    }
}

pub fn sweep_leftovers(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let named = entry.file_name().to_str().is_some_and(|n| n.starts_with(PREFIX));
        if named && real_dir(&entry.path()) {
            drop(fs::remove_dir_all(entry.path()));
        }
    }
}

pub(super) fn har_sibling(wt: &Path) -> Option<PathBuf> {
    let har = crate::har::default_har_dir(wt);
    (crate::har::is_issue_worktree_dir(wt) && crate::har::is_verified_issue_har_dir(&har)).then_some(har)
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.flatten().map(|e| e.path()).filter(|p| real_dir(p)).collect()
}

pub(super) fn cargo_dirs(profile: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    CARGO_DIRS
        .iter()
        .map(|name| profile.join(name))
        .filter(|dir| real_dir(dir))
}

pub fn outputs(base: &Path, wt: &Path) -> Vec<(u64, Candidate)> {
    let target = wt.join("target");
    if !real_dir(&target) {
        return Vec::new();
    }
    let top = subdirs(&target);
    let nested: Vec<PathBuf> = top.iter().flat_map(|dir| subdirs(dir)).collect();
    top.into_iter()
        .chain(nested)
        .filter(|p| p.join(".cargo-lock").symlink_metadata().is_ok_and(|m| m.is_file()))
        .filter_map(|profile| {
            let newest = cargo_dirs(&profile)
                .map(|dir| crate::disk::usage::mtime_secs(&dir))
                .max()?;
            let candidate = Candidate {
                base: base.to_path_buf(),
                path: wt.to_path_buf(),
                kind: Eviction::Output(profile),
            };
            Some((newest, candidate))
        })
        .collect()
}

impl Candidate {
    pub(super) fn hold(&self, inventory: &Inventory, now: SystemTime) -> Option<Verdict> {
        let why = match &self.kind {
            Eviction::Elsewhere => return elsewhere::refusal(self, inventory, now),
            Eviction::Merged(_) => return merged::refusal(self, inventory, now),
            Eviction::Output(profile) => cargo_dirs(profile)
                .any(|dir| crate::disk::usage::has_recent_mtime(&dir, now, super::IDLE.as_secs()) != Some(false))
                .then(|| "recent build output".into())
                .or_else(|| inventory.output_hold(&self.base, &self.path)),
            _ => inventory.hold(&self.base, &self.path),
        };
        why.map(Verdict::Held)
    }

    pub(super) fn bytes(&self) -> u64 {
        if self.kind == Eviction::Elsewhere {
            return crate::disk::usage::dir_size_bytes(&self.path.join(elsewhere::DEBUG));
        }
        if let Eviction::Output(profile) = &self.kind {
            return cargo_dirs(profile)
                .map(|dir| crate::disk::usage::dir_size_bytes(&dir))
                .sum();
        }
        let har = har_sibling(&self.path).map_or(0, |har| crate::disk::usage::dir_size_bytes(&har));
        crate::disk::usage::dir_size_bytes(&self.path).saturating_add(har)
    }

    /// Move a candidate that belongs to no merged issue aside, under its Cargo locks.
    pub fn discard(&self, trash: &mut Trash) -> Verdict {
        self.discard_owned(false, trash)
    }

    pub(super) fn discard_owned(&self, merged: bool, trash: &mut Trash) -> Verdict {
        match &self.kind {
            Eviction::Har(_) if !crate::har::is_verified_issue_har_dir(&self.path) => {
                Verdict::held("unverified capture directory")
            }
            Eviction::Har(_) if trash.take(&self.path) => Verdict::Removed,
            Eviction::Har(_) => Verdict::held(STUCK),
            Eviction::Output(profile) => self.discard_output(profile, merged, trash),
            Eviction::Merged(profiles) => merged::discard(self, profiles, trash),
            Eviction::Elsewhere => elsewhere::discard(self, trash),
            Eviction::Budget | Eviction::Job | Eviction::Orphan(_) | Eviction::Subagent => {
                self.discard_checkout(merged, trash)
            }
        }
    }

    fn discard_checkout(&self, merged: bool, trash: &mut Trash) -> Verdict {
        let _locks = match claim(&self.path, merged) {
            Ok(locks) => locks,
            Err(why) => return Verdict::held(why),
        };
        let har = har_sibling(&self.path);
        let moved = trash.slot().filter(|slot| {
            let (from, to) = (self.path.to_string_lossy(), slot.to_string_lossy());
            git::ok(&self.base, &["worktree", "move", &from, &to])
        });
        let Some(slot) = moved else {
            return Verdict::held(STUCK);
        };
        drop(fs::remove_file(slot.join(".git")));
        crate::worktree::hold::prune_git_worktrees(&self.base);
        if let Some(har) = har {
            trash.take(&har);
        }
        Verdict::Removed
    }

    pub(super) fn idle_profile(&self, profile: &Path, locks: &Held, trash: &Trash, now: SystemTime) -> bool {
        locks.verify(&profile.join(".cargo-lock")).is_some()
            && profile.starts_with(&self.path)
            && profile.ancestors().take_while(|p| *p != self.path).all(real_dir)
            && trash.root.symlink_metadata().is_ok_and(|volume| {
                cargo_dirs(profile).all(|dir| {
                    dir.symlink_metadata().is_ok_and(|meta| disposable(&meta, &volume, now))
                        && crate::disk::usage::has_recent_mtime(&dir, now, super::IDLE.as_secs()) == Some(false)
                })
            })
    }

    fn discard_output(&self, profile: &Path, merged: bool, trash: &mut Trash) -> Verdict {
        if let Some(why) = registration(&self.base, &self.path) {
            return Verdict::Held(why);
        }
        let locks = match claim(&self.path, merged) {
            Ok(locks) => locks,
            Err(why) => return Verdict::held(why),
        };
        let safe =
            self.idle_profile(profile, &locks, trash, SystemTime::now()) && only_ignored(&self.path, profile).is_some();
        if !safe {
            return Verdict::held(UNVERIFIED);
        }
        let mut moved = 0_usize;
        for dir in cargo_dirs(profile) {
            if !trash.take(&dir) {
                break;
            }
            moved += 1;
        }
        if moved > 0 {
            Verdict::Removed
        } else {
            Verdict::held(STUCK)
        }
    }
}

pub(super) fn claim(wt: &Path, merged: bool) -> Result<Held, &'static str> {
    let locks = super::checkout_locks(wt).ok_or(BUILDING)?;
    if merged && !super::targets::idle(wt, SystemTime::now()) {
        return Err(UNVERIFIED);
    }
    Ok(locks)
}

pub struct Sweep<'a, 'e> {
    pub root: &'a Path,
    pub budget: u64,
    pub now: SystemTime,
    pub evict: &'a mut Evict<'e>,
    pub rep: &'a mut HousekeepReport,
}

impl Sweep<'_, '_> {
    pub fn hold(&mut self, path: &Path, why: String) {
        let target = relative(self.root, path);
        self.rep.held.push(HeldWorktree { target, why });
    }

    pub fn run(&mut self, mut queue: &[Candidate]) -> usize {
        let mut removed = 0;
        while !queue.is_empty() && self.rep.stop.is_none() {
            let mut trash = Trash::new(self.root);
            let verdicts = (self.evict)(queue, &mut trash);
            drop(trash);
            if verdicts.is_empty() {
                self.rep.stop = Some(StopReason::LockContention);
            }
            for (candidate, verdict) in queue.iter().zip(&verdicts) {
                removed += usize::from(*verdict == Verdict::Removed);
                self.record(candidate, verdict);
            }
            queue = queue.get(verdicts.len()..).unwrap_or_default();
        }
        removed
    }

    fn record(&mut self, candidate: &Candidate, verdict: &Verdict) {
        match (verdict, &candidate.kind) {
            (Verdict::Removed, Eviction::Output(profile)) => {
                self.rep.removed_build_output.push(relative(self.root, profile));
            }
            (_, Eviction::Output(_)) => {}
            (Verdict::Removed, Eviction::Budget | Eviction::Job) => {
                self.rep.removed_worktrees.push(candidate.path.display().to_string());
            }
            (Verdict::Removed, _) => self.rep.removed_worktrees.push(relative(self.root, &candidate.path)),
            (Verdict::InUse, _) => self.rep.in_use += 1,
            (Verdict::Held(why), _) => self.hold(&candidate.path, why.clone()),
        }
    }

    pub fn trim(&mut self, mut found: Vec<(u64, Candidate)>, inventory: &Inventory) {
        found.sort_by_key(|(age, _)| *age);
        let mut queue = found.into_iter().map(|(_, candidate)| candidate);
        while self.rep.stop.is_none() && self.budget > 0 && self.rep.bytes_after > self.budget {
            let excess = self.rep.bytes_after - self.budget;
            let mut planned = 0_u64;
            let mut batch = Vec::new();
            while planned < excess {
                let Some(candidate) = queue.next() else { break };
                match candidate.hold(inventory, self.now) {
                    None => {
                        planned = planned.saturating_add(candidate.bytes());
                        batch.push(candidate);
                    }
                    Some(Verdict::Held(why)) if !matches!(candidate.kind, Eviction::Output(_)) => {
                        self.hold(&candidate.path, why);
                    }
                    Some(_) => {}
                }
            }
            if batch.is_empty() {
                return;
            }
            batch.sort_by_key(|candidate| candidate.kind != Eviction::Job);
            if self.run(&batch) > 0 {
                self.rep.bytes_after = crate::disk::usage::dir_size_bytes(self.root);
            }
        }
    }
}

pub fn kind_of(name: &str) -> Option<Eviction> {
    if name.starts_with("job-") {
        return Some(Eviction::Job);
    }
    issue_number(name).map(|_| Eviction::Budget)
}
