//! Advisory file locks with a bounded wait.

use std::fs::{File, TryLockError};
use std::io;
use std::time::{Duration, Instant};

/// Longest pause between two lock attempts.
const MAX_PAUSE: Duration = Duration::from_millis(250);

/// Takes the exclusive advisory lock on `file`, polling until it is free or `wait` has passed. `Ok(false)` means
/// another holder still had it at the deadline; `wait` of zero tries exactly once.
pub(crate) fn lock_within(file: &File, wait: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + wait;
    let mut pause = Duration::from_millis(10);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e),
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

/// Guard holding a locked advisory lock file that explicitly calls [`File::unlock`] on drop.
///
/// Relying on `close(fd)` alone leaves BSD/POSIX `flock` locks held if another thread concurrently
/// forks a subprocess before `execve` closes `O_CLOEXEC` descriptors.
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

/// A duplicate has the same open file description as a descriptor inherited between fork and exec.
/// Keep it open while an independent file attempts to take the lock, with no timing dependence.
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
