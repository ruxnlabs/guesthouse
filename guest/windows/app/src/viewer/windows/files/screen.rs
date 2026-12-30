//! The helper's two windows, which live on the program's first thread, as OLE's drags need a thread
//! of their own kind (OleInitialize) with its messages taken. Each is small, under the pointer, on top
//! of everything, never takes the focus and can't be seen. Windows only starts a drag from a window
//! that was pressed, and only tells a window what is being dragged, so there has to be one.
//!
//! - The pad starts the drag of dropped files when the host presses on it.
//! - The catcher learns what a drag that is leaving the screen carries, without taking the drop.
//!
//! The listening threads ask them for what they do through [`on_windows`], which waits for it to
//! be done on this thread.

use super::com::{self, DragAction, DropSource, DropTarget, FileDrop};
use super::dropped::{self, Dropped};
use super::{Desk, DragState};
use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::{COLOR_BTNFACE, HBRUSH, UpdateWindow};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Ole::{
    DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE, DoDragDrop, OleInitialize, RegisterDragDrop,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DispatchMessageW, GUI_INMOVESIZE, GUITHREADINFO,
    GetCursorPos, GetGUIThreadInfo, GetMessageW, IDC_ARROW, IsWindowVisible, LWA_ALPHA, LoadCursorW, MSG,
    RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW,
    SetCursorPos, SetLayeredWindowAttributes, SetProcessDPIAware, SetWindowPos, ShowWindow, TranslateMessage,
    WM_APP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WNDCLASSW, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WindowFromPoint,
};

const PAD_SIDE: i32 = 48;
const CATCHER_SIDE: i32 = 96;
/// Windows Forms' Opacity of 0.02, as the alpha it gives Windows.
const ALMOST_CLEAR: u8 = 5;
/// The message that has a listening thread's call run here; its LPARAM points to the call.
const INVOKE: u32 = WM_APP + 1;

/// What the windows' thread and the listening threads share.
struct Shared {
    /// The windows, as numbers, as a handle can't be shared otherwise.
    pad: isize,
    catcher: isize,
    dropped: Arc<Dropped>,
    state: AtomicU8,
    /// The host's drag went away. Set from a listening thread.
    abandoned: AtomicBool,
    caught: Mutex<Option<Vec<PathBuf>>>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
static PAD_SOURCE: DropSource = DropSource::new(pad_decides);
static CATCHER_TARGET: DropTarget = DropTarget::new(catcher_sees);

thread_local! {
    /// The drop the pad offers, and its files, as they were when it was shown.
    static OFFERED: RefCell<(PathBuf, Vec<PathBuf>)> = RefCell::default();
}

fn shared() -> Option<&'static Shared> {
    SHARED.get()
}

impl Shared {
    fn state(&self) -> DragState {
        DragState::ALL[self.state.load(Ordering::SeqCst) as usize]
    }

    fn set_state(&self, state: DragState) {
        self.state.store(state as u8, Ordering::SeqCst);
    }

    fn pad(&self) -> HWND {
        self.pad as HWND
    }

    fn catcher(&self) -> HWND {
        self.catcher as HWND
    }
}

pub fn be_dpi_aware() {
    // SAFETY: no arguments.
    unsafe { SetProcessDPIAware() };
}

/// The windows' side of the helper, which the listening threads ask.
pub struct Screen;

impl Screen {
    /// Makes the windows on this thread, which must take their messages with [`pump`] from then on.
    pub fn open(dropped: Arc<Dropped>) -> Option<Self> {
        // SAFETY: once, on the thread that makes the windows and takes their messages.
        if unsafe { OleInitialize(std::ptr::null()) } < 0 {
            return None;
        }
        let pad = quiet_window(PAD_SIDE)?;
        let catcher = quiet_window(CATCHER_SIDE)?;
        // SAFETY: the window is this thread's, and the target a static.
        if unsafe { RegisterDragDrop(catcher, CATCHER_TARGET.as_com()) } < 0 {
            return None;
        }
        let shared = Shared {
            pad: pad as isize,
            catcher: catcher as isize,
            dropped,
            state: AtomicU8::new(DragState::Idle as u8),
            abandoned: AtomicBool::new(false),
            caught: Mutex::new(None),
        };
        SHARED.set(shared).ok()?;
        Some(Screen)
    }
}

