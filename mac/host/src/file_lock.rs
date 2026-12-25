// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Exclusive locks on files and machine directories.

use std::fs::{File, TryLockError};
use std::io;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// On Darwin a concurrent spawn can temporarily duplicate even a close-on-exec
/// descriptor. Closing our copy would leave the lock held until the child execs.
#[derive(Debug)]
pub(crate) struct FileLock(File);

impl FileLock {
    pub(crate) fn lock(file: File) -> io::Result<Self> {
        loop {
            match file.lock() {
                Ok(()) => return Ok(Self(file)),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) fn try_lock(file: File) -> io::Result<Self> {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self(file)),
                Err(TryLockError::WouldBlock) => return Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Err(TryLockError::Error(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    }

    /// Keep the same open file while waiting. None if another owner outlasts the wait.
    pub(crate) fn lock_while(
        file: File,
        poll: Duration,
        wait: impl Fn(Duration) -> bool,
    ) -> io::Result<Option<Self>> {
        let began = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(Self(file))),
                Err(TryLockError::WouldBlock) if wait(began.elapsed()) => std::thread::sleep(poll),
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    }

    pub(crate) fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // SAFETY: the file stays open until after we release its flock.
        while unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) } != 0 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn dropping_the_guard_unlocks_even_with_a_duplicate_open() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let acquire = || FileLock::try_lock(file.reopen().unwrap());
        let held = FileLock::lock(file.reopen().unwrap()).unwrap();
        let duplicate = held.file().try_clone().unwrap();
        assert_eq!(acquire().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(held);
        let _next = acquire().unwrap();
        drop(duplicate);
    }

    #[test]
    fn a_concurrent_spawn_does_not_delay_handover() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            let spawning = scope.spawn(|| {
                for _ in 0..10 {
                    let mut child = Command::new("sleep").arg("0").spawn().unwrap();
                    assert!(child.wait().unwrap().success());
                }
            });
            loop {
                let held = FileLock::try_lock(File::open(dir.path()).unwrap()).unwrap();
                drop(held);
                if spawning.is_finished() {
                    break;
                }
            }
        });
    }
}
