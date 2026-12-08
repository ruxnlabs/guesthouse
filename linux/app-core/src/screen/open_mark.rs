//! The mark a machine's screen holds for as long as it runs: an exclusive lock on a file of the
//! machine's in the app's runtime folder, with the screen's process id written in it. The lock is the
//! operating system's, so it goes with the process however the process ends, and a file that names a
//! process is only believed while its lock is held.
//!
//! This is not the screen's mark in the run folder (`app_windows::modes::ScreenMark`), which keeps the
//! app windows viewer out while the screen has the machine's frames: a screen can be open before its
//! machine has a slot, while it starts.

use crate::context::{Context, make_private_folder};
use crate::failure::Result;
use guesthouse_daemon::slot::Slot;
use rustix::fs::{FlockOperation, flock};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FOLDER: &str = "screens";
const EXTENSION: &str = ".lock";
const PRIVATE: u32 = 0o600;
/// A look at the lock holds it shared for an instant, so a lock found taken is tried again.
const TRIES: u32 = 5;
const TRY_AGAIN: Duration = Duration::from_millis(60);
/// How long a screen that was asked to close has to let go, saving its picture on the way.
pub const CLOSE_WAIT: Duration = Duration::from_secs(10);
const CLOSE_LOOK: Duration = Duration::from_millis(100);

/// Held by a machine's screen for as long as it runs.
pub struct OpenMark(#[allow(dead_code)] File);

/// The mark's file for the machine with this id.
pub fn mark_file(context: &Context, machine_id: &str) -> PathBuf {
    context.paths.runtime.join(FOLDER).join(format!("{machine_id}{EXTENSION}"))
}

fn open(file: &Path) -> io::Result<File> {
    if let Some(folder) = file.parent() {
        make_private_folder(folder)?;
    }
    OpenOptions::new().create(true).truncate(false).write(true).mode(PRIVATE).open(file)
}

/// Takes the mark for this process, with its id written in it, or says `None` if another process
/// has it.
pub fn take(context: &Context, machine_id: &str) -> io::Result<Option<OpenMark>> {
    let file = open(&mark_file(context, machine_id))?;
    for time in 0..TRIES {
        if time > 0 {
            std::thread::sleep(TRY_AGAIN);
        }
        if flock(&file, FlockOperation::NonBlockingLockExclusive).is_ok() {
            file.set_len(0)?;
            (&file).write_all(std::process::id().to_string().as_bytes())?;
            return Ok(Some(OpenMark(file)));
        }
    }
    Ok(None)
}

/// Whether the machine's screen is open now.
pub fn is_open(context: &Context, machine_id: &str) -> bool {
    let file = mark_file(context, machine_id);
    file.exists()
        && open(&file).is_ok_and(|file| flock(&file, FlockOperation::NonBlockingLockShared).is_err())
}

/// What the process the mark names is: the system's `processes` (its /proc) says what it runs. A
/// process id from a file is not signalled on its word alone.
#[derive(Debug, PartialEq, Eq)]
enum Named {
    /// The machine's screen: the screen's program with the machine as its one word.
    Screen(u32),
    /// The screen's program as app windows (`--app-windows`, `--app`): never a screen to close.
    AppWindows,
    Other,
}

fn named(processes: &Path, file: &Path) -> Named {
    let Some(pid) = std::fs::read_to_string(file).ok().and_then(|text| text.trim().parse::<u32>().ok())
    else {
        return Named::Other;
    };
    let Ok(cmdline) = std::fs::read(processes.join(pid.to_string()).join("cmdline")) else {
        return Named::Other;
    };
    let mut words = cmdline.split(|byte| *byte == 0);
    let program = words.next().and_then(|word| std::str::from_utf8(word).ok()).map(Path::new);
    // A no-HDR twin, or a build run from where it was built, has a name of its own after it.
    let screens_program = program
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(super::PROGRAM));
    if !screens_program {
        return Named::Other;
    }
    match words.next() {
        Some(word) if word.starts_with(b"--") => Named::AppWindows,
        _ => Named::Screen(pid),
    }
}

/// Asks the machine's screen to close, as the app windows are about to show the machine, and waits
/// until it has, for [`CLOSE_WAIT`] at most. The screen takes SIGTERM as its window's close button.
/// Whether there was a screen to close. The app windows viewer is never asked: a program opened while
/// it runs goes to it.
pub fn ask_to_close(context: &Context, machine_id: &str) -> Result<bool> {
    ask_to_close_with(context, machine_id, &super::super::app_windows::modes::terminate, CLOSE_WAIT)
}

/// Before a program opens in the machine's app windows (the Apps tab's Open, its switch): the
/// machine's screen is closed, as a screen and app windows can't both show it, and nothing else. With
/// the app windows viewer already showing the machine (it holds its lock in `slot`) there is no
/// screen, and nothing is closed: the program is handed to that viewer. Whether a screen was closed.
pub fn close_screen_for_app_windows(context: &Context, machine_id: &str, slot: Option<Slot>) -> Result<bool> {
    close_screen_for_app_windows_with(
        context,
        machine_id,
        slot,
        &super::super::app_windows::modes::terminate,
        CLOSE_WAIT,
    )
}

pub(super) fn close_screen_for_app_windows_with(
    context: &Context,
    machine_id: &str,
    slot: Option<Slot>,
    terminate: &dyn Fn(u32) -> io::Result<()>,
    wait: Duration,
) -> Result<bool> {
    if let Some(slot) = slot
        && crate::app_windows::viewer_lock::held(context, slot)?
    {
        return Ok(false);
    }
    ask_to_close_with(context, machine_id, terminate, wait)
}

pub(super) fn ask_to_close_with(
    context: &Context,
    machine_id: &str,
    terminate: &dyn Fn(u32) -> io::Result<()>,
    wait: Duration,
) -> Result<bool> {
    if !is_open(context, machine_id) {
        return Ok(false);
    }
    let file = mark_file(context, machine_id);
    match named(&context.processes, &file) {
        Named::Screen(pid) => terminate(pid)?,
        Named::AppWindows => return Ok(false),
        Named::Other => {}
    }
    let until = Instant::now() + wait;
    while is_open(context, machine_id) {
        if Instant::now() >= until {
            return Err(crate::failure::Failure("The machine's screen did not close.".to_owned()));
        }
        std::thread::sleep(CLOSE_LOOK);
    }
    Ok(true)
}
