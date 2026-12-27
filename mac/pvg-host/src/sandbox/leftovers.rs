// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What Metal leaves behind in a machine's `metal-cache`.
//!
//! For each pipeline archive that `libkosm_host` writes, Metal's compiler service makes a folder
//! `gpuarchiver-<6 hex digits>` there. It is needed from the first pipeline that is built for the
//! archive until the archive is written, seconds or minutes later, and never again. Nobody removes
//! it: 380 of them took a gigabyte after five days.
//!
//! The folder does not show whether its write has ended: its own lock is held only for moments
//! while a pipeline goes in. The end of the process does, so each graphics process holds a shared
//! lock on its machine's `metal-cache` as long as it lives ([`claim`]). A folder goes only if all
//! of this is true:
//! - it was there before this process started Metal, and no other process had the cache then, so
//!   whoever made it has ended;
//! - it is in this machine's own `metal-cache`, and is a real folder of the same owner and volume;
//! - its name and all that is in it are what Metal makes there. Anything else stays;
//! - nothing in it changed for an hour, and nobody has its lock. That is for a process of a
//!   version before this lock, and for a compiler service that outlives its client.
//!
//! The removal runs inside the sandbox, which lets this process write only to its own folders.

use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const PREFIX: &str = "gpuarchiver-";
const HEX_DIGITS: usize = 6;
/// A folder gets this behind its name before its files go, so that the next start finishes what
/// this one could not.
const GONE: &str = ".gone";
const STATE: &str = "PersistentState";
const STATE_LOCK: &str = "PersistentState-lock";
/// Metal names these after the shader format and the GPU.
const FOLDERS: [&str; 2] = ["descriptor", "reflection"];
const FOLDER_PREFIXES: [&str; 2] = ["air64_", "applegpu_"];
const QUIET: Duration = Duration::from_secs(60 * 60);

/// Folders whose makers have ended.
pub struct Leftovers {
    cache: PathBuf,
    names: Vec<OsString>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub removed: usize,
    pub kept: usize,
}

/// Takes part in `cache`, a machine's own `metal-cache`, and lists what others left there. Call
/// before `MTLCreateSystemDefaultDevice()` and keep the file open until the process ends.
pub fn claim(cache: &Path) -> io::Result<(File, Leftovers)> {
    let lock =
        OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(cache)?;
    let mut names = Vec::new();
    if lock.try_lock().is_ok() {
        names = fs::read_dir(cache)?
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| is_ours(name))
            .collect();
    }
    // Another that starts now holds it only while it reads the folder.
    lock.lock_shared()?;
    Ok((lock, Leftovers { cache: cache.to_owned(), names }))
}

impl Leftovers {
    /// Removes those that nobody uses any more.
    pub fn remove(self, now: SystemTime) -> Outcome {
        let mut outcome = Outcome::default();
        let Ok(cache) = fs::symlink_metadata(&self.cache) else {
            return outcome;
        };
        for name in &self.names {
            if remove_one(&self.cache, &cache, name, now) {
                outcome.removed += 1;
            } else {
                outcome.kept += 1;
            }
        }
        outcome
    }

    /// The same on a thread of its own: a start does not wait for it.
    pub(crate) fn remove_in_background(self) {
        if self.names.is_empty() {
            return;
        }
        let work = move || {
            let Outcome { removed, kept } = self.remove(SystemTime::now());
            eprintln!("pvg-host: removed {removed} folders that Metal's archiver left, {kept} stay");
        };
        if let Err(why) = std::thread::Builder::new().name("metal-leftovers".into()).spawn(work) {
            eprintln!("pvg-host: Metal's old archiver folders stay: {why}");
        }
    }
}

/// `gpuarchiver-` and six lowercase hex digits, or that with [`GONE`].
fn is_ours(name: &std::ffi::OsStr) -> bool {
    let digits = name.to_str().map(|name| name.strip_suffix(GONE).unwrap_or(name));
    digits.and_then(|name| name.strip_prefix(PREFIX)).is_some_and(|digits| {
        digits.len() == HEX_DIGITS && digits.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn remove_one(cache_dir: &Path, cache: &Metadata, name: &OsString, now: SystemTime) -> bool {
    let path = cache_dir.join(name);
    let own = |meta: &Metadata| meta.is_dir() && meta.uid() == cache.uid() && meta.dev() == cache.dev();
    if !fs::symlink_metadata(&path).is_ok_and(|meta| own(&meta)) {
        return false;
    }
    if path.extension().is_some() {
        return fs::remove_dir_all(&path).is_ok(); // one that an earlier start had renamed
    }
    // Held until the folder has its new name.
    let Some(_lock) = unused(&path, now) else {
        return false;
    };
    let mut gone = name.clone();
    gone.push(GONE);
    let gone = cache_dir.join(gone);
    // `remove_dir_all` does not follow links, neither here nor below.
    fs::rename(&path, &gone).is_ok() && fs::remove_dir_all(&gone).is_ok()
}

/// The folder's lock, if the folder is what Metal makes, is old enough and nobody has the lock.
fn unused(folder: &Path, now: SystemTime) -> Option<File> {
    let quiet = |meta: &Metadata| {
        meta.modified().is_ok_and(|then| now.duration_since(then).is_ok_and(|age| age >= QUIET))
    };
    if !quiet(&fs::symlink_metadata(folder).ok()?) {
        return None;
    }
    for entry in fs::read_dir(folder).ok()? {
        let entry = entry.ok()?;
        let (name, meta) = (entry.file_name(), entry.metadata().ok()?);
        let name = name.to_str()?;
        let known = if meta.is_dir() {
            FOLDERS.contains(&name) || FOLDER_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        } else {
            meta.is_file() && (name == STATE || name == STATE_LOCK)
        };
        if !known || !quiet(&meta) {
            return None;
        }
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(folder.join(STATE_LOCK))
        .ok()?;
    lock.try_lock().ok()?;
    Some(lock)
}

#[cfg(test)]
mod tests;
