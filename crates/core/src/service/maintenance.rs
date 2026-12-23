use crate::lockfile;
use std::fs::File;
use std::io;
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Periodic {
    running: Mutex<()>,
    handoff: Mutex<()>,
}

fn enter(lock: &Mutex<()>) -> Option<MutexGuard<'_, ()>> {
    match lock.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(err)) => Some(err.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl Periodic {
    pub(super) fn start(&self) -> Option<MutexGuard<'_, ()>> {
        enter(&self.running)
    }

    pub(super) fn with_turn(
        &self,
        wait: Duration,
        acquire: impl FnOnce(Duration) -> io::Result<bool>,
    ) -> io::Result<bool> {
        let start = Instant::now();
        let Some(_turn) = lockfile::wait_within(wait, || Ok::<_, io::Error>(enter(&self.handoff)))? else {
            return Ok(false);
        };
        acquire(wait.saturating_sub(start.elapsed()))
    }

    pub(super) fn drive(&self, file: &File, wait: Duration) -> io::Result<bool> {
        lockfile::wait_within(wait, || {
            let Some(_probe) = enter(&self.handoff) else {
                return Ok(None);
            };
            lockfile::try_once(file)
        })
        .map(|slot| slot.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;
    use crate::service::{acquire_drive_lock, acquire_drive_turn};
    use anyhow::{anyhow, Result};

    #[test]
    fn a_queued_drive_cannot_take_the_gap_between_maintenance_probes() -> Result<()> {
        let tmp = ScratchDir::new("periodic-gap")?;
        let path = tmp.join("drive.lock");
        let periodic = Periodic::default();
        let current = acquire_drive_turn(&path, Duration::ZERO, Some(&periodic))?;
        let worker = lockfile::open(&path)?;
        let acquired = periodic.with_turn(Duration::ZERO, |remaining| {
            assert!(lockfile::try_once(&worker)?.is_none());
            drop(current);
            let next = acquire_drive_turn(&path, Duration::ZERO, Some(&periodic));
            assert!(next.is_err(), "a second daemon turn stole the reserved gap");
            lockfile::lock_within(&worker, remaining)
        })?;
        assert!(acquired);
        assert!(acquire_drive_turn(&path, Duration::ZERO, Some(&periodic)).is_err());
        worker.unlock()?;
        drop(acquire_drive_turn(&path, Duration::ZERO, Some(&periodic))?);
        Ok(())
    }

    #[test]
    fn a_busy_file_releases_the_handoff_and_the_scan_does_not_reserve_dispatch() -> Result<()> {
        let tmp = ScratchDir::new("periodic-timeout")?;
        let path = tmp.join("drive.lock");
        let periodic = Periodic::default();
        let pass = periodic.start().ok_or_else(|| anyhow!("pass running"))?;
        assert!(periodic.start().is_none());
        let external = acquire_drive_lock(&path, Duration::ZERO)?;
        let file = lockfile::open(&path)?;
        assert!(!periodic.with_turn(Duration::ZERO, |left| lockfile::lock_within(&file, left))?);
        drop(external);
        drop(acquire_drive_turn(&path, Duration::ZERO, Some(&periodic))?);
        assert!(periodic.with_turn(Duration::ZERO, |left| lockfile::lock_within(&file, left))?);
        file.unlock()?;
        drop(acquire_drive_turn(&path, Duration::ZERO, Some(&periodic))?);
        drop(pass);
        assert!(periodic.start().is_some());
        Ok(())
    }

    #[test]
    fn an_error_releases_the_reservation_and_explicit_callers_retain_access() -> Result<()> {
        let tmp = ScratchDir::new("periodic-error")?;
        let path = tmp.join("drive.lock");
        let periodic = Periodic::default();
        let owner = lockfile::open(&path)?;
        let result = periodic.with_turn(Duration::ZERO, |left| {
            assert_eq!(left, Duration::ZERO);
            assert!(lockfile::try_once(&owner)?.is_some());
            owner.unlock()?;
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::PermissionDenied));
        drop(acquire_drive_turn(&path, Duration::ZERO, Some(&periodic))?);
        Ok(())
    }
}
