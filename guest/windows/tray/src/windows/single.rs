//! One app in each session. A mutex in the session's own namespace says whether one runs already; if
//! it does, its tray window is asked to open its window, and this one ends.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, FindWindowExW, HWND_MESSAGE, PostMessageW,
};

use super::tray::{CLASS, open_message};
use super::wide;

/// `Local\` is this session's namespace: another user's session has its own app.
const MUTEX: &str = r"Local\GuesthouseGuestApp";

/// Held while the app runs.
pub struct Instance(HANDLE);

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: made by `claim`, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// This session's app, or None when another has it, which is then asked to open its window.
pub fn claim() -> Option<Instance> {
    let name = wide(MUTEX);
    // SAFETY: the name ends with a nul; the handle is closed by `Instance`.
    let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
    // SAFETY: straight after the call.
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if handle.is_null() {
        // No mutex at all: run, rather than not at all.
        return Some(Instance(handle));
    }
    if !existed {
        return Some(Instance(handle));
    }
    // SAFETY: made above.
    unsafe { CloseHandle(handle) };
    wake_the_other();
    None
}

/// Asks the running app to bring its window up, letting it come to the front: Windows lets only the
/// program the person just started do that, unless it passes the right on.
fn wake_the_other() {
    let class = wide(CLASS);
    // The other may still be starting: its tray window comes a moment after its mutex.
    for _ in 0..20 {
        // SAFETY: the class ends with a nul; message-only windows are searched under HWND_MESSAGE.
        let other = unsafe { FindWindowExW(HWND_MESSAGE, null_mut(), class.as_ptr(), null()) };
        if !other.is_null() {
            // SAFETY: a window handle Windows just gave; a gone window makes the post fail, no more.
            unsafe {
                AllowSetForegroundWindow(ASFW_ANY);
                PostMessageW(other, open_message(), 0, 0);
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
