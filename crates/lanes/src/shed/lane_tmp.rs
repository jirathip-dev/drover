use crate::check_env::intercept_cache;
use crate::lockfile::{self, LockGuard, Mode};
use crate::model::LaneInfo;
use crate::process::SAVED_ANSWERS;
use crate::scratch::{short_base, ScratchDir};
use crate::shed::HeldWorktree;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const LABEL: &str = "lane";
const OWNER: &str = "owner.json";
const TMP: &str = "t";
const TOOLS: &str = "tools";
const HOST_TMP_ENV: &str = "DROVER_HOST_TMPDIR";
const START_GRACE: Duration = Duration::from_mins(5);

#[derive(Debug, Default)]
pub struct PrunedLaneTmp {
    pub removed: Vec<String>,
    pub held: Vec<HeldWorktree>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Owner {
    socket: PathBuf,
    lane: String,
}

pub(crate) struct LaneTmp {
    socket: PathBuf,
    host: PathBuf,
    base: PathBuf,
    known_bases: Option<PathBuf>,
}

pub(crate) struct Fresh {
    root: ScratchDir,
    _starting: LockGuard,
}

impl Fresh {
    pub(crate) fn keep(self) {
        self.root.keep();
    }
}

struct Held {
    root: PathBuf,
    lane: String,
    _lock: LockGuard,
}

#[must_use]
pub(super) struct Claim(Vec<Held>);

impl LaneTmp {
    pub(super) fn for_host(socket: &Path) -> Self {
        let host = std::env::var_os(HOST_TMP_ENV)
            .map(PathBuf::from)
            .filter(|dir| dir.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let base = short_base(host.clone()).unwrap_or_else(|_| host.clone());
        Self::in_base(socket, host, base)
    }

    pub(crate) fn in_base(socket: &Path, host: PathBuf, base: PathBuf) -> Self {
        Self {
            socket: std::path::absolute(socket).unwrap_or_else(|_| socket.to_path_buf()),
            host,
            base: std::path::absolute(&base).unwrap_or(base),
            known_bases: None,
        }
    }

    pub(super) fn sharing_bases(self, file: PathBuf) -> Self {
        Self {
            known_bases: Some(file),
            ..self
        }
    }

    fn remember_base(&self) -> Result<()> {
        let Some(path) = &self.known_bases else {
            return Ok(());
        };
        let guard = lockfile::acquire(path, Mode::Exclusive)?;
        let mut file = guard.file();
        let mut known = String::new();
        file.read_to_string(&mut known)?;
        let base = self.base.display().to_string();
        if !known.lines().any(|line| line == base) {
            file.write_all(format!("{base}\n").as_bytes())?;
        }
        Ok(())
    }

    pub(crate) fn create(&self, lane: &str, cwd: &Path, env: &mut BTreeMap<String, String>) -> Result<Option<Fresh>> {
        env.entry(SAVED_ANSWERS.into()).or_insert_with(|| "0".into());
        if env.contains_key("TMPDIR") {
            return Ok(None);
        }
        self.remember_base()?;
        let root = ScratchDir::in_dir(&self.base, LABEL)?;
        let starting = File::open(&root)?;
        starting.lock()?;
        let starting = LockGuard::new(starting);
        let owner = Owner {
            socket: self.socket.clone(),
            lane: lane.to_string(),
        };
        fs::write(root.join(OWNER), serde_json::to_vec(&owner)?)?;
        let tmp = root.join(TMP);
        fs::create_dir(&tmp)?;
        let ambient = |key: &str| std::env::var(key).ok();
        intercept_cache(env, cwd, &ambient, &self.host, || {
            let tools = root.join(TOOLS);
            fs::create_dir(&tools).map(|()| tools)
        })?;
        env.insert("TMPDIR".into(), tmp.display().to_string());
        env.insert(HOST_TMP_ENV.into(), self.host.display().to_string());
        Ok(Some(Fresh {
            root,
            _starting: starting,
        }))
    }

    pub(super) fn claim(&self, lane: &str) -> Claim {
        Claim(self.held(|name| name == lane))
    }

    pub(super) fn prune(&self, now: SystemTime, list: impl FnOnce() -> Result<Vec<LaneInfo>>) -> Result<PrunedLaneTmp> {
        let held = self.held(|_| true);
        if held.is_empty() {
            return Ok(PrunedLaneTmp::default());
        }
        let lanes = list()?;
        let (alive, mut dead): (Vec<Held>, Vec<Held>) = held.into_iter().partition(|dir| {
            lanes
                .iter()
                .any(|lane| lane.name == dir.lane && !matches!(lane.state.as_str(), "exited" | "gone"))
        });
        for dir in alive {
            refresh(&dir.root, now);
        }
        dead.retain(|dir| {
            let made = dir.root.join(OWNER).metadata().and_then(|meta| meta.modified());
            made.is_ok_and(|made| now.duration_since(made).is_ok_and(|age| age >= START_GRACE))
        });
        Ok(Claim(dead).remove())
    }

    fn held(&self, wanted: impl Fn(&str) -> bool) -> Vec<Held> {
        let known = self
            .known_bases
            .as_ref()
            .and_then(|file| fs::read_to_string(file).ok())
            .unwrap_or_default();
        let mut bases: Vec<PathBuf> = std::iter::once(self.base.clone())
            .chain(known.lines().map(PathBuf::from))
            .filter_map(|base| base.canonicalize().ok())
            .collect();
        bases.sort();
        bases.dedup();
        let suffix = format!("-{LABEL}");
        bases
            .iter()
            .filter_map(|base| fs::read_dir(base).ok())
            .flat_map(Iterator::flatten)
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("drv-") && name.ends_with(&suffix)
            })
            .filter_map(|entry| self.hold(entry.path(), &wanted))
            .collect()
    }

