//! A small JSON file written in one step: the text goes to a file of its own beside it, whose name
//! starts with the file's and ends in `.new`. Once it is on the drive it is renamed over the file, so a
//! crash or a power cut leaves the old file or the new one and never half of either. Each write has a
//! new file nobody else writes, so of two at once the later one stays, whole. The text is pretty JSON
//! with a line end after it.
//!
//! The Linux host writes its machine files, task files, `setup.json` and the rest this way, through
//! `settings::write_json` in `app-core`.

use crate::json_text;
use serde::Serialize;
use std::any::Any;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

/// Tells the new files of one process apart, as the process's number does those of several.
static WRITES: AtomicU64 = AtomicU64::new(0);

/// What a drive that can't be told to put a file down answers, as some network ones do, macOS' for its
/// own full sync too: ENODEV, EINVAL and ENOTTY, then ENOTSUP on macOS and on Linux.
const CANNOT_SYNC: [i32; 5] = [19, 22, 25, 45, 95];

/// Replaces the file in one step, so a crash can't leave half of it.
///
/// A value JSON can't hold fails before anything is made, with serde_json's words for why. The
/// folder is made if it isn't there. A write that fails leaves the old file and nothing beside it.
/// A `Value` or a `Map` has its keys written in order of name (`json_text`), a struct in the order
/// of its fields.
pub fn write_json<T: Serialize + Any>(path: &Path, fields: &T) -> io::Result<()> {
    write_json_bounded(path, fields, usize::MAX)
}

/// The same, with a look at the new file, by the name it has beside the old one, before it takes its place.
/// Whoever holds a lock on the old one can take one on the new one there, before anybody else finds it.
pub fn write_json_ready<T: Serialize + Any>(
    path: &Path,
    fields: &T,
    ready: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    write(path, fields, usize::MAX, ready)
}

/// Check the final on-disk length, including the newline, before replacing the old file.
pub fn write_json_bounded<T: Serialize + Any>(path: &Path, fields: &T, max_bytes: usize) -> io::Result<()> {
    write(path, fields, max_bytes, |_| Ok(()))
}

fn write<T: Serialize + Any>(
    path: &Path,
    fields: &T,
    max_bytes: usize,
    ready: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let text = match json_text::loose(fields) {
        Some(value) => json_text::pretty(&value),
        None => serde_json::to_string_pretty(fields).map_err(|error| io::Error::other(error.to_string()))?,
    };
    if text.len() >= max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("JSON exceeds {max_bytes} bytes")));
    }
    replace(path, &(text + "\n"), ready)
}

/// The same for a text that is no JSON, just as it is.
pub fn write_text(path: &Path, text: &str) -> io::Result<()> {
    replace(path, text, |_| Ok(()))
}

fn replace(path: &Path, text: &str, ready: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
    let (new, file) = new_beside(path)?;
    let done = fill(file, text).and_then(|()| ready(&new)).and_then(|()| fs::rename(&new, path));
    done.inspect_err(|_| {
        let _ = fs::remove_file(&new);
    })
}

/// A new, empty file beside `path` that only this write has. One a crash left has its name still, and is
/// passed over.
fn new_beside(path: &Path) -> io::Result<(PathBuf, File)> {
    loop {
        let number = WRITES.fetch_add(1, Ordering::Relaxed);
        let new = with_suffix(path, &format!(".{}-{number}.new", process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&new) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            opened => return Ok((new, opened?)),
        }
    }
}

/// Whether `name` is of a new file for one called `of`, as a crash leaves it.
pub fn is_unfinished(name: &str, of: &str) -> bool {
    let word = name.strip_prefix(of).and_then(|rest| rest.strip_prefix('.')?.strip_suffix(".new"));
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    word.and_then(|word| word.split_once('-')).is_some_and(|(id, number)| is_number(id) && is_number(number))
}

/// Closed at the end, as Windows renames no file that is open to write.
fn fill(mut file: File, text: &str) -> io::Result<()> {
    file.write_all(text.as_bytes())?;
    match file.sync_all() {
        Err(error) if cannot_sync(&error) => Ok(()),
        synced => synced,
    }
}

fn cannot_sync(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
        || cfg!(unix) && error.raw_os_error().is_some_and(|code| CANNOT_SYNC.contains(&code))
}

pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut text = path.as_os_str().to_owned();
    text.push(suffix);
    text.into()
}

#[cfg(test)]
mod tests;
