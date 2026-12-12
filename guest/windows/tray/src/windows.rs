//! The app on Windows: one per session, a thread that reads the facts, the tray icon on a thread of
//! its own, and GPUI's window on the main thread, which opens and closes while the app runs.
//!
//! The tray and the window talk by a channel of [`Command`]s that the window's side reads a few times
//! a second; the facts are shared behind a lock, and the window draws whatever was read last, so it
//! never waits on Windows.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use crate::facts::Facts;

mod act;
mod gather;
mod single;
mod tray;
mod window;

/// How often the facts are read again while the window is open, and while only the tray's tooltip
/// shows them.
const EVERY: Duration = Duration::from_secs(4);
const EVERY_IN_TRAY: Duration = Duration::from_secs(30);

/// What the tray asks of the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Open,
    OpenShare,
    CopyDiagnostics,
    Quit,
}

/// What the threads share: the last facts read, and whether the window wants them fresh.
pub struct Shared {
    facts: Mutex<Option<Facts>>,
    /// Counts each look, so the window draws again only after a new one.
    looks: AtomicU64,
    window_open: AtomicBool,
    wake: Mutex<mpsc::Sender<()>>,
}

impl Shared {
    pub fn facts(&self) -> Option<Facts> {
        self.facts.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn looks(&self) -> u64 {
        self.looks.load(Ordering::Acquire)
    }

    /// Asks for a look now, as when the window opens or after an action.
    pub fn look_now(&self) {
        let _ = self.wake.lock().unwrap_or_else(|e| e.into_inner()).send(());
    }

    pub fn set_window_open(&self, open: bool) {
        self.window_open.store(open, Ordering::Release);
        if open {
            self.look_now();
        }
    }
}

/// Reads the facts every few seconds while the window is open, and seldom while it isn't, so a tray
/// left alone all day costs next to nothing; at once when asked.
fn start_looking() -> Arc<Shared> {
    let (wake, woken) = mpsc::channel::<()>();
    let shared = Arc::new(Shared {
        facts: Mutex::new(None),
        looks: AtomicU64::new(0),
        window_open: AtomicBool::new(false),
        wake: Mutex::new(wake),
    });
    let looker = Arc::clone(&shared);
    let started = std::thread::Builder::new().name("facts".into()).spawn(move || {
        loop {
            let facts = gather::gather();
            *looker.facts.lock().unwrap_or_else(|e| e.into_inner()) = Some(facts);
            looker.looks.fetch_add(1, Ordering::AcqRel);
            let wait = if looker.window_open.load(Ordering::Acquire) { EVERY } else { EVERY_IN_TRAY };
            // Asked again or timed out: look again.
            if woken.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Disconnected) {
                return;
            }
            while woken.try_recv().is_ok() {}
        }
    });
    if started.is_err() {
        // No thread: the window shows everything as unknown.
        *shared.facts.lock().unwrap_or_else(|e| e.into_inner()) = Some(Facts::default());
    }
    shared
}

/// The app, until Quit. Its exit code.
pub fn run(tray_only: bool) -> i32 {
    let Some(_instance) = single::claim() else {
        // Another runs in this session: it was asked to open its window.
        return 0;
    };
    let shared = start_looking();
    let (commands, received) = mpsc::channel::<Command>();
    let tray = tray::start(commands.clone(), Arc::clone(&shared));
    window::run(shared, received, !tray_only || tray.is_none());
    if let Some(tray) = tray {
        tray.stop();
    }
    0
}

/// Text as UTF-16 with a nul at its end, as Windows takes it.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
