use super::elsewhere::is_repository;
use super::evict::{Candidate, Eviction, Sweep, Trash, Verdict, BUILDING, STUCK, UNVERIFIED};
use super::locks::{all_locks, MARKERS};
use super::targets::lookup;
use super::usage::{dir_size_bytes, has_recent_mtime, mtime_secs};
use super::{issue_number, merged, real_dir, relative, Inventory, IDLE};
use crate::shed::start::SCRATCH_ENV as ENV;
use crate::shed::SpawnSpec;
use crate::worktree::hold::{is_live_cwd, prune_git_worktrees};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use work::{is_tracked, Search};

mod work;

const PREFIX: &str = "scratch-";
const TAG: &str = "CACHEDIR.TAG";
const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
const NAMED: usize = 5;
const PROMPT: &str = "

## Extra checkouts and build output
`$DROVER_SCRATCH` is the folder for every extra checkout and all build output outside your worktree. Never put these in `~/.cache`, `/tmp` or another folder: Drover cannot count or remove them there, and a full disk stops every lane. Reuse one target folder for all of these builds (for Cargo: `CARGO_TARGET_DIR=\"$DROVER_SCRATCH/target\"`), not a new one for each check or checkout, and keep checkouts out of it. Builds in your own worktree keep their usual folder. Drover deletes build output in `$DROVER_SCRATCH` when space runs short and no lane works on this, and the whole folder after the issue is merged or closed, so keep no notes there and push every commit that must stay. If you cannot write there, build in your worktree's own target folder instead and say so in your answer.
";

/// An entry of a lane's scratch folder, relative to the work directory, and its size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LargeFolder {
    pub dir: String,
    pub bytes: u64,
}

/// Give a lane in one of Drover's checkouts its scratch folder, and tell it so.
pub fn give(spec: &mut SpawnSpec) -> Result<()> {
    let Some(dir) = beside(&spec.cwd) else { return Ok(()) };
    let made = match fs::create_dir(&dir) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists && real_dir(&dir) => Ok(()),
        made => made,
    };
    made.with_context(|| format!("creating the scratch folder {}", dir.display()))?;
    spec.env.insert(ENV.into(), dir.display().to_string());
    spec.prompt.push_str(PROMPT);
    Ok(())
}

fn is_checkout_name(name: &str) -> bool {
    name.starts_with("job-") || issue_number(name).is_some_and(|issue| name == format!("issue-{issue}"))
}

fn beside(wt: &Path) -> Option<PathBuf> {
    let name = wt.file_name()?.to_str()?;
    let managed = is_checkout_name(name) && real_dir(&wt.with_file_name("repo.git"));
    managed.then(|| wt.with_file_name(format!("{PREFIX}{name}")))
}

fn owner(dir: &Path) -> Option<&str> {
    let name = dir.file_name()?.to_str()?.strip_prefix(PREFIX)?;
    is_checkout_name(name).then_some(name)
}

pub(super) fn issue_of(dir: &Path) -> Option<u64> {
    owner(dir).and_then(issue_number)
}

