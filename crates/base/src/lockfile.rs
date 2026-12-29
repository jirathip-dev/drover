use crate::process::go_on;
use anyhow::{anyhow, Result};
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub enum Mode {
    Exclusive,
    Shared,
}

pub fn open(path: &Path) -> Result<File> {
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

pub fn acquire(path: &Path, mode: Mode) -> Result<LockGuard> {
    let file = open(path)?;
    match mode {
        Mode::Exclusive => file.lock(),
        Mode::Shared => file.lock_shared(),
    }
    .map_err(|e| anyhow!("lock {}: {e}", path.display()))?;
    Ok(LockGuard::new(file))
}

pub fn try_acquire(path: &Path) -> Result<Option<LockGuard>> {
    try_lock(open(path)?, path)
}

pub fn try_lock(file: File, path: &Path) -> Result<Option<LockGuard>> {
    match file.try_lock() {
        Ok(()) => Ok(Some(LockGuard::new(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(anyhow!("lock {}: {e}", path.display())),
    }
}

const MAX_PAUSE: Duration = Duration::from_millis(250);

pub fn lock_within(file: &File, wait: Duration) -> io::Result<bool> {
    wait_within(wait, || try_once(file)).map(|slot| slot.is_some())
}

pub fn try_once(file: &File) -> io::Result<Option<()>> {
    match file.try_lock() {
        Ok(()) => Ok(Some(())),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

pub fn wait_within<T, E>(wait: Duration, mut attempt: impl FnMut() -> Result<Option<T>, E>) -> Result<Option<T>, E> {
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

pub fn acquire_until(path: &Path, stop: &dyn Fn() -> bool) -> Result<LockGuard> {
    let file = open(path)?;
    wait_within(Duration::MAX, || {
        go_on(Some(stop))?;
        try_once(&file).map_err(|e| anyhow!("lock {}: {e}", path.display()))
    })?
    .ok_or_else(|| anyhow!("lock {} is still held", path.display()))?;
    Ok(LockGuard::new(file))
}

pub struct LockGuard(File);

impl LockGuard {
    pub fn new(file: File) -> Self {
        Self(file)
    }

    pub fn file(&self) -> &File {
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
    let dir = crate::scratch::ScratchDir::new("inherited-lock")?;
    let path = dir.join("inherited-lock.lock");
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

#[cfg(test)]
#[test]
fn a_wait_for_a_held_lock_ends_with_its_stop_and_a_free_lock_is_taken() -> Result<()> {
    let dir = crate::scratch::ScratchDir::new("lock-until")?;
    let path = dir.join("lock-until.lock");
    let held = acquire(&path, Mode::Exclusive)?;
    let asked = std::cell::Cell::new(0);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() > 2
    };
    let stopped = acquire_until(&path, &stop).err();
    assert!(stopped.is_some_and(|err| err.is::<crate::process::Stopped>()));
    drop(held);
    let taken = acquire_until(&path, &|| false)?;
    assert!(try_acquire(&path)?.is_none());
    drop(taken);
    Ok(std::fs::remove_file(&path)?)
}
