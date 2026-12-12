//! The icon in the notification area, on a thread of its own with a hidden window that hears its
//! clicks. A click opens the window; the menu starts with how the guest stands, greyed, and offers
//! the window, the shared folder, a saved report, diagnostics and Quit. The icon's corner and its
//! tooltip carry the verdict's headline, from the last facts read every 10 s; the only balloons are
//! src/notices.rs's three, held back while a full-screen program or presentation is in front.
//!
//! The hidden window is an ordinary top-level one that is never shown, not a message-only window:
//! only top-level windows hear the shell's TaskbarCreated, sent when Explorer starts or restarts and
//! drops every icon. An icon the shell didn't take (it refuses while Explorer is busy or not up yet,
//! as early at sign-in) is tried again every few seconds until it is in.

use futures::channel::mpsc::UnboundedSender as Sender;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, QUNS_ACCEPTS_NOTIFICATIONS,
    SHQueryUserNotificationState, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, KillTimer, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetMenuDefaultItem, SetTimer, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_DISPLAYCHANGE, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::icons::Icons;
use super::promote::Promoter;
use super::{Command, Shared, act, log, save, wide};
use crate::facts::{Label, Tone};
use crate::notices::{Notice, Watch};
use crate::verdict::{self, Row};

/// The tray window's class, which a second start finds it by (single.rs).
pub const CLASS: &str = "GuesthouseGuestAppTray";
/// The icon's clicks, as the shell sends them.
const ICON_MESSAGE: u32 = WM_APP + 1;
/// The app's own word to the tray to take its icon away and end, as it quits.
const STOP_MESSAGE: u32 = WM_APP + 2;
/// A report saved from the menu: its balloon, on the tray's thread.
const SAVED_MESSAGE: u32 = WM_APP + 3;
/// The timer that keeps the icon and tooltip current, the icon in, and says the notices: the tray's
/// only regular work, as often as the facts are read while the window is shut.
const TIP_TIMER: usize = 1;
const TIP_EVERY_MS: u32 = 10_000;
/// Notices waiting for the person to leave a full-screen program; the oldest go past this.
const MOST_WAITING: usize = 3;

const MENU_OPEN: usize = 1;
const MENU_SHARE: usize = 2;
const MENU_COPY: usize = 3;
const MENU_QUIT: usize = 4;
const MENU_SAVE: usize = 5;
const MENU_HEADLINE: usize = 6;
const MENU_DISPLAY: usize = 7;
const MENU_GRAPHICS: usize = 8;
const MENU_LOGS: usize = 9;
const MENU_SUMMARY: usize = 10;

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
    icons: Icons,
    headline: Label,
    tip: String,
    /// Whether the shell has the icon.
    added: bool,
    /// The facts last looked at for notices, by their look's number.
    seen: u64,
    watch: Watch,
    waiting: Vec<Notice>,
    started: Instant,
    promoter: Promoter,
    /// What the last balloon was: a saved report's opens its folder when clicked, a notice's the
    /// window.
    balloon_path: Option<PathBuf>,
    /// The row a notice's balloon is about, to open the window at.
    balloon_row: Option<Row>,
    saved: Option<Result<PathBuf, String>>,
}

/// A report being saved from the menu: one at a time.
static SAVING: AtomicBool = AtomicBool::new(false);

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
            unsafe { PostMessageW(window, STOP_MESSAGE, 0, 0) };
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
                // SAFETY: straight after the failed call.
                log::say(&format!("tray: no window for the icon (error {})", unsafe { GetLastError() }));
                let _ = ready.send(false);
                return;
            };
            handle.store(hwnd as isize, Ordering::Release);
            *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(State {
                commands,
                shared,
                icons: Icons::load(),
                headline: Label { text: String::new(), tone: Tone::Unknown },
                tip: "Guesthouse".to_owned(),
                added: false,
                seen: 0,
                watch: Watch::default(),
                waiting: Vec::new(),
                started: Instant::now(),
                promoter: Promoter::new(),
                balloon_path: None,
                balloon_row: None,
                saved: None,
            });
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
    // SAFETY: the class is registered. A tool window that is never shown has no taskbar button and
    // nothing on screen; it has no parent, so it hears the shell's broadcasts.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        )
    };
    std::mem::forget(class);
    (!hwnd.is_null()).then_some(hwnd)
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
        data.hIcon = state.icons.for_tone(state.headline.tone);
        let tip: Vec<u16> = state.tip.encode_utf16().take(data.szTip.len() - 1).collect();
        data.szTip[..tip.len()].copy_from_slice(&tip);
    }
    data
}