/// Takes the windows' messages for good.
pub fn pump() -> i32 {
    // SAFETY: a message for this thread's windows, read and then handed on.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    0
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// A window as Windows Forms makes a Form with no border, not in the taskbar, which never becomes
/// active, on top of everything and almost clear.
fn quiet_window(side: i32) -> Option<HWND> {
    static CLASS: OnceLock<Vec<u16>> = OnceLock::new();
    // SAFETY: the class's name ends with a nul and outlives it, as a static; the rest are plain values.
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = CLASS.get_or_init(|| {
            let name = wide("GuesthouseFiles");
            let class = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(window_procedure),
                hInstance: instance,
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                hbrBackground: (COLOR_BTNFACE + 1) as usize as HBRUSH,
                lpszClassName: name.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&class);
            name
        });
        let title = wide("");
        let window = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            side,
            side,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if window.is_null() {
            return None;
        }
        SetLayeredWindowAttributes(window, 0, ALMOST_CLEAR, LWA_ALPHA);
        Some(window)
    }
}

unsafe extern "system" fn window_procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        INVOKE => {
            // SAFETY: on_windows sent a call it waits on.
            let call = unsafe { &mut *(lparam as *mut &mut dyn FnMut()) };
            call();
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK if shared().is_some_and(|shared| shared.pad() == window) => {
            pad_pressed();
            0
        }
        // SAFETY: what Windows sent, handed on.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// Runs the call on the windows' thread, and waits for it there: what a window is asked to do from
/// another thread is done there. None where the windows are gone.
fn on_windows<R>(call: impl FnOnce() -> R) -> Option<R> {
    let shared = shared()?;
    let mut call = Some(call);
    let mut result = None;
    let mut run = || result = call.take().map(|call| call());
    let mut run: &mut dyn FnMut() = &mut run;
    // SAFETY: the call is waited on, so it outlives its run.
    unsafe { SendMessageW(shared.pad(), INVOKE, 0, &mut run as *mut &mut dyn FnMut() as LPARAM) };
    result
}

fn pointer() -> POINT {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: a point to fill.
    unsafe { GetCursorPos(&mut point) };
    point
}

fn hide(window: HWND) {
    // SAFETY: one of the helper's windows.
    unsafe { ShowWindow(window, SW_HIDE) };
}

/// Shows a window centred on the pointer without making it active, once Windows has drawn it.
fn show_at_pointer(window: HWND, side: i32) {
    let at = pointer();
    // SAFETY: one of the helper's windows, on its own thread.
    unsafe {
        SetWindowPos(
            window,
            std::ptr::null_mut(),
            at.x - side / 2,
            at.y - side / 2,
            0,
            0,
            SWP_NOZORDER | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        ShowWindow(window, SW_SHOWNOACTIVATE);
        // A press goes through a window like this one until Windows has drawn it once, and it draws
        // a frame behind.
        UpdateWindow(window);
        DwmFlush();
        DwmFlush();
    }
}

/// False on the lock screen or under a window Windows keeps above all others, where a press would
/// land on something else.
fn is_under_pointer(window: HWND) -> bool {
    // SAFETY: a plain value.
    unsafe { WindowFromPoint(pointer()) == window }
}

/// On the windows' thread: hides the pad if it is shown and no drag has started.
fn take_back(shared: &Shared) {
    if shared.state() == DragState::Shown {
        hide(shared.pad());
        shared.set_state(DragState::Idle);
    }
}

/// On the windows' thread: the host pressed on the pad, which starts the drag, and this waits
/// until it has ended.
fn pad_pressed() {
    let Some(shared) = shared() else { return };
    if shared.state() != DragState::Shown {
        return;
    }
    shared.set_state(DragState::Dragging);
    shared.abandoned.store(false, Ordering::SeqCst);
    let (folder, files) = OFFERED.with(|offered| offered.borrow().clone());
    let data = FileDrop::made(&files);
    let mut effect = DROPEFFECT_NONE;
    // SAFETY: the data is counted once for this, and let go after; the source is a static.
    unsafe {
        DoDragDrop(data, PAD_SOURCE.as_com(), DROPEFFECT_COPY | DROPEFFECT_MOVE, &mut effect);
        com::release(data);
    }
    hide(shared.pad());
    if effect != DROPEFFECT_NONE {
        // Explorer moves the files out, and whatever else took them reads them where they are.
        dropped::remove_if_empty(&folder);
        shared.set_state(DragState::Taken);
    } else if shared.abandoned.load(Ordering::SeqCst) {
        dropped::remove(&folder);
        shared.set_state(DragState::Cancelled);
    } else {
        // Whatever was under the pointer doesn't take files, or runs as an administrator, which
        // Windows keeps a drag away from. What can't be moved stays, until drops are cleared.
        let _ = shared.dropped.move_to_desktop(&folder);
        shared.set_state(DragState::OnDesktop);
    }
}

/// Asked each time the pointer moves during the pad's drag, which the host sees to.
fn pad_decides(action: DragAction) -> DragAction {
    let Some(shared) = shared() else { return action };
    // Out of the way of what is under the pointer, now that the drag has its start.
    // SAFETY: the helper's window, on its own thread.
    if unsafe { IsWindowVisible(shared.pad()) } != 0 {
        hide(shared.pad());
    }
    // Escape would not do: the key goes to the window with the focus, and this one never has it.
    if shared.abandoned.load(Ordering::SeqCst) { DragAction::Cancel } else { action }
}

/// A drag came onto the catcher.
fn catcher_sees(paths: Vec<PathBuf>) {
    if let Some(shared) = shared()
        && !paths.is_empty()
    {
        *shared.caught.lock().unwrap_or_else(PoisonError::into_inner) = Some(paths);
    }
}

impl Desk for Screen {
    fn state(&self) -> DragState {
        shared().map_or(DragState::Idle, Shared::state)
    }

    fn abandon(&self) {
        if let Some(shared) = shared() {
            shared.abandoned.store(true, Ordering::SeqCst);
        }
    }

    fn pointer(&self) -> (i32, i32) {
        let at = pointer();
        (at.x, at.y)
    }

    fn set_pointer(&self, x: i32, y: i32) {
        // SAFETY: plain values.
        unsafe { SetCursorPos(x, y) };
    }

    fn window_is_being_moved(&self) -> bool {
        // SAFETY: a size of its own, for Windows to fill the rest.
        unsafe {
            let mut front: GUITHREADINFO = std::mem::zeroed();
            front.cbSize = size_of::<GUITHREADINFO>() as u32;
            GetGUIThreadInfo(0, &mut front) != 0 && front.flags & GUI_INMOVESIZE != 0
        }
    }

    fn offer(&self, folder: &Path) -> io::Result<bool> {
        let offered = on_windows(|| {
            let shared = shared().ok_or(io::ErrorKind::NotFound)?;
            take_back(shared);
            let files = fs::read_dir(folder)?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<io::Result<_>>()?;
            OFFERED.with(|offered| *offered.borrow_mut() = (folder.to_owned(), files));
            show_at_pointer(shared.pad(), PAD_SIDE);
            shared.set_state(DragState::Shown);
            let reachable = is_under_pointer(shared.pad());
            if !reachable {
                take_back(shared);
            }
            Ok(reachable)
        });
        offered.unwrap_or(Ok(false))
    }

    fn take_back(&self) {
        on_windows(|| shared().map(take_back));
    }

    fn show_catcher(&self) {
        on_windows(|| shared().map(|shared| show_at_pointer(shared.catcher(), CATCHER_SIDE)));
    }

    fn hide_catcher(&self) {
        on_windows(|| shared().map(|shared| hide(shared.catcher())));
    }

    fn clipboard_seq(&self) -> u32 {
        super::clip::sequence_number()
    }

    fn clipboard_files(&self) -> Option<(u32, Vec<PathBuf>)> {
        super::clip::read_files()
    }

    fn set_clipboard_files(&self, paths: &[PathBuf]) -> Option<u32> {
        super::clip::write_files(paths)
    }

    fn caught(&self) -> Option<Vec<PathBuf>> {
        shared()?.caught.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn forget_caught(&self) {
        if let Some(shared) = shared() {
            *shared.caught.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
    }
}
