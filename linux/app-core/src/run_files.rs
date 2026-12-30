//! Which files in a run folder are a run's own logs, and whose run it was.
//!
//! Slots are shared between machines, and a start doesn't clear every file an earlier run left, so a
//! run's files are the ones on this list that changed at or after its note was written. The note,
//! `MACHINE_NOTE`, names the machine.

use crate::daemon;
use crate::vm_args::{self, INSTALL_LOG, LOGCAT_FILE};
use crate::vm_host::MACHINE_NOTE;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Native `swtpm`'s own log sits in its isolated `<run>/tpm/` subfolder.
pub const NATIVE_SWTPM_LOG: &str = "tpm/swtpm.log";

/// What the host's side of a run leaves: the daemon's output and QEMU's, QEMU's own log, the TPM's,
/// the Linux GPU device's calls, and the small notes the app and the daemon leave for the machine's
/// row (written in daemon/src/display_note.rs, daemon/src/gpu_note.rs, actions/ubuntu.rs and
/// actions/desktop.rs). The jail's note is the app's own, in its notes folder: see `jailing.rs`.
pub const HOST_LOGS: [&str; 24] = [
    daemon::OUTPUT_FILE,
    vm_args::OUTPUT_FILE,
    "qemu.log",
    "swtpm.log",
    NATIVE_SWTPM_LOG,
    "calls.log",
    "bus-net.log",
    crate::native_vmm::BUS_BRIDGE_LOG,
    "bus-audio.log",
    "bus-fs.log",
    "bus-usb.log",
    crate::native_vmm::BUS_SWTPM_LOG,
    // The same logs of a run that an earlier version started.
    "kosm-net.log",
    "kosm-bridge.log",
    "kosm-audio.log",
    "kosm-fs.log",
    "kosm-usb.log",
    "kosm-swtpm.log",
    crate::native_vmm::VIRGL_WORKER_LOG,
    crate::native_vmm::NVFWD_WORKER_LOG,
    "display-ring",
    "gpu-stopped",
    "gpu-off-reason",
    "guesthouse-boots",
];
/// The logs a start keeps from the run before, in vm_host/local.rs.
pub const KEPT_HOST_LOGS: [&str; 3] = [daemon::OUTPUT_FILE, vm_args::OUTPUT_FILE, "qemu.log"];
/// What the guest wrote to its serial port.
pub const GUEST_SERIAL: &str = "serial.log";
/// What an Ubuntu install wrote to its serial port.
pub const INSTALL_SERIAL: &str = INSTALL_LOG;
/// What Android's logcat wrote to its second console: errors and crashes, from every app.
pub const GUEST_LOGCAT: &str = LOGCAT_FILE;
/// The suffix of the logs kept from the run before.
pub const KEPT_SUFFIX: &str = ".1";

/// The machine a note names and when it was written, which is when that run started.
pub fn noted_run(folder: &Path, note: &str) -> Option<(String, SystemTime)> {
    let path = crate::paths::notes_beside(folder).join(note);
    let id = fs::read_to_string(&path).ok()?.trim().to_owned();
    (!id.is_empty()).then_some(id).zip(modified(&path))
}

/// Writes a machine note beside `folder` as a run leaves it, for a test.
#[cfg(test)]
pub fn plant_note(folder: &Path, note: &str, text: &str) {
    let notes = crate::paths::notes_beside(folder);
    fs::create_dir_all(&notes).unwrap();
    fs::write(notes.join(note), text).unwrap();
}

/// When this machine's current run in the folder started, if the folder's run is this machine's.
pub fn run_of(folder: &Path, id: &str) -> Option<SystemTime> {
    noted_run(folder, MACHINE_NOTE).filter(|(noted, _)| noted == id).map(|(_, since)| since)
}

/// When this machine's run before the current one started, if the kept logs are this machine's.
pub fn kept_run_of(folder: &Path, id: &str) -> Option<SystemTime> {
    let note = format!("{MACHINE_NOTE}{KEPT_SUFFIX}");
    noted_run(folder, &note).filter(|(noted, _)| noted == id).map(|(_, since)| since)
}

/// Each of these files, with `suffix` added, that is there and changed at or after `since`.
/// Subdirectories under `folder` (such as `tpm/swtpm.log`) are checked without following any link.
pub fn files_since(folder: &Path, names: &[&str], suffix: &str, since: SystemTime) -> Vec<(String, PathBuf)> {
    names
        .iter()
        .map(|name| format!("{name}{suffix}"))
        .filter(|name| modified_in(folder, name).is_some_and(|changed| changed >= since))
        .map(|name| {
            let path = folder.join(&name);
            (name, path)
        })
        .collect()
}

fn modified_in(folder: &Path, rel: &str) -> Option<SystemTime> {
    let file = open_run_file_in(folder, rel).ok()?;
    file.metadata().ok()?.modified().ok()
}

/// When the file was last changed, if it's a plain file and not a link.
pub fn modified(path: &Path) -> Option<SystemTime> {
    let metadata = fs::symlink_metadata(path).ok()?;
    metadata.is_file().then(|| metadata.modified().ok()).flatten()
}

/// Opens a file at relative path `rel` inside `folder`, refusing symlinks at every path component
/// and accepting only a plain file.
pub fn open_run_file_in(folder: &Path, rel: &str) -> std::io::Result<fs::File> {
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::path::Component;

    let parts: Vec<&std::ffi::OsStr> = Path::new(rel)
        .components()
        .map(|c| match c {
            Component::Normal(part) => Ok(part),
            _ => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid run file path")),
        })
        .collect::<std::io::Result<_>>()?;
    let (file_name, dirs) = parts
        .split_last()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty run file path"))?;
    let mut dir = open(folder, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
    for part in dirs {
        dir = openat(
            &dir,
            *part,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
    }
    let fd = openat(
        &dir,
        *file_name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = fs::File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a plain file"));
    }
    Ok(file)
}

/// Opens a file of a run folder to read, following no link and only if it's a plain file. A jailed
/// process writes in a run folder, and what it leaves there is only ever its own file.
pub fn open_run_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a plain file"));
    }
    Ok(file)
}

/// A moment as a reader would want it.
pub fn local_time(moment: SystemTime) -> String {
    // A file's time that jiff can't hold is no real time, so it reads as the start of 1970.
    let moment = Timestamp::try_from(moment).unwrap_or(Timestamp::UNIX_EPOCH);
    moment.to_zoned_datetime(TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string()
}
