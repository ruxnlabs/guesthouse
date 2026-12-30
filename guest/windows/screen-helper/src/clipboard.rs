//! Sets and reads plain Unicode text on the active desktop's Windows clipboard (`CF_UNICODETEXT`).
//! Called on the `serve` thread or clipboard poller after `system::follow_input_desktop()` so the
//! clipboard belongs to the user's current interactive desktop. Never logs the clipboard contents.

use std::ptr;
use std::time::Duration;

use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};

const CF_UNICODETEXT: u32 = 13;
const OPEN_RETRIES: u32 = 10;
const OPEN_RETRY_WAIT: Duration = Duration::from_millis(10);
const MOST_CLIPBOARD_TEXT: usize = 1 << 20;

/// Suppresses echoing clipboard text that originated from the host back to the host.
#[derive(Default)]
pub struct EchoGuard {
    last_seq: u32,
    last_from_host: Option<String>,
}

impl EchoGuard {
    pub fn new(initial_seq: u32) -> Self {
        Self { last_seq: initial_seq, last_from_host: None }
    }

    /// Records text written from the host along with the clipboard sequence number after writing.
    pub fn note_from_host(&mut self, text: String, seq_after: u32) {
        self.last_seq = seq_after;
        self.last_from_host = Some(text);
    }

    /// Checks whether a newly observed clipboard sequence number should be read and sent to the host.
    pub fn should_read(&self, seq: u32) -> bool {
        seq != 0 && seq != self.last_seq
    }

    /// Records text read from the guest clipboard and returns `Some(text)` when it is not an echo.
    pub fn take_for_host(&mut self, seq: u32, text: Option<String>) -> Option<String> {
        self.last_seq = seq;
        let text = text.filter(|s| !s.is_empty() && s.len() <= MOST_CLIPBOARD_TEXT)?;
        if self.last_from_host.as_deref() == Some(text.as_str()) {
            self.last_from_host = None;
            return None;
        }
        self.last_from_host = None;
        Some(text)
    }
}

/// Returns the current desktop clipboard sequence number.
pub fn sequence_number() -> u32 {
    // SAFETY: plain query with no pointers.
    unsafe { GetClipboardSequenceNumber() }
}

/// Reads plain Unicode text from the active desktop's clipboard, if present and within size limits.
pub fn get_text() -> Result<Option<String>, String> {
    let mut opened = false;
    for attempt in 0..OPEN_RETRIES {
        // SAFETY: null HWND opens the clipboard for the current task without an owner window.
        if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
        if attempt + 1 < OPEN_RETRIES {
            std::thread::sleep(OPEN_RETRY_WAIT);
        }
    }
    if !opened {
        return Err(format!("OpenClipboard failed: {}", std::io::Error::last_os_error()));
    }
    let result = read_open_clipboard();
    // SAFETY: clipboard was opened above and must always be closed.
    unsafe { CloseClipboard() };
    result
}

fn read_open_clipboard() -> Result<Option<String>, String> {
    // SAFETY: clipboard is open on this thread; memory is only read while locked.
    unsafe {
        let hmem = GetClipboardData(CF_UNICODETEXT);
        if hmem.is_null() {
            return Ok(None);
        }
        let max_bytes = GlobalSize(hmem);
        if max_bytes < size_of::<u16>() {
            return Ok(None);
        }
        let max_units = (max_bytes / size_of::<u16>()).min(MOST_CLIPBOARD_TEXT + 1);
        let src = GlobalLock(hmem);
        if src.is_null() {
            return Err(format!("GlobalLock failed: {}", std::io::Error::last_os_error()));
        }
        let slice = std::slice::from_raw_parts(src.cast::<u16>(), max_units);
        let len = slice.iter().position(|&unit| unit == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..len]);
        GlobalUnlock(hmem);
        if text.is_empty() || text.len() > MOST_CLIPBOARD_TEXT { Ok(None) } else { Ok(Some(text)) }
    }
}

/// Replaces the Windows clipboard contents with `text` as `CF_UNICODETEXT`.
pub fn set_text(text: &str) -> Result<(), String> {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len().checked_mul(size_of::<u16>()).ok_or("clipboard text too large")?;

    let mut opened = false;
    for attempt in 0..OPEN_RETRIES {
        // SAFETY: null HWND opens the clipboard for the current task without an owner window.
        if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
        if attempt + 1 < OPEN_RETRIES {
            std::thread::sleep(OPEN_RETRY_WAIT);
        }
    }
    if !opened {
        return Err(format!("OpenClipboard failed: {}", std::io::Error::last_os_error()));
    }

    let result = write_open_clipboard(&wide, byte_len);
    // SAFETY: clipboard was opened above and must always be closed.
    unsafe { CloseClipboard() };
    result
}

fn write_open_clipboard(wide: &[u16], byte_len: usize) -> Result<(), String> {
    // SAFETY: clipboard is currently open on this thread; memory is freed on error and handed to
    // Windows on `SetClipboardData` success.
    unsafe {
        if EmptyClipboard() == 0 {
            return Err(format!("EmptyClipboard failed: {}", std::io::Error::last_os_error()));
        }
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            return Err(format!("GlobalAlloc failed: {}", std::io::Error::last_os_error()));
        }
        let dst = GlobalLock(hmem);
        if dst.is_null() {
            let err = std::io::Error::last_os_error();
            GlobalFree(hmem);
            return Err(format!("GlobalLock failed: {err}"));
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), dst.cast::<u16>(), wide.len());
        GlobalUnlock(hmem);
        if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
            let err = std::io::Error::last_os_error();
            GlobalFree(hmem);
            return Err(format!("SetClipboardData failed: {err}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_guard_suppresses_host_writes_and_forwards_guest_copies() {
        let mut guard = EchoGuard::new(10);
        assert!(!guard.should_read(10));
        assert!(!guard.should_read(0));
        assert!(guard.should_read(11));

        // Host write sets sequence and suppresses echo even if seq advances once more.
        guard.note_from_host("from host".into(), 12);
        assert!(!guard.should_read(12));
        assert!(guard.should_read(13));
        assert_eq!(guard.take_for_host(13, Some("from host".into())), None);

        // Next guest copy with new text passes through.
        assert!(guard.should_read(14));
        assert_eq!(guard.take_for_host(14, Some("from guest".into())), Some("from guest".into()));
        assert!(!guard.should_read(14));

        // Empty or oversized text is ignored.
        assert_eq!(guard.take_for_host(15, Some(String::new())), None);
        assert_eq!(guard.take_for_host(16, Some("x".repeat(MOST_CLIPBOARD_TEXT + 1))), None);
    }
}
