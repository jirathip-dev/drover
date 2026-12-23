use anyhow::{anyhow, Result};
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Exclusive,
    Shared,
}

pub(crate) fn open(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| anyhow!("open lock {}: {e}", path.display()))
}

pub(crate) fn acquire(path: &Path, mode: Mode) -> Result<LockGuard> {
    let file = open(path)?;
    match mode {
        Mode::Exclusive => file.lock(),
        Mode::Shared => file.lock_shared(),
    }
    .map_err(|e| anyhow!("lock {}: {e}", path.display()))?;
    Ok(LockGuard::new(file))
}

pub(crate) fn try_acquire(path: &Path) -> Result<Option<LockGuard>> {
    try_lock(open(path)?, path)
}

pub(crate) fn try_lock(file: File, path: &Path) -> Result<Option<LockGuard>> {
    match file.try_lock() {
        Ok(()) => Ok(Some(LockGuard::new(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(anyhow!("lock {}: {e}", path.display())),
    }
}

const MAX_PAUSE: Duration = Duration::from_millis(250);

pub(crate) fn lock_within(file: &File, wait: Duration) -> io::Result<bool> {
    wait_within(wait, || try_once(file)).map(|slot| slot.is_some())
}

pub(crate) fn try_once(file: &File) -> io::Result<Option<()>> {
    match file.try_lock() {
        Ok(()) => Ok(Some(())),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

pub(crate) fn wait_within<T, E>(
    wait: Duration,
    mut attempt: impl FnMut() -> Result<Option<T>, E>,
) -> Result<Option<T>, E> {
    let start = Instant::now();
    let mut pause = Duration::from_millis(10);
    loop {
        if let Some(value) = attempt()? {
            return Ok(Some(value));
        }
        let left = wait.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

pub(crate) struct LockGuard(File);

impl LockGuard {
    pub(crate) fn new(file: File) -> Self {
        Self(file)
    }

    pub(crate) fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

#[cfg(all(test, unix))]
#[test]
fn dropping_guard_unlocks_with_an_inherited_descriptor_still_open() -> io::Result<()> {
    let path = std::env::temp_dir().join(format!("drover-inherited-lock-{}.lock", std::process::id()));
    let file = File::options().read(true).write(true).create_new(true).open(&path)?;
    let other = File::options().write(true).open(&path)?;
    std::fs::remove_file(&path)?;
    let inherited = file.try_clone()?;
    for shared in [false, true] {
        if shared {
            file.lock_shared()?;
        } else {
            file.lock()?;
        }
        let guard = LockGuard::new(file.try_clone()?);
        assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
        drop(guard);
        other.try_lock()?;
        other.unlock()?;
    }
    drop(inherited);
    Ok(())
}
