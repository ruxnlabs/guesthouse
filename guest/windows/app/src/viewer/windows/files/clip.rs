//! Reads and writes `CF_HDROP` file lists on the active desktop's Windows clipboard.

use super::com;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::thread::sleep;
use std::time::Duration;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_HDROP;

const OPEN_RETRIES: u32 = 10;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(50);

struct Open;

impl Open {
    fn new() -> Option<Self> {
        for attempt in 0..OPEN_RETRIES {
            if attempt > 0 {
                sleep(OPEN_RETRY_DELAY);
            }
            // SAFETY: null HWND opens the clipboard without an owner window.
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                return Some(Self);
            }
        }
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: clipboard was opened by `Open::new`.
        unsafe { CloseClipboard() };
    }
}

pub(super) fn sequence_number() -> u32 {
    // SAFETY: plain query with no pointers.
    unsafe { GetClipboardSequenceNumber() }
}

/// Returns `(sequence_number, paths)` for `CF_HDROP` on the clipboard, or `None` if busy.
pub(super) fn read_files() -> Option<(u32, Vec<PathBuf>)> {
    let _open = Open::new()?;
    let seq = sequence_number();
    // SAFETY: clipboard is open on this thread; `GetClipboardData` returns a Windows-owned handle.
    let hmem = unsafe { GetClipboardData(u32::from(CF_HDROP)) };
    if hmem.is_null() {
        return Some((seq, Vec::new()));
    }
    // SAFETY: clipboard is open and `hmem` is a valid `CF_HDROP` handle.
    let paths = unsafe { com::hdrop_paths(hmem) };
    Some((seq, paths))
}

/// Replaces the clipboard with `paths` as `CF_HDROP` and returns the new sequence number.
pub(super) fn write_files(paths: &[PathBuf]) -> Option<u32> {
    let bytes = com::drop_files_bytes(paths);
    let open = Open::new()?;
    // SAFETY: clipboard is open; on `SetClipboardData` success Windows owns `hmem`.
    unsafe {
        if EmptyClipboard() == 0 {
            return None;
        }
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        if hmem.is_null() {
            return None;
        }
        let dst = GlobalLock(hmem) as *mut u8;
        if dst.is_null() {
            GlobalFree(hmem);
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        GlobalUnlock(hmem);
        if SetClipboardData(u32::from(CF_HDROP), hmem).is_null() {
            GlobalFree(hmem);
            return None;
        }
    }
    drop(open);
    Some(sequence_number())
}
