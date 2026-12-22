use std::collections::HashMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const MARKERS: [&str; 3] = [".cargo-build-lock", ".cargo-lock", ".cargo-artifact-lock"];

#[derive(Default)]
pub(crate) struct Held(HashMap<PathBuf, File>);

impl Drop for Held {
    fn drop(&mut self) {
        for file in self.0.values() {
            drop(file.unlock());
        }
    }
}

impl Held {
    fn acquire(&mut self, path: PathBuf) -> Option<()> {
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

    fn profiles(&mut self, dir: &Path, depth: u8) -> Option<()> {
        for name in MARKERS {
            let path = dir.join(name);
            match path.symlink_metadata() {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Ok(meta) if meta.is_file() => self.acquire(path)?,
                _ => return None,
            }
        }
        let cache = dir.join("incremental");
        self.sessions(&cache)?;
        let Some(next) = depth.checked_sub(1) else {
            return Some(());
        };
        for entry in fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_symlink() {
                return None;
            }
            if kind.is_dir() && entry.path() != cache {
                self.profiles(&entry.path(), next)?;
            }
        }
        Some(())
    }

    // Cargo writes `target` next to the manifest it builds, so a standalone crate in `backend/` builds into
    // `backend/target`. Find every such directory without following links and refuse a linked one. Cargo output
    // itself is only inspected as profiles.
    fn outputs(&mut self, dir: &Path) -> Option<()> {
        for entry in fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            let name = entry.file_name();
            if name == "target" && kind.is_symlink() {
                return None;
            }
            if !kind.is_dir() || name == ".git" {
                continue;
            }
            if name == "target" {
                self.profiles(&entry.path(), 2)?;
            } else {
                self.outputs(&entry.path())?;
            }
        }
        Some(())
    }
}

/// Lock every Cargo output directory in the checkout, including nested ones, until the returned value drops.
pub(crate) fn checkout_locks(wt: &Path) -> Option<Held> {
    let mut held = Held::default();
    match wt.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(held),
        Ok(meta) if meta.is_dir() => {}
        _ => return None,
    }
    held.outputs(wt)?;
    for path in held.0.keys() {
        held.verify(path)?;
    }
    Some(held)
}