    fn hold(&self, root: PathBuf, wanted: &impl Fn(&str) -> bool) -> Option<Held> {
        if !owned_dir(&root) {
            return None;
        }
        let owner = root.join(OWNER);
        if !owner.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let owner: Owner = serde_json::from_slice(&fs::read(owner).ok()?).ok()?;
        if owner.socket != self.socket || !wanted(&owner.lane) {
            return None;
        }
        let lock = lockfile::try_lock(File::open(&root).ok()?, &root).ok()??;
        let (opened, now) = (lock.file().metadata().ok()?, root.symlink_metadata().ok()?);
        (opened.dev() == now.dev() && opened.ino() == now.ino()).then_some(Held {
            root,
            lane: owner.lane,
            _lock: lock,
        })
    }
}

impl Claim {
    pub(super) fn remove(self) -> PrunedLaneTmp {
        let mut pruned = PrunedLaneTmp::default();
        for dir in self.0 {
            let target = dir.root.display().to_string();
            match remove(&dir.root) {
                Ok(()) => pruned.removed.push(target),
                Err(e) => pruned.held.push(HeldWorktree {
                    target,
                    why: format!("cannot remove the temporary directory of lane `{}`: {e}", dir.lane),
                }),
            }
        }
        pruned
    }
}

fn refresh(root: &Path, now: SystemTime) {
    let tools = root.join(TOOLS);
    let bin = tools.join("bin");
    let times = FileTimes::new().set_accessed(now).set_modified(now);
    for path in [
        root.join(OWNER),
        root.join(TMP),
        bin.join("sccache"),
        tools.join("wrapper"),
        tools.join("wrapper/sccache"),
        bin,
        tools,
    ] {
        if path.symlink_metadata().is_ok_and(|m| m.is_file() || m.is_dir()) {
            drop(File::open(&path).and_then(|file| file.set_times(times)));
        }
    }
}

fn owned_dir(root: &Path) -> bool {
    let base = root.parent().and_then(|base| base.symlink_metadata().ok());
    root.symlink_metadata().is_ok_and(|meta| {
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && base.is_some_and(|base| base.dev() == meta.dev())
    })
}

fn remove(root: &Path) -> io::Result<()> {
    unlock_one_volume(root)?;
    let mut failed = None;
    for entry in fs::read_dir(root)?.filter(|entry| !entry.as_ref().is_ok_and(|e| e.file_name() == OWNER)) {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            for child in fs::read_dir(entry.path())? {
                failed = remove_entry(&child?).err().or(failed);
            }
        }
        failed = remove_entry(&entry).err().or(failed);
    }
    if let Some(err) = failed {
        return Err(err);
    }
    fs::remove_file(root.join(OWNER))?;
    fs::remove_dir(root)
}

fn remove_entry(entry: &fs::DirEntry) -> io::Result<()> {
    if entry.file_type()?.is_dir() {
        fs::remove_dir_all(entry.path())
    } else {
        fs::remove_file(entry.path())
    }
}

fn unlock_one_volume(root: &Path) -> io::Result<()> {
    let volume = root.symlink_metadata()?.dev();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(meta) = dir.symlink_metadata() else { continue };
        if meta.dev() != volume {
            return Err(io::Error::from(io::ErrorKind::CrossesDevices));
        }
        if meta.mode() & 0o700 != 0o700 {
            drop(fs::set_permissions(&dir, Permissions::from_mode(meta.mode() | 0o700)));
        }
        let entries = fs::read_dir(&dir).into_iter().flatten().flatten();
        dirs.extend(
            entries
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path()),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