/// Puts the icon in, or its data again where the shell kept it, and says how that went.
fn add_icon(hwnd: HWND) {
    let data = icon_data(hwnd);
    // SAFETY: data is filled for this thread's window.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != 0;
    // SAFETY: straight after the call.
    let error = unsafe { GetLastError() };
    // SAFETY: as above. The shell may still hold the icon from before Explorer restarted.
    let added = added || unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } != 0;
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = guard.as_mut() else { return };
    if added != state.added || !added {
        log::say(&if added {
            "tray: the icon is in".to_owned()
        } else {
            format!("tray: the shell didn't take the icon (error {error}); trying again")
        });
    }
    state.added = added;
}

fn icon_added() -> bool {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|state| state.added)
}

/// The icon, tooltip and menu's first line from the last facts, then the notices they call for.
fn update(hwnd: HWND) {
    let (changed, notices) = {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.as_mut() else { return };
        state.promoter.step();
        let looks = state.shared.looks();
        let facts = (looks != state.seen).then(|| state.shared.facts()).flatten();
        state.seen = looks;
        let Some(facts) = facts else {
            return;
        };
        let headline = verdict::headline(&facts);
        let tip = format!("Guesthouse: {}", headline.text);
        let changed = tip != state.tip || headline.tone != state.headline.tone;
        state.tip = tip;
        state.headline = headline;
        let now = state.started.elapsed().as_secs();
        let found = state.watch.look(&facts, now);
        state.waiting.extend(found);
        let excess = state.waiting.len().saturating_sub(MOST_WAITING);
        state.waiting.drain(..excess);
        let notices = if state.waiting.is_empty() || !accepts_notifications() {
            Vec::new()
        } else {
            std::mem::take(&mut state.waiting)
        };
        (changed, notices)
    };
    if changed {
        let data = icon_data(hwnd);
        // SAFETY: as in add_icon.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }
    // One balloon shows at a time; the newest says the most.
    if let Some(notice) = notices.last() {
        log::say(&format!("tray: notice: {}", notice.title()));
        let flags = if notice.is_warning() { NIIF_WARNING } else { NIIF_ERROR };
        balloon(hwnd, notice.title(), &notice.text(), flags, None);
        let row = match notice {
            Notice::ConnectionLost => Row::Service,
            Notice::DisplayDriver { .. } => Row::DisplayDriver,
            Notice::ToolsUpdated { .. } => Row::Tools,
        };
        if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            state.balloon_row = Some(row);
        }
    }
}

/// Whether the person may be told something now: not while a full-screen program, a presentation
/// or quiet hours have the screen.
fn accepts_notifications() -> bool {
    let mut state = 0;
    // SAFETY: written by the call.
    let asked = unsafe { SHQueryUserNotificationState(&mut state) } >= 0;
    !asked || state == QUNS_ACCEPTS_NOTIFICATIONS
}

/// A balloon from the icon, as Windows shows it: a toast on Windows 10 and 11.
fn balloon(hwnd: HWND, title: &str, text: &str, flags: u32, path: Option<PathBuf>) {
    if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        state.balloon_path = path;
        state.balloon_row = None;
    }
    let mut data = icon_data(hwnd);
    data.uFlags |= NIF_INFO;
    data.dwInfoFlags = flags;
    let copy = |into: &mut [u16], text: &str| {
        let units: Vec<u16> = text.encode_utf16().take(into.len() - 1).collect();
        into[..units.len()].copy_from_slice(&units);
    };
    copy(&mut data.szInfoTitle, title);
    copy(&mut data.szInfo, text);
    // SAFETY: as in add_icon.
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
}

