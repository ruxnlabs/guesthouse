//! The clipboard's text through Windows' own calls, as Windows Forms' Clipboard.GetText and SetText
//! have it: Unicode text, and ten more tries a tenth of a second apart while another program has the
//! clipboard open.

use std::ptr::null_mut;
use std::thread::sleep;
use std::time::Duration;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};

/// CF_UNICODETEXT in winuser.h.
const UNICODE_TEXT: u32 = 13;
const RETRIES: u32 = 10;
const RETRY_DELAY: Duration = Duration::from_millis(100);

pub struct Clipboard;

/// The clipboard, open to this program until dropped.
struct Open;

impl Open {
    fn new() -> Option<Self> {
        for tried in 0..=RETRIES {
            if tried > 0 {
                sleep(RETRY_DELAY);
            }
            // SAFETY: no owner window, so Windows sends this program no clipboard messages.
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                return Some(Open);
            }
        }
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this program has the clipboard open.
        unsafe { CloseClipboard() };
    }
}

impl super::Text for Clipboard {
    fn get(&mut self) -> Option<String> {
        let _open = Open::new()?;
        // SAFETY: the clipboard is open; the memory is read only while locked, and no further than
        // its size.
        unsafe {
            let memory = GetClipboardData(UNICODE_TEXT);
            if memory.is_null() {
                return Some(String::new());
            }
            let units = GlobalSize(memory) / 2;
            let start = GlobalLock(memory) as *const u16;
            if start.is_null() {
                return Some(String::new());
            }
            let all = std::slice::from_raw_parts(start, units);
            let text =
                String::from_utf16_lossy(&all[..all.iter().position(|&unit| unit == 0).unwrap_or(units)]);
            GlobalUnlock(memory);
            Some(text)
        }
    }

    fn set(&mut self, text: &str) -> bool {
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let Some(_open) = Open::new() else { return false };
        // SAFETY: the clipboard is open; the memory is written only while locked, and no further than
        // was allocated. Once set, it is Windows'.
        unsafe {
            if EmptyClipboard() == 0 {
                return false;
            }
            let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2);
            if memory.is_null() {
                return false;
            }
            let start = GlobalLock(memory) as *mut u16;
            if start.is_null() {
                GlobalFree(memory);
                return false;
            }
            start.copy_from_nonoverlapping(units.as_ptr(), units.len());
            GlobalUnlock(memory);
            if SetClipboardData(UNICODE_TEXT, memory).is_null() {
                GlobalFree(memory);
                return false;
            }
        }
        true
    }
}
