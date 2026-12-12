//! The app on Windows, as two processes. The tray's, one per session and running all day: a thread
//! that reads the facts every 10 s, keeps the timeline, and the tray icon on a thread of its own; its
//! main thread does what the tray asks. It never starts GPUI. The window's (`--window`, src/windows/
//! child.rs), started when the window is asked for and ended when it closes: GPUI's window on its
//! main thread and its own thread reading the facts every 4 s.
//!
//! In each, the threads talk by a channel of [`Command`]s, awaited asleep until one comes; the facts
//! are shared behind a lock, and a look tells the window only while it is open. The window draws
//! whatever was read last, so it never waits on Windows.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};

use crate::facts::Facts;

mod act;
mod child;
mod gather;
mod graphics;
mod handles;
mod icons;
mod log;
mod programs;
mod promote;
mod readiness;
mod registry;
mod save;
mod soak;
mod timeline;

pub use soak::soak;
mod single;
mod tray;
mod window;

/// How often the facts are read again while the window is open, and while only the tray's tooltip
/// shows them.
const EVERY: Duration = Duration::from_secs(4);
const EVERY_IN_TRAY: Duration = Duration::from_secs(10);

/// Windows' Display settings, and its Graphics settings, where per-program choices live.
pub const DISPLAY_SETTINGS: &str = "ms-settings:display";
pub const GRAPHICS_SETTINGS: &str = "ms-settings:display-advancedgraphics";

/// What the tray asks of the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Open,
    OpenShare,
    CopyDiagnostics,
    /// The one-line summary, on the clipboard.
    CopySummary,
    /// One of Windows' settings, by its URI.
    OpenUri(&'static str),
    OpenLogsFolder,
    /// The window, at a row, as when a notification is clicked.
    OpenAt(crate::verdict::Row),
    Quit,
    /// New facts, for an open window.
    Looked,
}

/// What the threads share: the last facts read, and whether the window wants them fresh.
pub struct Shared {
    facts: Mutex<Option<Facts>>,
    /// Counts each look, so the window draws again only after a new one.
    looks: AtomicU64,
    window_open: AtomicBool,
    wake: Mutex<mpsc::Sender<()>>,
    /// When the last look finished, for "checked N s ago".
    looked_at: Mutex<Option<Instant>>,
}

impl Shared {
    pub fn facts(&self) -> Option<Facts> {
        self.facts.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn looked_at(&self) -> Option<Instant> {
        *self.looked_at.lock().unwrap_or_else(|e| e.into_inner())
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
fn start_looking(commands: UnboundedSender<Command>, keeps_timeline: bool) -> Arc<Shared> {
    let (wake, woken) = mpsc::channel::<()>();
    let shared = Arc::new(Shared {
        facts: Mutex::new(None),
        looks: AtomicU64::new(0),
        window_open: AtomicBool::new(false),
        wake: Mutex::new(wake),
        looked_at: Mutex::new(None),
    });
    let looker = Arc::clone(&shared);
    let started = std::thread::Builder::new().name("facts".into()).spawn(move || {
        let mut last: Option<Facts> = None;
        loop {
            let facts = gather::gather();
            // The timeline: in the tray's process the first look opens it and each after says what
            // changed; the window's reads what the tray's wrote.
            match &last {
                _ if !keeps_timeline => timeline::reload(),
                None => timeline::start(&facts),
                Some(before) => timeline::record(before, &facts),
            }
            last = Some(facts.clone());
            *looker.facts.lock().unwrap_or_else(|e| e.into_inner()) = Some(facts);
            *looker.looked_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            looker.looks.fetch_add(1, Ordering::AcqRel);
            let open = looker.window_open.load(Ordering::Acquire);
            if open {
                let _ = commands.unbounded_send(Command::Looked);
            }
            let wait = if open { EVERY } else { EVERY_IN_TRAY };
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

/// The tray's process, until Quit, with the window open from the start unless `tray_only`. Its exit
/// code.
pub fn run(tray_only: bool) -> i32 {
    let Some(_instance) = single::claim() else {
        // Another runs in this session: it was asked to open its window. Its log stays its own.
        return 0;
    };
    log::start("guest-app.log");
    let (commands, mut received) = unbounded::<Command>();
    let shared = start_looking(commands.clone(), true);
    let tray = tray::start(commands.clone(), Arc::clone(&shared));
    let mut window = child::WindowProcess::default();
    if !tray_only || tray.is_none() {
        window.open(None);
    }
    if tray.is_none() {
        // Nothing could bring the window back: the app ends when it does.
        log::say("no tray: the app ends with its window");
        window.wait();
        return 0;
    }
    // Asleep until the tray asks something.
    futures::executor::block_on(async {
        while let Some(command) = received.next().await {
            match command {
                Command::Open => window.open(None),
                Command::OpenAt(row) => window.open(Some(row)),
                Command::OpenShare => {
                    if let Some(drive) = shared.facts().as_ref().and_then(Facts::share_drive) {
                        act::open_folder(drive);
                    }
                }
                Command::CopyDiagnostics => copy_fresh_diagnostics(),
                Command::CopySummary => {
                    if let Some(facts) = shared.facts() {
                        act::copy_text(&save::redacted(&crate::diagnostics::summary(&facts)));
                    }
                }
                Command::OpenUri(uri) => {
                    act::open_uri(uri);
                }
                Command::OpenLogsFolder => {
                    act::open_path(&gather::data_folder());
                }
                Command::Looked => {}
                Command::Quit => break,
            }
        }
    });
    log::say("quitting");
    window.close();
    if let Some(tray) = tray {
        tray.stop();
    }
    0
}

/// The window's process: the window, open at `at` when a notification asked, until it closes.
pub fn run_window(at: Option<&str>) -> i32 {
    log::start("guest-window.log");
    let (commands, received) = unbounded::<Command>();
    let shared = start_looking(commands.clone(), false);
    child::listen(commands);
    window::run(shared, received, at.and_then(child::row));
    log::say("window: ended");
    0
}

/// From the tray: diagnostics from a fresh look, on a thread, as the facts may be 10 s old.
fn copy_fresh_diagnostics() {
    let _ = std::thread::Builder::new().name("diagnostics".into()).spawn(|| {
        act::copy_text(&save::redacted(&crate::diagnostics::text(&gather::gather())));
    });
}

/// Text as UTF-16 with a nul at its end, as Windows takes it.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