fn sorted(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

fn folders(root: &Path) -> Vec<PathBuf> {
    let repos = sorted(root).into_iter().filter(|dir| real_dir(dir));
    repos
        .flat_map(|repo| sorted(&repo))
        .filter(|dir| owner(dir).is_some() && real_dir(dir))
        .collect()
}

fn whole(dir: &Path) -> Candidate {
    candidate(dir, None)
}

fn candidate(dir: &Path, output: Option<PathBuf>) -> Candidate {
    Candidate {
        base: dir.with_file_name("repo.git"),
        path: dir.to_path_buf(),
        kind: Eviction::Scratch(output),
    }
}

fn in_use(dir: &Path, inventory: &Inventory) -> bool {
    let live = |name| inventory.in_use(&dir.with_file_name(name), name);
    is_live_cwd(&inventory.protected, dir) || owner(dir).is_none_or(live)
}

fn is_finished(dir: &Path, inventory: &Inventory) -> bool {
    let repo = dir.parent().and_then(Path::file_name).and_then(|name| name.to_str());
    let key = repo.map(str::to_owned).zip(issue_of(dir));
    key.is_some_and(|key| !inventory.active.contains(&key))
}

pub(super) fn finished(root: &Path, inventory: &Inventory) -> Vec<Candidate> {
    let done = |dir: &PathBuf| is_finished(dir, inventory) && !in_use(dir, inventory);
    folders(root)
        .iter()
        .filter(|dir| done(dir))
        .map(|dir| whole(dir))
        .collect()
}

pub(super) fn spare(root: &Path, inventory: &Inventory) -> Vec<Candidate> {
    let idle = folders(root).into_iter().filter(|dir| !in_use(dir, inventory));
    idle.flat_map(|dir| output_candidates(&dir)).collect()
}

/// What the scratch folders hold for a housekeeping pass, each with the time of its last change.
#[derive(Default)]
pub struct Found {
    /// Of issues that are merged or closed: the whole folder, or its build output when it holds work.
    pub finished: Vec<Candidate>,
    pub outputs: Vec<(u64, Candidate)>,
    pub idle: Vec<(u64, Candidate)>,
}

/// Look through every scratch folder, count those in use, and report the work that keeps a finished one.
pub fn scan(inventory: &Inventory, sweep: &mut Sweep<'_, '_>) -> Found {
    let mut found = Found::default();
    for dir in folders(sweep.root) {
        if in_use(&dir, inventory) {
            sweep.rep.in_use += 1;
        } else if is_finished(&dir, inventory) {
            let held = survey(&dir, &dir, inventory).held;
            if held.is_empty() {
                found.finished.push(whole(&dir));
            } else {
                found.finished.extend(output_candidates(&dir));
            }
            for (path, why) in held {
                sweep.hold(&path, why);
            }
        } else {
            let outputs = output_candidates(&dir).into_iter();
            found.outputs.extend(outputs.map(|output| (newest(&output), output)));
            found.idle.push((mtime_secs(&dir), whole(&dir)));
        }
    }
    found
}

fn newest(output: &Candidate) -> u64 {
    let dir = output.scratch_part();
    let below = |dir: &Path| sorted(dir).into_iter().filter(|path| real_dir(path));
    let profiles = below(dir).flat_map(|profile| below(&profile).chain([profile]).collect::<Vec<_>>());
    profiles
        .chain([dir.to_path_buf()])
        .map(|path| mtime_secs(&path))
        .max()
        .unwrap_or(0)
}

/// The largest entries of the lanes' scratch folders, largest first.
pub fn largest(root: &Path) -> Vec<LargeFolder> {
    let entries = folders(root).into_iter().flat_map(|dir| sorted(&dir));
    let mut sized: Vec<LargeFolder> = entries
        .map(|path| LargeFolder {
            dir: relative(root, &path),
            bytes: size(&path),
        })
        .filter(|entry| entry.bytes > 0)
        .collect();
    sized.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.dir.cmp(&b.dir)));
    sized.truncate(NAMED);
    sized
}

fn size(path: &Path) -> u64 {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => dir_size_bytes(path),
        Ok(meta) => meta.len(),
        Err(_) => 0,
    }
}

fn is_output(dir: &Path) -> io::Result<bool> {
    for name in MARKERS {
        if lookup(&dir.join(name))?.is_some() {
            return Ok(true);
        }
    }
    let tag = dir.join(TAG);
    if !lookup(&tag)?.is_some_and(|meta| meta.is_file()) {
        return Ok(false);
    }
    let mut start = Vec::new();
    let most = u64::try_from(SIGNATURE.len()).unwrap_or(u64::MAX);
    fs::File::open(tag)?.take(most).read_to_end(&mut start)?;
    Ok(start == SIGNATURE)
}

#[derive(PartialEq, Eq)]
enum Kind {
    Checkout,
    Bare,
    Output,
    Plain,
}

