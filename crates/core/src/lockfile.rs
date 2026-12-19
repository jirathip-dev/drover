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
