//! The window runs as a process of its own, `guesthouse-guest-app.exe --window`, started by the tray's
//! process and ended when the window closes. GPUI's threads, its Direct3D device and its fonts live
//! and die with it, so the tray, which runs all day, never holds them, and a GPU driver's trouble
//! in the window can't take the tray down.
//!
//! The two talk by one message: the window's process makes a message-only window, and the tray posts
//! it "come to the front", "show this row" or "end".

use std::ffi::c_void;
use std::mem::zeroed;
use std::process::{Child, Command as Process};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedSender;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowExW, GetMessageW,
    HWND_MESSAGE, MSG, PostMessageW, RegisterClassW, WM_APP, WNDCLASSW,
};

use super::{Command, log, wide};
use crate::verdict::Row;

const CLASS: &str = "GuesthouseGuestAppWindowProcess";
const ASK: u32 = WM_APP + 1;
/// The message's word: come to the front, show a row (its index + 1 in `Row::ALL`), or end.
const FRONT: usize = 0;
const END: usize = usize::MAX;

/// The tray's side: the window's process, while it runs.
#[derive(Default)]
pub struct WindowProcess(Option<Child>);

impl WindowProcess {
    fn running(&mut self) -> Option<&mut Child> {
        let alive = self.0.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(None)));
        if !alive {
            // Reaped, its handle closed.
            self.0 = None;
        }
        self.0.as_mut()
    }

    /// Brings the window up, at a row if one is given: the running one, or a new process.
    pub fn open(&mut self, at: Option<Row>) {
        let word =
            at.and_then(|row| Row::ALL.iter().position(|r| *r == row)).map_or(FRONT, |index| index + 1);
        if let Some(child) = self.running() {
            // SAFETY: lets the window's process take the front, as the person just asked.
            unsafe { AllowSetForegroundWindow(child.id()) };
            if post(word) {
                return;
            }
            // Still starting, or stuck: it is left to end on its own, and the person gets a window.
            log::say("window: the window's process didn't answer");
        }
        let Ok(exe) = std::env::current_exe() else { return };
        let mut process = Process::new(exe);
        process.arg("--window");
        if word != FRONT {
            process.arg("--at").arg(word.to_string());
        }
        match process.spawn() {
            Ok(child) => {
                // SAFETY: as above.
                unsafe { AllowSetForegroundWindow(child.id()) };
                self.0 = Some(child);
            }
            Err(error) => log::say(&format!("window: its process didn't start: {error}")),
        }
    }

    /// Waits for the window's process to end.
    pub fn wait(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.wait();
        }
    }

    /// Ends the window's process: asked first, made to after 3 s.
    pub fn close(&mut self) {
        if self.running().is_none() {
            return;
        }
        post(END);
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            if self.running().is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn post(word: usize) -> bool {
    let class = wide(CLASS);
    // SAFETY: the class ends with a nul; only message-only windows are searched.
    let found = unsafe { FindWindowExW(HWND_MESSAGE, null_mut(), class.as_ptr(), null()) };
    // SAFETY: a gone window makes the post fail, no more.
    !found.is_null() && unsafe { PostMessageW(found, ASK, word, 0) } != 0
}

/// The index after `--at`, as the tray passed it, as a row.
pub fn row(word: &str) -> Option<Row> {
    let index: usize = word.parse().ok()?;
    Row::ALL.get(index.checked_sub(1)?).copied()
}

static FORWARD: Mutex<Option<UnboundedSender<Command>>> = Mutex::new(None);

unsafe extern "system" fn listen_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == ASK {
        let command = match wparam {
            END => Command::Quit,
            FRONT => Command::Open,
            word => Row::ALL.get(word - 1).map_or(Command::Open, |row| Command::OpenAt(*row)),
        };
        if let Some(forward) = FORWARD.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = forward.unbounded_send(command);
        }
        return 0;
    }
    // SAFETY: Windows' own handling of the rest.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// The window's side: a thread with the message-only window, for as long as the process runs.
pub fn listen(commands: UnboundedSender<Command>) {
    *FORWARD.lock().unwrap_or_else(|e| e.into_inner()) = Some(commands);
    let started = std::thread::Builder::new().name("asks".into()).spawn(|| {
        let class = wide(CLASS);
        // SAFETY: a plain struct; the class name lives as long as this thread, which is the process's.
        let mut kind: WNDCLASSW = unsafe { zeroed() };
        kind.lpfnWndProc = Some(listen_proc);
        kind.hInstance = unsafe { GetModuleHandleW(null()) };
        kind.lpszClassName = class.as_ptr();
        unsafe { RegisterClassW(&kind) };
        // SAFETY: a message-only window of the class just registered.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                kind.hInstance,
                null::<c_void>(),
            )
        };
        if hwnd.is_null() {
            log::say("window: no window for the tray's asks");
            return;
        }
        // SAFETY: a plain struct, filled by GetMessageW, for this thread's window.
        let mut message: MSG = unsafe { zeroed() };
        while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
            unsafe { DispatchMessageW(&message) };
        }
    });
    if started.is_err() {
        log::say("window: no thread for the tray's asks");
    }
}
