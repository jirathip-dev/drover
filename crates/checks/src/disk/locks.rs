use super::targets::{lookup, targets};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(super) const MARKERS: [&str; 3] = [".cargo-build-lock", ".cargo-lock", ".cargo-artifact-lock"];
const NEAR: u8 = 2;

#[derive(Default)]
pub struct Held(HashMap<PathBuf, File>);

impl Drop for Held {
    fn drop(&mut self) {
        for file in self.0.values() {
            drop(file.unlock());
        }
    }
}

impl Held {
    fn acquire(&mut self, path: PathBuf) -> Option<()> {
        if self.0.contains_key(&path) {
            return Some(());
        }
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let file = File::options().read(true).write(true).open(&path).ok()?;
        file.try_lock().ok()?;
        self.0.insert(path, file);
        Some(())
    }

    pub(super) fn verify(&self, path: &Path) -> Option<()> {
        let current = path.symlink_metadata().ok()?;
        let held = self.0.get(path)?.metadata().ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if held.dev() != current.dev() || held.ino() != current.ino() || current.nlink() != 1 {
                return None;
            }
        }
        (current.is_file() && held.is_file()).then_some(())
    }

    fn verified(self) -> Option<Self> {
        self.0.keys().try_for_each(|path| self.verify(path))?;
        Some(self)
    }

    fn sessions(&mut self, cache: &Path) -> Option<()> {
        let crates = match cache.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Some(()),
            Ok(meta) if meta.is_dir() => fs::read_dir(cache).ok()?,
            _ => return None,
        };
        for entry in crates {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            for file in fs::read_dir(entry.path()).ok()? {
                let path = file.ok()?.path();
                if path.extension().is_some_and(|ext| ext == "lock") {
                    self.acquire(path)?;
                }
            }
        }
        Some(())
    }

    fn markers(&mut self, dir: &Path) -> Option<bool> {
        let mut found = false;
        for name in MARKERS {
            let path = dir.join(name);
            if lookup(&path).ok()?.is_some() {
                self.acquire(path)?;
                found = true;
            }
        }
        Some(found)
    }

    fn profiles(&mut self, dir: &Path, near: u8) -> Option<()> {
        if self.markers(dir)? || near > 0 {
            self.sessions(&dir.join("incremental"))?;
        }
        for entry in fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_symlink() && near > 0 {
                return None;
            }
            if kind.is_dir() {
                self.profiles(&entry.path(), near.saturating_sub(1))?;
            }
        }
        Some(())
    }
}

pub(super) fn all_locks(dir: &Path) -> Option<Held> {
    let mut held = Held::default();
    held.profiles(dir, 0)?;
    held.verified()
}

pub fn checkout_locks(wt: &Path) -> Option<Held> {
    let mut held = Held::default();
    match wt.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(held),
        Ok(meta) if meta.is_dir() => {}
        _ => return None,
    }
    for target in targets(wt).ok()? {
        held.profiles(&target, NEAR)?;
    }
    held.verified()
}