/// Saves a report on a thread of its own, then tells the tray's window.
fn save_report(hwnd: HWND) {
    if SAVING.swap(true, Ordering::AcqRel) {
        return;
    }
    let facts =
        STATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|state| state.shared.facts());
    let window = hwnd as isize;
    let started = std::thread::Builder::new().name("report".into()).spawn(move || {
        let saved = save::save(facts.as_ref());
        if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            state.saved = Some(saved);
        }
        SAVING.store(false, Ordering::Release);
        // SAFETY: the tray's window; a gone one makes the post fail, no more.
        unsafe { PostMessageW(window as HWND, SAVED_MESSAGE, 0, 0) };
    });
    if started.is_err() {
        SAVING.store(false, Ordering::Release);
    }
}

fn say_saved(hwnd: HWND) {
    let saved = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|state| state.saved.take());
    match saved {
        Some(Ok(path)) => {
            log::say("tray: report saved");
            let text = format!("{}\nClick to show it in its folder.", path.display());
            balloon(hwnd, "Report saved", &text, NIIF_INFO, Some(path));
        }
        Some(Err(error)) => {
            log::say(&format!("tray: the report wasn't saved: {error}"));
            balloon(hwnd, "The report wasn't saved", &error, NIIF_WARNING, None);
        }
        None => {}
    }
}

fn balloon_clicked() {
    let (path, row) = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .map(|state| (state.balloon_path.take(), state.balloon_row.take()))
        .unwrap_or_default();
    match (path, row) {
        (Some(path), _) => {
            act::show_in_folder(&path);
        }
        (None, Some(row)) => send(Command::OpenAt(row)),
        (None, None) => send(Command::Open),
    }
}

fn send(command: Command) {
    if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = state.commands.unbounded_send(command);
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
    let headline = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|state| state.headline.text.clone())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "Looking at this guest…".to_owned());
    item(menu, MENU_HEADLINE, &headline, true);
    // SAFETY: as above.
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, null()) };
    item(menu, MENU_OPEN, "Open Guesthouse", false);
    item(menu, MENU_SHARE, "Open shared folder", !has_share());
    // SAFETY: as above.
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, null()) };
    item(menu, MENU_DISPLAY, "Display settings", false);
    item(menu, MENU_GRAPHICS, "Graphics settings", false);
    item(menu, MENU_LOGS, "Logs folder", false);
    // SAFETY: as above.
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, null()) };
    item(menu, MENU_SAVE, "Save report", SAVING.load(Ordering::Acquire));
    item(menu, MENU_COPY, "Copy diagnostics", false);
    item(menu, MENU_SUMMARY, "Copy summary", false);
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
        MENU_SAVE => save_report(hwnd),
        MENU_DISPLAY => send(Command::OpenUri(super::DISPLAY_SETTINGS)),
        MENU_GRAPHICS => send(Command::OpenUri(super::GRAPHICS_SETTINGS)),
        MENU_LOGS => send(Command::OpenLogsFolder),
        MENU_SUMMARY => send(Command::CopySummary),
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
                NIN_BALLOONUSERCLICK => balloon_clicked(),
                _ => {}
            }
            0
        }
        WM_TIMER if wparam == TIP_TIMER => {
            if icon_added() {
                update(hwnd);
            } else {
                add_icon(hwnd);
            }
            0
        }
        // A screen's mode changed: look now, for the timeline and the window.
        WM_DISPLAYCHANGE => {
            if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                state.shared.look_now();
            }
            // SAFETY: Windows' own handling too.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        SAVED_MESSAGE => {
            say_saved(hwnd);
            0
        }
        // Asked to close from outside, as by taskkill: the app quits, which stops the tray.
        WM_CLOSE => {
            send(Command::Quit);
            0
        }
        STOP_MESSAGE => {
            let data = icon_data(hwnd);
            // SAFETY: the icon added for this window, and the window itself.
            unsafe {
                KillTimer(hwnd, TIP_TIMER);
                Shell_NotifyIconW(NIM_DELETE, &data);
                DestroyWindow(hwnd);
            }
            // The icons go with the tray.
            drop(STATE.lock().unwrap_or_else(|e| e.into_inner()).take());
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
            log::say("tray: the taskbar came back");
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
