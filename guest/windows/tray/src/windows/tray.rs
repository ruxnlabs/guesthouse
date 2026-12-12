//! The icon in the notification area, on a thread of its own with a hidden message-only window that
//! hears its clicks. A click opens the window; the menu offers the window, the shared folder,
//! diagnostics and Quit. Its tooltip says how the guest stands, from the last facts read. Explorer
//! restarting drops every icon: the window hears so and puts its icon back.

use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, HICON, HWND_MESSAGE, IDI_APPLICATION,
    IMAGE_ICON, KillTimer, LR_DEFAULTCOLOR, LoadIconW, LoadImageW, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON,
    SetForegroundWindow, SetMenuDefaultItem, SetTimer, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
};

use super::{Command, Shared, wide};
use crate::facts;

/// The tray window's class, which a second start finds it by (single.rs).
pub const CLASS: &str = "GuesthouseGuestAppTray";
/// The icon's clicks, as the shell sends them.
const ICON_MESSAGE: u32 = WM_APP + 1;
/// The timer that keeps the tooltip current.
const TIP_TIMER: usize = 1;
const TIP_EVERY_MS: u32 = 5000;

const MENU_OPEN: usize = 1;
const MENU_SHARE: usize = 2;
const MENU_COPY: usize = 3;
const MENU_QUIT: usize = 4;

/// The message a second start sends: open the window.
pub fn open_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    // SAFETY: the name ends with a nul.
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(wide("GuesthouseGuestAppOpen").as_ptr()) })
}

/// The shell's message to every window when the taskbar comes (back).
fn taskbar_created() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    // SAFETY: the name ends with a nul.
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) })
}

/// What the window procedure needs; one tray in the process.
struct State {
    commands: Sender<Command>,
    shared: Arc<Shared>,
    icon: HICON,
    tip: String,
}

// SAFETY: the icon handle is used only on the tray's own thread.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The running tray, to end it.
pub struct Tray {
    window: Arc<AtomicIsize>,
    thread: std::thread::JoinHandle<()>,
}

impl Tray {
    /// Takes the icon away and ends the tray's thread.
    pub fn stop(self) {
        let window = self.window.load(Ordering::Acquire) as HWND;
        if !window.is_null() {
            // SAFETY: the tray's window; a gone one makes the post fail, no more.
            unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
            let _ = self.thread.join();
        }
    }
}

/// Starts the tray, or None when its thread or window couldn't be made: the app then keeps its
/// window open, as nothing else could bring it back.
pub fn start(commands: Sender<Command>, shared: Arc<Shared>) -> Option<Tray> {
    let window = Arc::new(AtomicIsize::new(0));
    let (ready, made) = std::sync::mpsc::channel::<bool>();
    let handle = Arc::clone(&window);
    let thread = std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            let Some(hwnd) = make_window() else {
                let _ = ready.send(false);
                return;
            };
            handle.store(hwnd as isize, Ordering::Release);
            *STATE.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(State { commands, shared, icon: load_icon(), tip: "Guesthouse".to_owned() });
            add_icon(hwnd);
            // SAFETY: the window is this thread's.
            unsafe { SetTimer(hwnd, TIP_TIMER, TIP_EVERY_MS, None) };
            let _ = ready.send(true);
            pump();
        })
        .ok()?;
    if made.recv().unwrap_or(false) { Some(Tray { window, thread }) } else { None }
}

fn make_window() -> Option<HWND> {
    let class = wide(CLASS);
    // SAFETY: a plain struct; the class name outlives the registration, as it is leaked below.
    let instance = unsafe { GetModuleHandleW(null()) };
    let mut wc: WNDCLASSW = unsafe { zeroed() };
    wc.lpfnWndProc = Some(procedure);
    wc.hInstance = instance;
    wc.lpszClassName = class.as_ptr();
    // SAFETY: as above.
    if unsafe { RegisterClassW(&wc) } == 0 {
        return None;
    }
    let title = wide("Guesthouse");
    // SAFETY: the class is registered; a message-only window has no parent but HWND_MESSAGE.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            instance,
            null(),
        )
    };
    std::mem::forget(class);
    (!hwnd.is_null()).then_some(hwnd)
}

