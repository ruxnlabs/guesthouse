//! Multi-monitor window placement helpers targeting the monitor under the user's cursor.

use gpui::{App, Bounds, DisplayId, Pixels, Size};

#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Monitor work area rectangle in physical screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkAreaPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl WorkAreaPx {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(1)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(1)
    }
}

/// Computes `(x, y, width, height)` in physical pixels centered within `work` for a logical window size.
pub fn compute_centered_rect(
    work: WorkAreaPx,
    scale: f32,
    logical_w: f32,
    logical_h: f32,
) -> (i32, i32, i32, i32) {
    let safe_scale = if scale.is_finite() {
        scale.clamp(0.5, 4.0)
    } else {
        1.0
    };
    let work_w = work.width();
    let work_h = work.height();

    let max_w = ((work_w as f32) * 0.92).round() as i32;
    let max_h = ((work_h as f32) * 0.92).round() as i32;
    let min_w = 320.min(work_w);
    let min_h = 240.min(work_h);

    let raw_w = (logical_w.max(1.0) * safe_scale).round() as i32;
    let raw_h = (logical_h.max(1.0) * safe_scale).round() as i32;

    let w = raw_w.clamp(min_w, max_w.max(min_w)).min(work_w);
    let h = raw_h.clamp(min_h, max_h.max(min_h)).min(work_h);

    let x = work.left + (work_w - w) / 2;
    let y = work.top + (work_h - h) / 2;
    (x, y, w, h)
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
struct CursorMonitorInfo {
    monitor_left: i32,
    monitor_top: i32,
    work: WorkAreaPx,
    scale: f32,
}

#[cfg(windows)]
fn query_cursor_monitor() -> Option<CursorMonitorInfo> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    // SAFETY: Plain Win32 structs and handles queried for the current cursor monitor.
    unsafe {
        let mut cursor = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut cursor) == 0 {
            return None;
        }
        let hmon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        if hmon.is_null() {
            return None;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut info) == 0 {
            return None;
        }
        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        let scale = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) == 0
            && dpi_x >= 48
        {
            dpi_x as f32 / 96.0
        } else {
            1.0
        };
        Some(CursorMonitorInfo {
            monitor_left: info.rcMonitor.left,
            monitor_top: info.rcMonitor.top,
            work: WorkAreaPx {
                left: info.rcWork.left,
                top: info.rcWork.top,
                right: info.rcWork.right,
                bottom: info.rcWork.bottom,
            },
            scale,
        })
    }
}

/// Picks the display under the cursor (on Windows) and returns centered, work-area-clamped bounds.
pub fn centered_window_bounds(
    logical_size: Size<Pixels>,
    cx: &App,
) -> (Option<DisplayId>, Bounds<Pixels>) {
    #[cfg(windows)]
    if let Some(info) = query_cursor_monitor() {
        let target_origin_x = info.monitor_left as f32 / info.scale;
        let target_origin_y = info.monitor_top as f32 / info.scale;
        let display_id = cx
            .displays()
            .into_iter()
            .min_by(|a, b| {
                let da = (f32::from(a.bounds().origin.x) - target_origin_x).powi(2)
                    + (f32::from(a.bounds().origin.y) - target_origin_y).powi(2);
                let db = (f32::from(b.bounds().origin.x) - target_origin_x).powi(2)
                    + (f32::from(b.bounds().origin.y) - target_origin_y).powi(2);
                da.total_cmp(&db)
            })
            .map(|d| d.id());

        let max_logical_w = (info.work.width() as f32 * 0.92) / info.scale;
        let max_logical_h = (info.work.height() as f32 * 0.92) / info.scale;
        let clamped = Size::new(
            gpui::px(f32::from(logical_size.width).min(max_logical_w).max(320.0)),
            gpui::px(f32::from(logical_size.height).min(max_logical_h).max(240.0)),
        );
        return (display_id, Bounds::centered(display_id, clamped, cx));
    }

    (None, Bounds::centered(None, logical_size, cx))
}

/// Moves and sizes a newly created GPUI window to the centered rect on the cursor's active monitor.
pub fn place_window_centered_on_cursor_monitor(
    window: &gpui::Window,
    logical_w: f32,
    logical_h: f32,
) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{HWND, RECT};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowRect, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos,
        };

        let Some(info) = query_cursor_monitor() else {
            return;
        };
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return;
        };
        let hwnd = win32.hwnd.get() as HWND;
        let (x, y, w, h) = compute_centered_rect(info.work, info.scale, logical_w, logical_h);

        // SAFETY: `hwnd` is a live window handle owned by this thread.
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let mut got: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut got) != 0
                && (got.left != x
                    || got.top != y
                    || (got.right - got.left) != w
                    || (got.bottom - got.top) != h)
            {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    #[cfg(not(windows))]
    {
        let _ = (window, logical_w, logical_h);
    }
}

#[cfg(test)]
mod tests {
    use super::{WorkAreaPx, compute_centered_rect};

    #[test]
    fn centers_on_negative_multi_monitor_coordinates() {
        let display2 = WorkAreaPx {
            left: -3840,
            top: 0,
            right: 0,
            bottom: 2102,
        };
        let (x, y, w, h) = compute_centered_rect(display2, 1.5, 1160.0, 740.0);
        assert_eq!(w, 1740);
        assert_eq!(h, 1110);
        assert_eq!(x, -3840 + (3840 - 1740) / 2);
        assert_eq!(y, (2102 - 1110) / 2);
    }

    #[test]
    fn centers_on_negative_x_and_y_display() {
        let display3 = WorkAreaPx {
            left: -7680,
            top: -2030,
            right: -3840,
            bottom: 72,
        };
        let (x, y, w, h) = compute_centered_rect(display3, 2.0, 720.0, 680.0);
        assert_eq!(w, 1440);
        assert_eq!(h, 1360);
        assert_eq!(x, -7680 + (3840 - 1440) / 2);
        assert_eq!(y, -2030 + (2102 - 1360) / 2);
    }

    #[test]
    fn clamps_to_small_work_area() {
        let small = WorkAreaPx {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 700,
        };
        let (x, y, w, h) = compute_centered_rect(small, 1.0, 1160.0, 740.0);
        assert_eq!(w, 920);
        assert_eq!(h, 644);
        assert!(x >= small.left && x + w <= small.right);
        assert!(y >= small.top && y + h <= small.bottom);
    }
}
