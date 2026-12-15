// SPDX-License-Identifier: GPL-2.0-or-later
//! Volatile Windows mapping status. Never interpret guest text as a path or a preference.

use rustix::fs::OFlags;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

pub const STATUS: &str = "share.drive";

fn letter(report: &[u8]) -> Option<char> {
    match report {
        [b'1', b':', drive @ b'A'..=b'Z'] => Some(char::from(*drive)),
        _ => None,
    }
}

// Neither the UI nor a server worker should wait on a pipe or follow a replaced status file.
fn status_file(path: &Path, write: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(write)
        .write(write)
        .read(!write)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

pub(crate) fn record(path: &Path, report: &[u8; 3]) -> io::Result<u16> {
    if letter(report).is_none() {
        return Ok(400);
    }
    let mut file = status_file(path, true)?;
    file.write_all(report)?;
    Ok(204)
}

/// The mapping task reports once a minute. Don't keep showing a logged-out user's drive.
pub fn current(run_dir: &Path) -> Option<char> {
    let file = status_file(&run_dir.join(STATUS), false).ok()?;
    if file.metadata().ok()?.modified().ok()?.elapsed().ok()? > Duration::from_secs(150) {
        return None;
    }
    let mut report = Vec::new();
    file.take(4).read_to_end(&mut report).ok()?;
    letter(&report)
}