/// The exe's own icon (resource 1, build.rs), at the tray's size; Windows' plain one without it.
fn load_icon() -> HICON {
    // SAFETY: resource 1 of this exe, by number as MAKEINTRESOURCE has it.
    unsafe {
        let icon = LoadImageW(
            GetModuleHandleW(null()),
            std::ptr::without_provenance::<u16>(1),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        );
        if icon.is_null() { LoadIconW(null_mut(), IDI_APPLICATION) } else { icon }
    }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    // SAFETY: a plain struct.
    let mut data: NOTIFYICONDATAW = unsafe { zeroed() };
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = 1;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = ICON_MESSAGE;
    if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        data.hIcon = state.icon;
        let tip: Vec<u16> = state.tip.encode_utf16().take(data.szTip.len() - 1).collect();
        data.szTip[..tip.len()].copy_from_slice(&tip);
    }
    data
}

fn add_icon(hwnd: HWND) {
    let data = icon_data(hwnd);
    // SAFETY: data is filled for this thread's window.
    unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
}

/// The tooltip from the last facts: "Guesthouse: Connected to the host".
fn update_tip(hwnd: HWND) {
    {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.as_mut() else { return };
        let tip = match state.shared.facts() {
            Some(facts) => format!("Guesthouse: {}", facts::connection_label(&facts).text),
            None => "Guesthouse".to_owned(),
        };
        if tip == state.tip {
            return;
        }
        state.tip = tip;
    }
    let data = icon_data(hwnd);
    // SAFETY: as in add_icon.
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
}

fn send(command: Command) {
    if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = state.commands.send(command);
    }
}

fn has_share() -> bool {
    STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|state| state.shared.facts())
        .is_some_and(|facts| facts.share_drive().is_some())
}

/// The icon's menu, where the pointer is; the choice goes to the app.
fn show_menu(hwnd: HWND) {
    let item = |menu, id: usize, text: &str, grayed: bool| {
        let text = wide(text);
        let flags = if grayed { MF_STRING | MF_GRAYED } else { MF_STRING };
        // SAFETY: the menu is open and the text ends with a nul.
        unsafe { AppendMenuW(menu, flags, id, text.as_ptr()) };
    };
    // SAFETY: the menu is destroyed below.
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }
    item(menu, MENU_OPEN, "Open Guesthouse", false);
    item(menu, MENU_SHARE, "Open shared folder", !has_share());
    // SAFETY: as above.
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, null()) };
    item(menu, MENU_COPY, "Copy diagnostics", false);
    // SAFETY: as above.
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, null()) };
    item(menu, MENU_QUIT, "Quit", false);
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: the menu and window are this thread's. A tray menu closes when clicked away from only
    // while its window is in front, and needs a message after it (Windows' own advice).
    let chosen = unsafe {
        SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
        GetCursorPos(&mut at);
        SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            at.x,
            at.y,
            0,
            hwnd,
            null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        chosen as usize
    };
    match chosen {
        MENU_OPEN => send(Command::Open),
        MENU_SHARE => send(Command::OpenShare),
        MENU_COPY => send(Command::CopyDiagnostics),
        MENU_QUIT => send(Command::Quit),
        _ => {}
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        ICON_MESSAGE => {
            match lparam as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => send(Command::Open),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_TIMER if wparam == TIP_TIMER => {
            update_tip(hwnd);
            0
        }
        WM_CLOSE => {
            let data = icon_data(hwnd);
            // SAFETY: the icon added for this window, and the window itself.
            unsafe {
                KillTimer(hwnd, TIP_TIMER);
                Shell_NotifyIconW(NIM_DELETE, &data);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's loop.
            unsafe { PostQuitMessage(0) };
            0
        }
        _ if message == open_message() => {
            send(Command::Open);
            0
        }
        _ if message == taskbar_created() => {
            add_icon(hwnd);
            0
        }
        // SAFETY: Windows' own handling of the rest.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn pump() {
    // SAFETY: a plain struct, filled by GetMessageW, for this thread's windows.
    let mut message: MSG = unsafe { zeroed() };
    while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
        // SAFETY: as above.
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}
