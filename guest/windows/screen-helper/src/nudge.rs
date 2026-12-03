//! Has Windows give the display driver frames when nothing on the screen is changing. The driver
//! asks the viewer for its ring on one frame and fills it on a later one, and Windows gives an
//! indirect display a frame only when something changes; a still desktop, and above all a still
//! sign-in screen or UAC prompt, left a viewer waiting for a picture for ever (seen 2026-12-03:
//! asking every window to redraw gives no frame there). So a one-pixel window in the corner of the
//! driver's monitor, on the desktop that takes input, is shown and hidden for a short while: each
//! change is a frame.

use std::time::Duration;

use windows_sys::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, ShowWindow, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::{display, system};

/// How many times the pixel changes, and how long between: three seconds in all, which covers the
/// viewer making the ring after a mode has been set.
const CHANGES: u32 = 30;
const BETWEEN: Duration = Duration::from_millis(100);

/// Starts a few seconds of frames, on a thread of its own (it makes a window, so it can't be a
/// thread that follows the input desktop afterwards).
pub fn frames_soon() {
    std::thread::spawn(|| {
        // Before any window: a thread with a window can't change desktops.
        system::follow_input_desktop();
        let (left, top) = display::our_monitor().map_or((0, 0), |(monitor, _)| (monitor.left, monitor.top));
        let class: Vec<u16> = "GuesthouseNudge".encode_utf16().chain([0]).collect();
        // SAFETY: a window class and a window of this thread's own, its messages taken here, and
        // the window destroyed before the thread ends. Registering the class again fails harmlessly.
        unsafe {
            let mut described: WNDCLASSW = std::mem::zeroed();
            described.lpfnWndProc = Some(DefWindowProcW);
            described.lpszClassName = class.as_ptr();
            described.hbrBackground = GetStockObject(BLACK_BRUSH);
            RegisterClassW(&described);
            let window = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                left,
                top,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if window.is_null() {
                return;
            }
            for change in 0..CHANGES {
                ShowWindow(window, if change % 2 == 0 { SW_SHOWNOACTIVATE } else { SW_HIDE });
                let mut message: MSG = std::mem::zeroed();
                while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
                std::thread::sleep(BETWEEN);
            }
            DestroyWindow(window);
        }
    });
}
