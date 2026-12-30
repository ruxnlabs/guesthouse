//! A small file that several processes read, change and write whole: a machine's settings, what setup found,
//! and the app's preferences. Whoever changes one locks it before reading it, and holds the lock until the
//! new one is in its place, so no change is made to what another process is about to replace.
//!
//! The lock is on the file itself, which every process that can change it has, whatever folders of its own it
//! uses. A save puts a new file in its place, so one that got the lock on a file that has gone since looks
//! again. Which of these locks may be taken while another is held is in [`crate::machine_save`].

use crate::context::Context;
use crate::disk_image::hold::has_no_locks;
use crate::failure::{Failure, Result};
use crate::log::write_log;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Once;
use std::time::{Duration, Instant};

/// Whoever holds one looks at a few files and writes one. This is for one that hangs.
const LOCK_WAIT: Duration = Duration::from_secs(20);
const LOCK_POLL: Duration = Duration::from_millis(5);

/// The lock on the file at `path`. `None` if there is no file yet, or on a drive that has no locks, where
/// files are changed without one.
pub(crate) fn lock(context: &Context, path: &Path) -> Result<Option<File>> {
    lock_until(context, path, Instant::now() + LOCK_WAIT)
}

/// The same for a file whose first writer has to be alone with it too: it has the folder until the file is
/// there, and the next one finds the file.
pub(crate) fn lock_or_first(context: &Context, path: &Path) -> Result<Option<File>> {
    let end = Instant::now() + LOCK_WAIT;
    if let Some(file) = lock_until(context, path, end)? {
        return Ok(Some(file));
    }
    let folder = path.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(folder)?;
    let first = lock_until(context, folder, end)?;
    Ok(lock_until(context, path, end)?.or(first))
}

/// The lock on a file that is there for that alone, and is made if it isn't there.
pub(crate) fn lock_beside(context: &Context, path: &Path) -> Result<Option<File>> {
    fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
    File::options().write(true).create(true).truncate(false).open(path)?;
    lock(context, path)
}

fn lock_until(context: &Context, path: &Path, end: Instant) -> Result<Option<File>> {
    static NO_LOCKS: Once = Once::new();
    let failed = |why: &dyn std::fmt::Display| {
        Failure(format!("{} can't be locked, so nothing was changed: {why}.", path.display()))
    };
    loop {
        // To write too, as a drive of another PC may want for a lock that keeps others out. A folder can't.
        let opened = match File::options().read(true).write(true).open(path) {
            Err(why) if matches!(why.kind(), ErrorKind::PermissionDenied | ErrorKind::IsADirectory) => {
                File::open(path)
            }
            opened => opened,
        };
        let file = match opened {
            Err(why) if why.kind() == ErrorKind::NotFound => return Ok(None),
            opened => opened.map_err(|why| failed(&why))?,
        };
        match file.try_lock() {
            Ok(()) => {
                let held = file.metadata().map_err(|why| failed(&why))?;
                let same = |there: fs::Metadata| (there.dev(), there.ino()) == (held.dev(), held.ino());
                if fs::metadata(path).is_ok_and(same) {
                    return Ok(Some(file));
                }
            }
            Err(TryLockError::WouldBlock) if Instant::now() < end => std::thread::sleep(LOCK_POLL),
            Err(TryLockError::WouldBlock) => return Err(failed(&"another program holds it")),
            Err(TryLockError::Error(why)) if has_no_locks(&why) => {
                NO_LOCKS.call_once(|| {
                    let line = format!("{} is on a drive with no locks: {why}", path.display());
                    let _ = write_log(context, &line);
                });
                return Ok(None);
            }
            Err(TryLockError::Error(why)) => return Err(failed(&why)),
        }
    }
}

/// What the file at `path` says, by the open file that has its lock if there is one, as a lock on a drive of
/// another PC can keep any other from reading.
pub(crate) fn read(locked: Option<&File>, path: &Path) -> std::io::Result<String> {
    match locked {
        Some(mut file) if file.metadata()?.is_file() => {
            let mut text = String::new();
            file.read_to_string(&mut text).map(|_| text)
        }
        _ => fs::read_to_string(path),
    }
}
