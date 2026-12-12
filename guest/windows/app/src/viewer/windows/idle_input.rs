//! In place of idle-input.ps1: run once by idle.ps1 in the user's session, as that user, by the
//! session's helper, and only there can Windows say when this session last had a key or the mouse.
//! It says the seconds since then, or nothing when Windows doesn't say.

use std::io::Write;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

#[cfg(test)]
mod tests;

pub fn run() -> i32 {
    if let Some(milliseconds) = milliseconds() {
        // A line as PowerShell writes one.
        let _ = write!(std::io::stdout(), "{}\r\n", milliseconds / 1000);
    }
    0
}

/// The milliseconds since the session's last input, or None when Windows doesn't say.
fn milliseconds() -> Option<u32> {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: the structure is the size it says.
    if unsafe { GetLastInputInfo(&mut info) } == 0 {
        return None;
    }
    // SAFETY: no arguments.
    Some(since(unsafe { GetTickCount() }, info.dwTime))
}

/// Both are 32-bit tick counts that wrap, so the difference is taken in 32 bits too.
fn since(now: u32, then: u32) -> u32 {
    now.wrapping_sub(then)
}