fn kind(scratch: &Path, dir: &Path) -> io::Result<Kind> {
    Ok(if lookup(&dir.join(".git"))?.is_some() {
        Kind::Checkout
    } else if is_repository(dir) {
        Kind::Bare
    } else if dir != scratch && is_output(dir)? {
        Kind::Output
    } else {
        Kind::Plain
    })
}

fn below(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.file_name() != ".git" {
            found.push(entry.path());
        }
    }
    found.sort();
    found.reverse();
    Ok(found)
}

fn output_candidates(scratch: &Path) -> Vec<Candidate> {
    let mut found = Vec::new();
    let mut stack = vec![scratch.to_path_buf()];
    while let Some(dir) = stack.pop() {
        match kind(scratch, &dir) {
            Ok(Kind::Output) => found.push(candidate(scratch, Some(dir))),
            Ok(Kind::Checkout | Kind::Plain) => stack.extend(below(&dir).unwrap_or_default()),
            Ok(Kind::Bare) | Err(_) => {}
        }
    }
    found
}

fn survey(scratch: &Path, part: &Path, inventory: &Inventory) -> work::Found {
    let checkout = owner(scratch).map(|name| scratch.with_file_name(name));
    let search = Search {
        scratch,
        base: &scratch.with_file_name("repo.git"),
        merged: checkout.and_then(|wt| inventory.merged.get(&wt)?.as_deref()),
    };
    search.run(part)
}

fn is_real(scratch: &Path, part: &Path) -> bool {
    part.starts_with(scratch)
        && part
            .ancestors()
            .take_while(|dir| dir.starts_with(scratch))
            .all(real_dir)
}

pub(super) fn refusal(candidate: &Candidate, inventory: &Inventory, now: SystemTime) -> Option<Verdict> {
    inspect(candidate, inventory, now).err()
}

fn inspect(candidate: &Candidate, inventory: &Inventory, now: SystemTime) -> Result<BTreeSet<PathBuf>, Verdict> {
    let (scratch, part) = (&candidate.path, candidate.scratch_part());
    if owner(scratch).is_none() || !is_real(scratch, part) {
        return Err(Verdict::held("not a scratch folder Drover manages"));
    }
    if in_use(scratch, inventory) {
        return Err(Verdict::InUse);
    }
    let is_output = || matches!(kind(scratch, part), Ok(Kind::Output)) && !is_tracked(scratch, part);
    if part != scratch && !is_output() {
        return Err(Verdict::held(UNVERIFIED));
    }
    let found = survey(scratch, part, inventory);
    if let Some((path, why)) = found.held.first() {
        let repo = scratch.parent().unwrap_or(scratch);
        return Err(Verdict::Held(format!("{why} in {}", relative(repo, path))));
    }
    if !is_idle(part, now) {
        return Err(Verdict::held(UNVERIFIED));
    }
    merged::opened(scratch).map_or(Ok(found.owners), |why| Err(Verdict::held(why)))
}

fn is_idle(part: &Path, now: SystemTime) -> bool {
    has_recent_mtime(part, now, IDLE.as_secs()) == Some(false)
}

pub(super) fn evict(candidate: &Candidate, inventory: &Inventory, trash: &mut Trash) -> Verdict {
    let part = candidate.scratch_part();
    let owners = match inspect(candidate, inventory, SystemTime::now()) {
        Ok(owners) => owners,
        Err(verdict) => return verdict,
    };
    let Some(locks) = all_locks(part) else {
        return Verdict::held(BUILDING);
    };
    if !is_idle(part, SystemTime::now()) {
        return Verdict::held(UNVERIFIED);
    }
    if !trash.take(part) {
        return Verdict::held(STUCK);
    }
    trash.keep_locked(locks);
    for owner in owners {
        prune_git_worktrees(&owner);
    }
    Verdict::Removed
}

impl Candidate {
    fn scratch_part(&self) -> &Path {
        match &self.kind {
            Eviction::Scratch(Some(output)) => output,
            _ => &self.path,
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
