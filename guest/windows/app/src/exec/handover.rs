//! How the agent comes to have a handle of the folder that a copy into the guest writes in, and how it hands
//! that to the worker that cleans up. Every process has its own numbers for handles, so one is only good
//! in another after Windows made it a copy there.
//!
//! The agent is SYSTEM, and a handle has the rights that it was opened with, whoever uses it. So each copy
//! has the rights of the first one, which the user's own worker opened to go through the folder and no more.
//! The agent asks Windows whether it is a folder's, and otherwise only keeps it. What a worker does in the
//! folder is checked by Windows against the worker's own token.

use super::copy::Refusal;
use super::job::done;
use super::place::{Kind, kind_of};
use super::settle::{BoundedCheck, HANDLE_CHECK_FOR, MOST_STUCK_CHECKS};
use std::io::{Error, ErrorKind, Result};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null_mut, without_provenance_mut};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, GetHandleInformation, HANDLE};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

static CHECKS: OnceLock<BoundedCheck> = OnceLock::new();

fn checks() -> &'static BoundedCheck {
    CHECKS.get_or_init(|| BoundedCheck::new(MOST_STUCK_CHECKS))
}

/// The number of an open handle in this process, for a process that may take or was given it.
pub fn number_of(handle: &OwnedHandle) -> u64 {
    handle.as_raw_handle().addr() as u64
}

/// Makes `to` a handle of its own for what `handle` is in `from`, with the same rights. None of `to`'s
/// children inherits it.
///
/// # Safety
///
/// `from` and `to` are open handles of processes, or this process's stand-in for one.
unsafe fn duplicate(from: HANDLE, handle: HANDLE, to: HANDLE) -> Result<HANDLE> {
    let mut made: HANDLE = null_mut();
    // SAFETY: the processes are as the caller promises, and the new handle's number is written during the
    // call. A `handle` that is none in `from` makes the call fail and does nothing else.
    done(unsafe { DuplicateHandle(from, handle, to, &mut made, 0, 0, DUPLICATE_SAME_ACCESS) })?;
    Ok(made)
}

/// Gets a handle for the folder that is open in another process by this number. It is an error if anything
/// else is, or if Windows does not answer within the time limit, as the number is only the other process's
/// word.
///
/// # Safety
///
/// `process` is an open handle of a process, or this process's stand-in for itself.
pub unsafe fn take_folder(process: HANDLE, number: u64) -> Result<OwnedHandle> {
    // SAFETY: forwarded to `take_folder_within` with the same precondition on `process`.
    unsafe { take_folder_within(process, number, HANDLE_CHECK_FOR) }
}

/// Same as [`take_folder`], with an explicit time limit for checking the handle.
///
/// # Safety
///
/// `process` is an open handle of a process, or this process's stand-in for itself.
pub unsafe fn take_folder_within(process: HANDLE, number: u64, within: Duration) -> Result<OwnedHandle> {
    let checks = checks();
    if checks.is_full() {
        return Err(Error::new(ErrorKind::TimedOut, "too many folder handle checks are already stuck"));
    }
    // SAFETY: the process is as the caller promises, and the other is this one, whose stand-in is always
    // good.
    let made = unsafe { duplicate(process, handle_of(number)?, GetCurrentProcess()) }?;
    // SAFETY: Windows has just made this handle for this process, and nobody else has it.
    let folder = unsafe { OwnedHandle::from_raw_handle(made) };
    let (folder, kind) = checks.run(folder, within, kind_of, cancel_thread_io)?;
    match kind {
        Kind::Folder => Ok(folder),
        _ => Err(Error::other("it is no folder's")),
    }
}

fn cancel_thread_io(thread: &thread::JoinHandle<()>) {
    // SAFETY: `thread` is still owned by the caller, so its OS thread handle is open for the call.
    let _ = unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
}

/// Gives another process a handle for the folder, and says which number it has there. It goes with that
/// process if nobody there closes it.
///
/// # Safety
///
/// `process` is an open handle of a process, or this process's stand-in for itself.
pub unsafe fn give_folder(folder: &OwnedHandle, process: HANDLE) -> Result<u64> {
    // SAFETY: the process is as the caller promises, and the other is this one.
    let made = unsafe { duplicate(GetCurrentProcess(), folder.as_raw_handle(), process) }?;
    Ok(made.addr() as u64)
}

/// Takes over the folder that this process was given by [`give_folder`].
///
/// # Safety
///
/// The number is one that whoever is SYSTEM gave this process with it, and it was taken over by nobody yet.
pub unsafe fn given_folder(number: u64) -> std::result::Result<OwnedHandle, Refusal> {
    let refused =
        |error: Error| Refusal::new(format!("the unfinished file's folder can't be opened: {error}"));
    let handle = handle_of(number).map_err(refused)?;
    let mut flags = 0;
    // SAFETY: it says of any number whether it is an open handle, and the flags are written during the call.
    done(unsafe { GetHandleInformation(handle, &mut flags) }).map_err(refused)?;
    // SAFETY: it is open, and by the caller's promise it is this function's to own.
    let folder = unsafe { OwnedHandle::from_raw_handle(handle) };
    match kind_of(&folder).map_err(refused)? {
        Kind::Folder => Ok(folder),
        _ => Err(refused(Error::other("it is no folder's"))),
    }
}

fn handle_of(number: u64) -> Result<HANDLE> {
    let number = usize::try_from(number).map_err(Error::other)?;
    Ok(without_provenance_mut(number))
}

#[cfg(test)]
#[path = "handover_tests.rs"]
mod tests;
