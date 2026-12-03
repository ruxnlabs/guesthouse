//! The viewer's window: its shared state with the frame loop ([`TOLD`]), its making, its procedure
//! (input to the guest, the cursor, the size settling) and its message pump. The frame loop that
//! draws into it is [`crate::viewer`].

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ScreenToClient, ValidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DispatchMessageW, GetClientRect, IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage,
    RegisterClassExW, SIZE_MAXIMIZED, SIZE_MINIMIZED, TranslateMessage, WINDOW_EX_STYLE, WM_DESTROY,
    WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_PAINT, WM_QUIT, WM_SIZE, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, HCURSOR, HTCLIENT, SetCursor, SetForegroundWindow, WM_KILLFOCUS, WM_SETCURSOR,
    WM_XBUTTONDOWN, WM_XBUTTONUP, WindowFromPoint,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::window_input::{Raw, raw_from_message};

/// What the window's procedure tells the loop.
#[derive(Default)]
pub(crate) struct Told {
    /// The client area changed size.
    pub(crate) resized: Cell<bool>,
    /// The person let go of the window's edge, or maximised or restored it.
    pub(crate) settled: Cell<bool>,
    /// The window wants drawing again.
    pub(crate) repaint: Cell<bool>,
    /// Inside a drag of the window's edge.
    pub(crate) sizing: Cell<bool>,
    /// The person's input since the loop last looked.
    pub(crate) input: RefCell<Vec<Raw>>,
    /// The cursor over the picture: the guest's, none while the guest hides it, or the arrow
    /// before the guest has sent one.
    pub(crate) cursor: Cell<Option<HCURSOR>>,
    pub(crate) cursor_hidden: Cell<bool>,
}

thread_local! {
    pub(crate) static TOLD: Told = Told::default();
}

/// Puts the cursor the window should have now on screen, if the pointer is over the window.
pub(crate) fn show_cursor(window: HWND) {
    let mut at = POINT::default();
    // SAFETY: reads the pointer's place and the window under it.
    unsafe {
        if GetCursorPos(&mut at).is_err() || WindowFromPoint(at) != window {
            return;
        }
        let _ = ScreenToClient(window, &mut at);
    }
    let (width, height) = client_size(window);
    if at.x >= 0 && at.y >= 0 && (at.x as u32) < width && (at.y as u32) < height {
        set_window_cursor();
    }
}

pub(crate) fn set_window_cursor() {
    let (cursor, hidden) = TOLD.with(|told| (told.cursor.get(), told.cursor_hidden.get()));
    // SAFETY: a cursor this thread made, or the system's arrow.
    unsafe {
        match cursor {
            Some(_) if hidden => SetCursor(None),
            Some(cursor) => SetCursor(Some(cursor)),
            None => SetCursor(LoadCursorW(None, IDC_ARROW).ok()),
        };
    }
}

/// Handles the thread's waiting messages. False once the window has gone.
pub(crate) fn pump() -> bool {
    let mut message = MSG::default();
    // SAFETY: the thread's own message queue.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            if message.message == WM_QUIT {
                return false;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    true
}

pub(crate) fn client_size(window: HWND) -> (u32, u32) {
    let mut client = RECT::default();
    // SAFETY: the window is this thread's.
    let _ = unsafe { GetClientRect(window, &mut client) };
    ((client.right - client.left).max(0) as u32, (client.bottom - client.top).max(0) as u32)
}

pub(crate) fn make_window(title: &str, width: u32, height: u32) -> windows::core::Result<HWND> {
    let class = w!("GuesthouseGuestScreen");
    // SAFETY: registers the class (again is harmless) and makes a window on this thread.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let description = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(procedure),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            // Guesthouse's icon, which build.rs embeds as resource 1.
            hIcon: icon(instance.into(), 0),
            hIconSm: icon(instance.into(), 16),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&description);
        let mut outer = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
        AdjustWindowRect(&mut outer, WS_OVERLAPPEDWINDOW, false)?;
        let title = HSTRING::from(title);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            outer.right - outer.left,
            outer.bottom - outer.top,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // Started by the service, it comes to the front only as the app allowed when asked.
        let _ = SetForegroundWindow(window);
        Ok(window)
    }
}

/// The embedded icon at `size` pixels (0 for the system's large size), or none.
fn icon(
    instance: windows::Win32::Foundation::HINSTANCE,
    size: i32,
) -> windows::Win32::UI::WindowsAndMessaging::HICON {
    use windows::Win32::UI::WindowsAndMessaging::{HICON, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, LoadImageW};
    let flags = if size == 0 { LR_DEFAULTSIZE | LR_SHARED } else { LR_SHARED };
    // SAFETY: loads an icon resource of this module by its number.
    unsafe { LoadImageW(Some(instance), PCWSTR(1 as *const u16), IMAGE_ICON, size, size, flags) }
        .map_or(HICON::default(), |image| HICON(image.0))
}

pub(crate) extern "system" fn procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(raw) = raw_from_message(window, message, wparam, lparam) {
        TOLD.with(|told| told.input.borrow_mut().push(raw));
    }
    match message {
        // Every key goes to the guest, Alt and F10 included, so none opens the window's menu.
        windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN
        | windows::Win32::UI::WindowsAndMessaging::WM_KEYUP
        | windows::Win32::UI::WindowsAndMessaging::WM_SYSKEYDOWN
        | windows::Win32::UI::WindowsAndMessaging::WM_SYSKEYUP => LRESULT(0),
        WM_XBUTTONDOWN | WM_XBUTTONUP => LRESULT(1),
        WM_SETCURSOR if (lparam.0 & 0xffff) as u32 == HTCLIENT => {
            set_window_cursor();
            LRESULT(1)
        }
        WM_KILLFOCUS => LRESULT(0),
        WM_SIZE => {
            if wparam.0 as u32 != SIZE_MINIMIZED {
                TOLD.with(|told| {
                    told.resized.set(true);
                    if !told.sizing.get() || wparam.0 as u32 == SIZE_MAXIMIZED {
                        told.settled.set(true);
                    }
                });
            }
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            TOLD.with(|told| {
                told.sizing.set(false);
                told.settled.set(true);
            });
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_ENTERSIZEMOVE => {
            TOLD.with(|told| told.sizing.set(true));
            LRESULT(0)
        }
        WM_PAINT => {
            // SAFETY: the window is this thread's.
            let _ = unsafe { ValidateRect(Some(window), None) };
            TOLD.with(|told| told.repaint.set(true));
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        // A monitor's mode changed: its refresh may have.
        windows::Win32::UI::WindowsAndMessaging::WM_DISPLAYCHANGE => {
            TOLD.with(|told| told.settled.set(true));
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the default for everything else.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}
