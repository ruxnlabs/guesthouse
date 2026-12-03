//! The window's frame, of which it draws none: the client area is the whole window, so the guest's
//! picture reaches every edge. Windows still gives it its shadow, rounded corners, snapping and the
//! taskbar's animations, as it keeps an ordinary window's style. Its edges resize it from just
//! inside ([`crate::bar::edge`]). Fullscreen takes the frame's style off and covers the window's
//! monitor, and puts both back after.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, ScreenToClient,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GWL_STYLE, GetWindowLongPtrW, GetWindowPlacement, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT,
    HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HWND_TOP, IsZoomed, NCCALCSIZE_PARAMS,
    SM_CXFRAME, SM_CXPADDEDBORDER, SM_CYFRAME, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos,
    WINDOWPLACEMENT, WM_DPICHANGED, WM_NCACTIVATE, WM_NCCALCSIZE, WM_NCHITTEST, WS_OVERLAPPEDWINDOW,
};

use super::{TOLD, client_size};
use crate::bar::{Edge, edge};

/// The window as it was before fullscreen.
#[derive(Clone, Copy)]
pub(crate) struct Restore {
    style: isize,
    placement: WINDOWPLACEMENT,
}

/// Right after the window is made: rounded corners asked for, and the frame worked out again
/// without its non-client area.
pub(super) fn prepare(window: HWND) {
    let corner = DWMWCP_ROUND;
    // SAFETY: a window attribute of this thread's window, from a value that lives for the call; and
    // the frame recalculated, which sends WM_NCCALCSIZE to `handle`.
    unsafe {
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of_val(&corner) as u32,
        );
        let _ = SetWindowPos(
            window,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

pub(crate) fn is_maximized(window: HWND) -> bool {
    // SAFETY: a plain query.
    unsafe { IsZoomed(window).as_bool() }
}

pub(crate) fn is_fullscreen() -> bool {
    TOLD.with(|told| told.fullscreen.get().is_some())
}

/// The window's DPI over 96.
pub(crate) fn scale(window: HWND) -> f32 {
    // SAFETY: a plain query.
    let dpi = unsafe { GetDpiForWindow(window) };
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

/// The frame's messages; `None` for the rest.
pub(super) fn handle(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    match message {
        WM_NCCALCSIZE if wparam.0 != 0 => {
            // The client is the whole window. Maximized, Windows puts the window's frame past the
            // monitor's edges, so the client comes in by the frame's width to stay on the monitor.
            if is_maximized(window) && !is_fullscreen() {
                // SAFETY: with wparam set, lparam is the NCCALCSIZE_PARAMS Windows passes for the call.
                let proposed = unsafe { &mut (*(lparam.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0] };
                // SAFETY: plain queries.
                let (across, down) = unsafe {
                    let dpi = GetDpiForWindow(window);
                    let padding = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                    (
                        GetSystemMetricsForDpi(SM_CXFRAME, dpi) + padding,
                        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + padding,
                    )
                };
                *proposed = RECT {
                    left: proposed.left + across,
                    top: proposed.top + down,
                    right: proposed.right - across,
                    bottom: proposed.bottom - down,
                };
            }
            Some(LRESULT(0))
        }
        WM_NCHITTEST => {
            let mut at =
                POINT { x: (lparam.0 & 0xffff) as i16 as i32, y: ((lparam.0 >> 16) & 0xffff) as i16 as i32 };
            // SAFETY: the window is this thread's.
            let _ = unsafe { ScreenToClient(window, &mut at) };
            if is_maximized(window) || is_fullscreen() {
                return Some(LRESULT(HTCLIENT as isize));
            }
            let (width, height) = client_size(window);
            let hit = match edge(at.x, at.y, width as i32, height as i32) {
                Some(Edge::Left) => HTLEFT,
                Some(Edge::Right) => HTRIGHT,
                Some(Edge::Top) => HTTOP,
                Some(Edge::Bottom) => HTBOTTOM,
                Some(Edge::TopLeft) => HTTOPLEFT,
                Some(Edge::TopRight) => HTTOPRIGHT,
                Some(Edge::BottomLeft) => HTBOTTOMLEFT,
                Some(Edge::BottomRight) => HTBOTTOMRIGHT,
                None => HTCLIENT,
            };
            Some(LRESULT(hit as isize))
        }
        // There's no frame to paint as active or not; -1 keeps Windows from painting one.
        // SAFETY: the default, told not to repaint the non-client area.
        WM_NCACTIVATE => Some(unsafe { DefWindowProcW(window, message, wparam, LPARAM(-1)) }),
        WM_DPICHANGED => {
            // SAFETY: lparam is the place Windows suggests at the new DPI, for the call.
            let suggested = unsafe { *(lparam.0 as *const RECT) };
            // SAFETY: moves this thread's window.
            let _ = unsafe {
                SetWindowPos(
                    window,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            Some(LRESULT(0))
        }
        _ => None,
    }
}

/// Into fullscreen on the window's monitor, or back to the window as it was.
pub(crate) fn toggle_fullscreen(window: HWND) {
    // SAFETY: this thread's window's style and place, read and set.
    unsafe {
        if let Some(restore) = TOLD.with(|told| told.fullscreen.take()) {
            SetWindowLongPtrW(window, GWL_STYLE, restore.style);
            let _ = SetWindowPlacement(window, &restore.placement);
            let _ = SetWindowPos(
                window,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        } else {
            let mut placement =
                WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetWindowPlacement(window, &mut placement).is_err()
                || !GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &mut monitor)
                    .as_bool()
            {
                return;
            }
            let style = GetWindowLongPtrW(window, GWL_STYLE);
            TOLD.with(|told| told.fullscreen.set(Some(Restore { style, placement })));
            SetWindowLongPtrW(window, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as isize));
            let whole = monitor.rcMonitor;
            let _ = SetWindowPos(
                window,
                Some(HWND_TOP),
                whole.left,
                whole.top,
                whole.right - whole.left,
                whole.bottom - whole.top,
                SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
    }
    TOLD.with(|told| {
        told.bar.borrow_mut().dismiss();
        told.bar_changed.set(true);
        told.settled.set(true);
    });
}
