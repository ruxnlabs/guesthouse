// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One viewer, one subscription and one input queue. Layout and app controls travel
//! separately from pixels. AppKit gets only complete, bounded snapshots on its main thread.
use super::*;
use cells::{Desktop, GuestMessage, Launch, Model, Request, Size, Surface};
use guesthouse_core::app_windows as control;
use guesthouse_core::screen_size::{self, Room};
use guesthouse_window_cells_core as cells;
use serde_json::json;
use std::collections::VecDeque;
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{OnceLock, mpsc};

mod connection;
pub(super) mod layout;
mod pack;
mod rest;
use connection::{Connection, Notice, Phase};

unsafe extern "C" {
    fn gh_apps_update(ui: GHScreenUIPtr, json: *const c_char);
    fn gh_apps_backing_percent() -> i32;
}

enum Event {
    Command(String),
    Ask(Request),
    AskFocus(String, u64),
    AskBlur(u64),
    Line(u64, String, mpsc::Sender<()>),
    Gone(u64),
    Wake,
    StateChanged,
    Connected,
    Quit,
}

const MAX_LAUNCHES: usize = 16;
const MAX_EVENTS: usize = 64;
// Longer than the helper's focus wait (800 ms) and AppKit's queued-key discard (1 s).
const FOCUS_HOLD_MAX: Duration = Duration::from_secs(2);
// How long a program waits for the larger desktop and its scaling. Windows sizes it by what it finds.
const ROOM_WAIT: Duration = Duration::from_secs(3);
static EVENTS: OnceLock<mpsc::SyncSender<Event>> = OnceLock::new();
static STOPPED: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);
static RETURN_TO_DESKTOP: AtomicBool = AtomicBool::new(false);
static FOCUS_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) fn initial(machine: &store::Machine) -> Option<String> {
    (machine.kind == guesthouse_core::launch::WINDOWS
        && Path::new(&machine.folder).join("app-windows").is_file())
    .then(|| std::env::var(control::INITIAL).ok())
    .flatten()
    .filter(|key| program(key).is_some() && machine.launch.is_some())
}

pub(super) fn start(s: &Arc<ScreenSession>, initial_app: Option<String>) {
    if s.machine.kind != guesthouse_core::launch::WINDOWS {
        return;
    }
    let Some(launch) = &s.machine.launch else { return };
    let run = launch.run_dir.clone();
    // Leave the ordinary viewer alone unless this boot actually has the port.
    if initial_app.is_none() && launch.app_windows_socket.is_none() && !run.join("apps.sock").exists() {
        return;
    }
    if store::make_run_folder_private(&run).is_err() {
        s.apps.store(false, Ordering::Release);
        post(s, json!({"desktop":true,"error":"Could not prepare the private viewer folder."}), None);
        return;
    }
    let path = run.join(control::CONTROL);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(run.join("apps.active"));
    let (tx, rx) = mpsc::sync_channel(MAX_EVENTS);
    if EVENTS.set(tx.clone()).is_err() {
        return;
    }
    post(s, json!({"folder":s.machine.folder}), None);
    if let Some(key) = initial_app {
        let _ = tx.send(Event::Command(key));
    }
    if let Ok(sock) = UnixDatagram::bind(path) {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut buf = [0; 8192];
            while let Ok(n) = sock.recv(&mut buf) {
                if let Ok(cmd) = std::str::from_utf8(&buf[..n])
                    && tx.send(Event::Command(cmd.to_owned())).is_err()
                {
                    break;
                }
            }
        });
    }
    let s = s.clone();
    let (done, stopped) = mpsc::channel();
    *STOPPED.lock().unwrap() = Some(stopped);
    thread::spawn(move || {
        controller(s, run, rx, tx);
        let _ = done.send(());
    });
}

pub(super) fn stop(s: &ScreenSession) {
    if let Some(tx) = EVENTS.get() {
        // A full queue already wakes the controller, which checks stopping.
        let _ = tx.try_send(Event::Quit);
        // Let the controller send "end" before process exit, even on a busy port.
        if let Some(done) = STOPPED.lock().unwrap().take() {
            // Two sizes for one machine are a second apart (screen_size::PACE).
            let _ = done.recv_timeout(Duration::from_millis(1500));
        }
        if let Some(l) = &s.machine.launch {
            let _ = std::fs::remove_file(l.run_dir.join(control::CONTROL));
            let _ = std::fs::remove_file(l.run_dir.join("apps.active"));
        }
    }
}

pub(super) fn notify_state() {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.try_send(Event::StateChanged);
    }
}

pub(super) fn notify_connected(s: &Arc<ScreenSession>) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.try_send(Event::Connected);
    } else if !s.apps.load(Ordering::Acquire) {
        rest::report_screen_async(s);
    }
}

pub(super) unsafe extern "C" fn pins(folder: *const c_char) -> *mut c_char {
    let Ok(path) = unsafe { CStr::from_ptr(folder) }.to_str() else { return std::ptr::null_mut() };
    let data = json!(control::pins(Path::new(path))).to_string();
    unsafe { libc::strdup(cstr(&data).as_ptr()) }
}

pub(super) unsafe extern "C" fn targets(ctx: *mut c_void, visible: bool) {
    let Some(s) = (unsafe { callbacks::weak_session(ctx) }) else { return };
    let drawing = s.apps_visible.swap(visible, Ordering::AcqRel);
    let mut m = s.metal.0.lock().unwrap();
    if visible {
        // Even when another window kept drawing, this one needs the last frame again.
        if drawing {
            m.redraw = true;
        } else {
            m.uncover(true);
        }
        s.metal.1.notify_one();
    } else if s.covered() {
        m.was_covered = true;
    }
}

fn program(key: &str) -> Option<Request> {
    if !control::program_key(key) {
        return None;
    }
    let launch = match key.strip_prefix("menu:") {
        Some(id) => Launch::App(id.to_owned()),
        None => Launch::Path { path: key.into(), args: String::new() },
    };
    Some(Request::Launch(launch))
}

fn text_requests(payload: &str) -> Vec<Request> {
    let (cell_id, text) = match payload.split_once('\n') {
        Some((cell_id, text)) => (cell_id, text),
        None => ("", payload),
    };
    if text.is_empty()
        || text.chars().any(char::is_control)
        || text.encode_utf16().count() > 4096
        || (!cell_id.is_empty() && !cell_id.bytes().all(|b| b.is_ascii_digit()))
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut chunk = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let need = ch.len_utf16();
        if units + need > 128 && !chunk.is_empty() {
            out.push(Request::Text { id: cell_id.to_owned(), text: std::mem::take(&mut chunk) });
            units = 0;
        }
        chunk.push(ch);
        units += need;
    }
    if !chunk.is_empty() {
        out.push(Request::Text { id: cell_id.to_owned(), text: chunk });
    }
    out
}

#[unsafe(no_mangle)]
unsafe extern "C" fn gh_apps_action(action: *const c_char, id: *const c_char, w: i32, h: i32) {
    let Some(tx) = EVENTS.get() else { return };
    let action = unsafe { CStr::from_ptr(action) }.to_bytes();
    let id = unsafe { CStr::from_ptr(id) }.to_string_lossy().into_owned();
    let event = match action {
        b"command" => Event::Command(id),
        b"focus" => {
            let seq = FOCUS_SEQ.load(Ordering::Acquire).wrapping_add(1);
            if tx.try_send(Event::AskFocus(id, seq)).is_ok() {
                FOCUS_SEQ.store(seq, Ordering::Release);
            }
            return;
        }
        b"blur" => {
            let seq = FOCUS_SEQ.load(Ordering::Acquire).wrapping_add(1);
            if tx.try_send(Event::AskBlur(seq)).is_ok() {
                FOCUS_SEQ.store(seq, Ordering::Release);
            }
            return;
        }
        b"text" => {
            for req in text_requests(&id) {
                if tx.try_send(Event::Ask(req)).is_err() {
                    break;
                }
            }
            return;
        }
        b"minimize" => Event::Ask(Request::Minimize { id }),
        b"restore" => Event::Ask(Request::Restore { id }),
        b"close" => Event::Ask(Request::Close { id }),
        b"resize" => Event::Ask(Request::Resize { id, w: w.clamp(1, 5120), h: h.clamp(1, 2880) }),
        b"wake" => Event::Wake,
        _ => return,
    };
    // AppKit must never wait for a controller which itself waits for AppKit.
    if let Err(mpsc::TrySendError::Full(Event::Command(key))) = tx.try_send(event)
        && key == "desktop"
    {
        RETURN_TO_DESKTOP.store(true, Ordering::Release);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn gh_apps_point(ctx: *mut c_void, id: *const c_char, x: f64, y: f64, w: f64, h: f64) {
    let Some(s) = (unsafe { callbacks::weak_session(ctx) }) else { return };
    if s.status.lock().unwrap().state == "paused" {
        return;
    }
    let id = unsafe { CStr::from_ptr(id) }.to_string_lossy();
    let model = s.cells.lock().unwrap();
    let Some(cell) = model.get(&id) else { return };
    let screen = model.screen();
    let p = cells::guest_point(cell, Surface { w, h }, x, y, screen);
    drop(model);
    let pic = s.frames.lock().unwrap().picture_size;
    let mut inp = s.input.lock().unwrap();
    if !inp.pointer_taken
        && let Some((pw, ph)) = pic
        && let Some(conn) = inp.conn.as_mut()
        && let Some((px, py)) = conn.pointer(p.x.into(), p.y.into(), screen.w.into(), screen.h.into(), pw, ph)
    {
        s.fast_input.record_appkit_abs(px, py);
    }
}

enum Payload {
    Json(String),
    Layout { cells: Vec<cells::Cell>, screen: Size, scale: u32, blocked: bool, focus_seq: Option<u64> },
}

struct Update(Arc<ScreenSession>, Payload, Option<(Model, HashSet<String>)>, mpsc::Sender<()>);
unsafe extern "C" fn apply(raw: *mut c_void) {
    let Update(s, payload, model, done) = *unsafe { Box::from_raw(raw.cast::<Update>()) };
    if !s.stopping.load(Ordering::Acquire) {
        if let Some((model, explorers)) = model {
            *s.cells.lock().unwrap() = model;
            *s.explorer_cells.lock().unwrap() = explorers;
        }
        let active =
            s.apps.load(Ordering::Acquire) && s.cells.lock().unwrap().desktop_now() == Desktop::Normal;
        let switched = {
            let mut inp = s.input.lock().unwrap();
            let changed = inp.apps_active != active;
            if changed {
                inp.apps_active = active;
                inp.pointer_inside = false;
                inp.apps_cursor_inside = false;
                inp.live_resizing = false;
                inp.release_chord = crate::chord::ReleaseChord::default();
                if active {
                    inp.give_pointer_back(s.ui);
                    s.fast_input.set_pointer_taken(false);
                }
            }
            changed
        };
        let body = match payload {
            Payload::Json(s) => s,
            Payload::Layout { cells, screen, scale, blocked, focus_seq } => {
                // Withhold focus if the main thread has already issued a newer focus or blur.
                let hold_focus = focus_seq.is_none_or(|seq| seq != FOCUS_SEQ.load(Ordering::Acquire));
                let cells = cells_for_ui(&cells, hold_focus, None);
                json!({"cells": cells, "screen": screen, "scale": scale, "blocked": blocked}).to_string()
            }
        };
        unsafe { gh_apps_update(s.ui, cstr(&body).as_ptr()) }
        if switched {
            s.sync_metal_cursor();
        }
        if !s.apps.load(Ordering::Acquire) {
            // A new pool can arrive just before Show Screen, without its first frame.
            {
                let mut f = s.frames.lock().unwrap();
                let m = s.metal.0.lock().unwrap();
                if f.ring.shown.is_none() && m.gpu_slots.held_count() == 0 && !m.mailbox.has_pending() {
                    f.showing = false;
                }
            }
            s.refresh_ui();
        }
        // The layout can follow the last frame of an idle desktop. Replay the
        // still-held slot in order on the same queue, without copying its pixels.
        if s.use_metal.load(Ordering::Acquire) && !s.apps_visible.load(Ordering::Acquire) {
            s.metal.0.lock().unwrap().redraw = true;
            s.metal.1.notify_one();
        }
    }
    let _ = done.send(());
}
fn post(s: &Arc<ScreenSession>, body: serde_json::Value, model: Option<Model>) -> mpsc::Receiver<()> {
    let (done, applied) = mpsc::channel();
    let state = model.map(|m| (m, HashSet::new()));
    let ptr = Box::into_raw(Box::new(Update(s.clone(), Payload::Json(body.to_string()), state, done)));
    unsafe { gh_screen_dispatch_main_async(Some(apply), ptr.cast()) }
    applied
}
fn post_layout(
    s: &Arc<ScreenSession>,
    cells: Vec<cells::Cell>,
    focus_seq: Option<u64>,
    model: Model,
    explorers: HashSet<String>,
) -> mpsc::Receiver<()> {
    let (done, applied) = mpsc::channel();
    let (screen, scale) = (model.screen(), model.scale_percent().clamp(100, 500));
    let blocked = model.desktop_now() != Desktop::Normal;
    let payload = Payload::Layout { cells, screen, scale, blocked, focus_seq };
    let ptr = Box::into_raw(Box::new(Update(s.clone(), payload, Some((model, explorers)), done)));
    unsafe { gh_screen_dispatch_main_async(Some(apply), ptr.cast()) }
    applied
}

// Controller thread only. Back pressure reaches the port reader instead of
// accumulating snapshots on the main queue during a live resize.
fn update(s: &Arc<ScreenSession>, body: serde_json::Value) {
    wait_for_ui(s, post(s, body, None));
}

fn wait_for_ui(s: &ScreenSession, applied: mpsc::Receiver<()>) {
    // At quit the main thread is waiting for us.
    while !s.stopping.load(Ordering::Acquire) {
        if !matches!(applied.recv_timeout(Duration::from_millis(100)), Err(mpsc::RecvTimeoutError::Timeout)) {
            return;
        }
    }
}

fn reader(stream: UnixStream, seq: u64, tx: mpsc::SyncSender<Event>) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut ready = control::wait_ready(&mut reader).is_ok().then(|| "ready".to_owned());
        while let Some(line) =
            ready.take().or_else(|| control::record(&mut reader, cells::MOST_LINE_BYTES).ok())
        {
            // Only one record from this reader may occupy the event queue.
            let (done, consumed) = mpsc::channel();
            if tx.send(Event::Line(seq, line, done)).is_err() || consumed.recv().is_err() {
                return;
            }
        }
        let _ = tx.send(Event::Gone(seq));
    });
}

/// How long the agent may take to give an ended viewer's size back before this one has its turn.
const SIZE_TURN: Duration = Duration::from_secs(8);

#[derive(Clone, Copy)]
enum SizeChange {
    Large,
    Back,
}

// The graphics process may take seconds to answer, so not on the controller's thread. One thread
// for all changes: the one asked for last has to be the one that stays. Without an answer the
// windows share the desktop there is.
struct DesktopSize(mpsc::Sender<(SizeChange, mpsc::Sender<()>)>);

impl DesktopSize {
    fn new(id: String, run: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel::<(SizeChange, mpsc::Sender<()>)>();
        thread::spawn(move || {
            let mut room = None;
            while let Ok((change, done)) = rx.recv() {
                let machine = store::default_folder()
                    .ok_or_else(|| "no machines folder".to_owned())
                    .and_then(|machines| store::find(&machines, &id));
                if let Err(e) = change_size(machine, &run, change, &mut room) {
                    eprintln!("guesthouse-screen: Osmose could not change the desktop's size: {e}");
                }
                let _ = done.send(());
            }
        });
        Self(tx)
    }

    fn set(&self, change: SizeChange) -> mpsc::Receiver<()> {
        let (done, applied) = mpsc::channel();
        let _ = self.0.send((change, done));
        applied
    }
}

/// `room` is held while Windows has the large screen. Without an answer to `Back` it is let go
/// all the same, and the agent tries on.
fn change_size(
    machine: Result<store::Machine, String>,
    run: &Path,
    change: SizeChange,
    room: &mut Option<Room>,
) -> Result<(), String> {
    match change {
        SizeChange::Large => {
            if room.is_none() {
                *room = Room::take(run, SIZE_TURN).map_err(|e| e.to_string())?;
            }
            let Some(room) = room else { return Err("another process has it".into()) };
            room.make_large(&machine?).map(drop)
        }
        SizeChange::Back => room.take().map_or(Ok(()), |room| room.put_back(&machine?).map(drop)),
    }
}

fn roomy(screen: Size) -> bool {
    (screen.w as u32, screen.h as u32) == screen_size::MOST_PIXELS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlKind {
    Focus,
    Close,
    Resize,
    Minimize,
    Restore,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ControlEntry {
    kind: ControlKind,
    id: String,
    pid: u32,
    sent_at: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ControlOutcome {
    None,
    /// The newest focus request succeeded and the model already shows the target or its modal focused.
    ConfirmedFocus,
    Refused {
        kind: &'static str,
        id: String,
        pid: u32,
        error: Option<&'static str>,
        show_screen: bool,
    },
    RedirectedFocus {
        from: String,
        pid: u32,
        to: Option<String>,
    },
}

#[derive(Default)]
struct Controls {
    entries: HashMap<u64, ControlEntry>,
    /// A window whose latest focus request was refused or redirected; withhold any stale `focus: true`
    /// still in `model` until a fresh layout arrives after that answer.
    suppressed_focus: Option<(String, u32)>,
}

impl Controls {
    fn track(&mut self, n: u64, req: &Request, model: &Model, now: Instant) {
        let (kind, id) = match req {
            Request::Blur => {
                self.entries.retain(|_, e| e.kind != ControlKind::Focus);
                self.suppressed_focus = None;
                return;
            }
            Request::Focus { id } => {
                self.entries.retain(|_, e| e.kind != ControlKind::Focus);
                self.suppressed_focus = None;
                (ControlKind::Focus, id)
            }
            Request::Close { id } => {
                self.entries.retain(|_, e| !(e.kind == ControlKind::Close && e.id == *id));
                (ControlKind::Close, id)
            }
            Request::Resize { id, .. } => {
                self.entries.retain(|_, e| !(e.kind == ControlKind::Resize && e.id == *id));
                (ControlKind::Resize, id)
            }
            Request::Minimize { id } => {
                self.entries.retain(|_, e| {
                    !(matches!(e.kind, ControlKind::Minimize | ControlKind::Restore) && e.id == *id)
                });
                (ControlKind::Minimize, id)
            }
            Request::Restore { id } => {
                self.entries.retain(|_, e| {
                    !(matches!(e.kind, ControlKind::Minimize | ControlKind::Restore) && e.id == *id)
                });
                (ControlKind::Restore, id)
            }
            _ => return,
        };
        if let Some(cell) = model.get(id).filter(|c| !c.popup) {
            self.entries.insert(n, ControlEntry { kind, id: id.clone(), pid: cell.pid, sent_at: now });
        }
    }

    fn is_focus(&self, re: u64) -> bool {
        self.entries.get(&re).is_some_and(|e| e.kind == ControlKind::Focus)
    }

    fn has_pending_focus(&self) -> bool {
        self.entries.values().any(|e| e.kind == ControlKind::Focus)
    }

    fn suppressed_focus(&self) -> Option<&(String, u32)> {
        self.suppressed_focus.as_ref()
    }

    fn expire_focus(&mut self, now: Instant) -> bool {
        let expired = self.entries.iter().find_map(|(&re, e)| {
            (e.kind == ControlKind::Focus && now.saturating_duration_since(e.sent_at) >= FOCUS_HOLD_MAX)
                .then_some(re)
        });
        if let Some(re) = expired
            && let Some(entry) = self.entries.remove(&re)
        {
            self.suppressed_focus = Some((entry.id, entry.pid));
            return true;
        }
        false
    }

    fn on_layout(&mut self, model: &Model) {
        self.suppressed_focus = None;
        self.prune(model);
    }

    fn prune(&mut self, model: &Model) {
        self.entries.retain(|_, e| model.get(&e.id).is_some_and(|c| !c.popup && c.pid == e.pid));
    }

    fn finish(&mut self, re: u64, ok: bool, target: Option<&str>, model: &Model) -> ControlOutcome {
        let Some(entry) = self.entries.remove(&re) else {
            return ControlOutcome::None;
        };
        let Some(cell) = model.get(&entry.id).filter(|c| !c.popup && c.pid == entry.pid) else {
            return ControlOutcome::None;
        };
        if ok {
            if entry.kind == ControlKind::Focus {
                if let Some(actual) = target.filter(|t| !t.is_empty() && *t != entry.id) {
                    self.suppressed_focus = Some((entry.id.clone(), entry.pid));
                    let to = model
                        .get(actual)
                        .filter(|c| !c.popup && c.state == cells::State::Shown)
                        .map(|c| c.id.clone());
                    return ControlOutcome::RedirectedFocus { from: entry.id, pid: entry.pid, to };
                }
                self.suppressed_focus = None;
                let modal_focused = model.cells().iter().any(|c| !c.popup && c.focus && c.owner == entry.id);
                if cell.focus || modal_focused {
                    return ControlOutcome::ConfirmedFocus;
                }
            }
            return ControlOutcome::None;
        }
        match entry.kind {
            ControlKind::Focus => {
                self.suppressed_focus = Some((entry.id.clone(), entry.pid));
                ControlOutcome::Refused {
                    kind: "focus",
                    id: entry.id,
                    pid: entry.pid,
                    error: Some(
                        "Windows did not switch keyboard focus to this window. Choose Show Screen to use it on the Windows desktop.",
                    ),
                    show_screen: true,
                }
            }
            ControlKind::Close => ControlOutcome::Refused {
                kind: "close",
                id: entry.id,
                pid: entry.pid,
                error: Some(
                    "Windows did not close this window. Choose Show Screen to close it on the Windows desktop.",
                ),
                show_screen: true,
            },
            ControlKind::Resize => ControlOutcome::Refused {
                kind: "resize",
                id: entry.id,
                pid: entry.pid,
                error: None,
                show_screen: false,
            },
            ControlKind::Minimize => {
                if cell.state == cells::State::Minimized {
                    return ControlOutcome::None;
                }
                ControlOutcome::Refused {
                    kind: "minimize",
                    id: entry.id,
                    pid: entry.pid,
                    error: None,
                    show_screen: false,
                }
            }
            ControlKind::Restore => {
                if cell.state != cells::State::Minimized {
                    return ControlOutcome::None;
                }
                ControlOutcome::Refused {
                    kind: "restore",
                    id: entry.id,
                    pid: entry.pid,
                    error: None,
                    show_screen: false,
                }
            }
        }
    }
}

fn cells_for_ui(
    cells: &[cells::Cell],
    hold_focus: bool,
    suppressed: Option<&(String, u32)>,
) -> Vec<cells::Cell> {
    if !hold_focus && suppressed.is_none() {
        return cells.to_vec();
    }
    cells
        .iter()
        .map(|c| {
            let hide = hold_focus || suppressed.is_some_and(|(id, pid)| c.id == *id && c.pid == *pid);
            if hide && c.focus { cells::Cell { focus: false, ..c.clone() } } else { c.clone() }
        })
        .collect()
}

fn reidentified_cells(old: &Model, layout: &cells::Layout) -> Vec<String> {
    layout
        .cells
        .iter()
        .filter(|c| !c.popup && !c.app.is_empty())
        .filter(|c| old.get(&c.id).is_some_and(|prev| !prev.popup && prev.pid == c.pid && prev.app != c.app))
        .map(|c| c.id.clone())
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IconRequest {
    id: String,
    pid: u32,
    app: String,
}

#[derive(Default)]
struct PendingIcons {
    by_req: HashMap<u64, IconRequest>,
    by_window: HashMap<String, u64>,
}

impl PendingIcons {
    fn track(&mut self, n: u64, cell: &cells::Cell) {
        if cell.popup {
            return;
        }
        if let Some(old) = self.by_window.insert(cell.id.clone(), n) {
            self.by_req.remove(&old);
        }
        self.by_req.insert(n, IconRequest { id: cell.id.clone(), pid: cell.pid, app: cell.app.clone() });
    }

    fn prune(&mut self, model: &Model) {
        self.by_req.retain(|&re, req| {
            let keep = model.get(&req.id).is_some_and(|c| !c.popup && c.pid == req.pid && c.app == req.app);
            if !keep && self.by_window.get(&req.id) == Some(&re) {
                self.by_window.remove(&req.id);
            }
            keep
        });
    }

    fn take(&mut self, re: u64, model: &Model) -> Option<(String, u32)> {
        let req = self.by_req.remove(&re)?;
        if self.by_window.get(&req.id) == Some(&re) {
            self.by_window.remove(&req.id);
        }
        model
            .get(&req.id)
            .is_some_and(|c| !c.popup && c.pid == req.pid && c.app == req.app)
            .then_some((req.id, req.pid))
    }

    #[cfg(test)]
    fn contains(&self, re: u64) -> bool {
        self.by_req.contains_key(&re)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_req.len()
    }
}

fn answer_target(line: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct FocusTarget {
        target: Option<String>,
    }
    serde_json::from_str::<FocusTarget>(line).ok()?.target
}

#[derive(Default)]
struct ScaleAsk {
    asked: Option<u64>,
    refused: u32,
    again: Option<Instant>,
}

/// Limits how often in-session modal error sheets can appear from a broken or hostile helper.
#[derive(Default)]
struct ErrorGate {
    recent: VecDeque<Instant>,
}

impl ErrorGate {
    const COOLDOWN: Duration = Duration::from_secs(3);
    const WINDOW: Duration = Duration::from_secs(30);
    const MAX_IN_WINDOW: usize = 3;

    fn allow(&mut self, now: Instant) -> bool {
        while self.recent.front().is_some_and(|&t| now.saturating_duration_since(t) >= Self::WINDOW) {
            self.recent.pop_front();
        }
        if self.recent.back().is_some_and(|&last| now.saturating_duration_since(last) < Self::COOLDOWN) {
            return false;
        }
        if self.recent.len() >= Self::MAX_IN_WINDOW {
            return false;
        }
        self.recent.push_back(now);
        true
    }
}

struct Session {
    socket: UnixStream,
    model: Model,
    explorers: HashSet<String>,
    pending: Vec<Request>,
    room: Option<Instant>,
    percent: u32,
    scale: ScaleAsk,
    fits: Fits,
    errors: ErrorGate,
    number: u64,
    icons: PendingIcons,
    controls: Controls,
    connection: Connection,
    opened: layout::Opened,
    ending: Option<Instant>,
    launches: std::collections::HashSet<u64>,
    catalog: HashMap<u64, String>,
}

impl Session {
    fn new(socket: UnixStream, req: Request) -> Self {
        Self {
            socket,
            model: Model::new(),
            explorers: HashSet::new(),
            pending: vec![req],
            room: None,
            percent: 0,
            scale: ScaleAsk::default(),
            fits: Fits::new(Instant::now()),
            errors: ErrorGate::default(),
            number: 0,
            icons: PendingIcons::default(),
            controls: Controls::default(),
            connection: Connection::new(Instant::now()),
            opened: layout::Opened::new(Instant::now()),
            ending: None,
            launches: Default::default(),
            catalog: HashMap::new(),
        }
    }

    fn launch(&mut self, req: Request, paused: bool) -> std::io::Result<()> {
        if self.pending.len() + self.launches.len() + self.catalog.len() >= MAX_LAUNCHES {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        if !paused && self.model.session().is_some() && self.room.is_none() {
            self.start_program(req)
        } else {
            self.pending.push(req);
            Ok(())
        }
    }

    fn is_empty(&self) -> bool {
        rest::is_empty(
            self.connection.phase,
            &self.model,
            self.pending.len(),
            self.launches.len(),
            self.catalog.len(),
            self.ending.is_some(),
        )
    }

    // Windows picks 450 % for the larger desktop by itself, which would leave no more room than
    // before. At the Mac's own scaling a guest pixel is a Mac pixel. The helper keeps it and gives
    // the former one back at the end.
    fn fit_scale(&mut self, now: Instant) -> std::io::Result<()> {
        if self.scale.asked.is_some()
            || self.scale.refused > 5
            || self.scale.again.is_some_and(|at| now < at)
            || !roomy(self.model.screen())
        {
            return Ok(());
        }
        self.ask(Request::Scale { percent: self.percent })?;
        self.scale.asked = Some(self.number);
        Ok(())
    }

    // Once the desktop has its size and scaling, or has not in time.
    fn start_pending(&mut self, now: Instant) -> std::io::Result<()> {
        let ready = roomy(self.model.screen()) && self.model.scale_percent() == self.percent;
        if self.room.is_some_and(|until| now < until && !ready) {
            return Ok(());
        }
        self.room = None;
        for req in std::mem::take(&mut self.pending) {
            self.start_program(req)?;
        }
        Ok(())
    }

    // A saved shortcut (including the Dock menu) may outlive its Start menu entry.
    // Ask on this session, even on a cold boot. Never launch the target string.
    fn start_program(&mut self, req: Request) -> std::io::Result<()> {
        if let Request::Launch(Launch::App(id)) = req {
            self.ask(Request::Apps { icons: false })?;
            self.catalog.insert(self.number, id);
            Ok(())
        } else {
            self.ask(req)
        }
    }

    fn launch_from_catalog(&mut self, id: &str, a: cells::Answer) -> std::io::Result<Option<&'static str>> {
        let Some(apps) = a.apps.filter(|apps| a.ok && apps.len() <= 2048) else {
            return Ok(Some("Windows could not read the Start menu. Try opening the program again."));
        };
        let Some(app) = apps
            .into_iter()
            .find(|app| app.id == id && control::menu_id(&app.id) && !control::label(&app.name).is_empty())
        else {
            return Ok(Some(
                "This program is no longer in the Windows Start menu. Remove its shortcut in Osmose.",
            ));
        };
        self.ask(Request::Launch(Launch::App(app.id)))?;
        Ok(None)
    }

    fn ask(&mut self, req: Request) -> std::io::Result<()> {
        self.number += 1;
        if matches!(req, Request::Launch(_)) {
            self.launches.insert(self.number);
        }
        if let Request::Icon { id, .. } = &req
            && let Some(cell) = self.model.get(id)
        {
            self.icons.track(self.number, cell);
        }
        writeln!(self.socket, "{}", req.line(self.number))
    }

    fn ask_user(&mut self, req: Request) -> std::io::Result<()> {
        self.number += 1;
        self.controls.track(self.number, &req, &self.model, Instant::now());
        writeln!(self.socket, "{}", req.line(self.number))
    }

    fn publish_layout(&self, s: &Arc<ScreenSession>, seen_focus_seq: u64) {
        let hold = self.controls.has_pending_focus();
        let cells = cells_for_ui(self.model.cells(), hold, self.controls.suppressed_focus());
        let focus_seq = (!hold).then_some(seen_focus_seq);
        let applied = post_layout(s, cells, focus_seq, self.model.clone(), self.explorers.clone());
        wait_for_ui(s, applied);
    }

    fn line(
        &mut self,
        s: &Arc<ScreenSession>,
        desktop: &DesktopSize,
        line: &str,
        seen_focus_seq: u64,
    ) -> std::io::Result<()> {
        if self.ending.is_some() {
            return Ok(());
        }
        let Some(msg) = self.connection.receive(line, Instant::now())? else {
            return writeln!(self.socket, "begin");
        };
        match msg {
            GuestMessage::Hello(hello) => {
                self.model.hello(&hello);
                self.ask(Request::Can { maximize: true })?;
                self.ask(Request::Layout)?;
                self.percent = unsafe { gh_apps_backing_percent() } as u32;
                self.room = Some(Instant::now() + ROOM_WAIT);
                let _ = desktop.set(SizeChange::Large);
                self.fit_scale(Instant::now())?;
            }
            GuestMessage::Display(display) => {
                self.model.display(&display);
                self.fit_scale(Instant::now())?;
                self.start_pending(Instant::now())?;
            }
            GuestMessage::Layout(mut layout) => {
                let explorers = layout::prepare(&mut layout)?;
                self.opened.add(&self.model, &layout, Instant::now())?;
                let reidentified = reidentified_cells(&self.model, &layout);
                self.explorers = explorers;
                let changes = self.model.layout(&layout).changes;
                self.fit_scale(Instant::now())?;
                self.start_pending(Instant::now())?;
                self.icons.prune(&self.model);
                self.controls.on_layout(&self.model);
                let came: Vec<_> = changes
                    .iter()
                    .filter_map(|c| match c {
                        cells::Change::Added(w) if !w.popup && w.owner.is_empty() => Some(w.id.as_str()),
                        _ => None,
                    })
                    .collect();
                if !came.is_empty() && self.fits.allow(Instant::now()) {
                    let (screen, scale) = (self.model.screen(), self.model.scale_percent());
                    for request in fit_row(screen, self.model.cells(), scale, &came) {
                        self.ask(request)?;
                    }
                }
                for change in changes {
                    if let cells::Change::Added(cell) = change
                        && !cell.popup
                    {
                        self.ask(Request::Icon { id: cell.id, size: 64 })?;
                    }
                }
                for id in reidentified {
                    self.ask(Request::Icon { id, size: 64 })?;
                }
            }
            GuestMessage::Desktop(kind) => {
                self.model.desktop(kind);
            }
            GuestMessage::Answer(a) if self.scale.asked == Some(a.re) => {
                // Refused while Windows shows on another monitor for a moment. Asked again on a later tick.
                if !a.ok {
                    self.scale.asked = None;
                    self.scale.refused += 1;
                    // Each layout asks too, and Windows needs a moment to come back.
                    let wait = Duration::from_secs(self.scale.refused.into());
                    self.scale.again = Some(Instant::now() + wait);
                }
                return Ok(());
            }
            GuestMessage::Answer(a) => {
                if let Some(id) = self.catalog.remove(&a.re) {
                    if let Some(error) = self.launch_from_catalog(&id, a)?
                        && self.errors.allow(Instant::now())
                    {
                        update(s, json!({"error":error}));
                    }
                } else if let Some((id, pid)) = self.icons.take(a.re, &self.model) {
                    if let Some(icon) = a.icon.filter(|i| a.ok && i.len() < 128 * 1024) {
                        if let (Some(cell), Some(launch)) = (self.model.get(&id), &s.machine.launch) {
                            static SLOT: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(0);
                            let slot = SLOT.fetch_add(1, Ordering::Relaxed);
                            let _ = control::remember_icon(
                                &launch.run_dir,
                                slot,
                                &cell.app,
                                &cell.exe,
                                &cell.name,
                                &icon,
                            );
                        }
                        update(s, json!({"icon":icon,"id":id,"pid":pid}));
                    }
                } else if self.launches.remove(&a.re) && !a.ok {
                    if self.errors.allow(Instant::now()) {
                        update(
                            s,
                            json!({"error":"Windows could not open this program. Check that it is still installed."}),
                        );
                    }
                } else {
                    let target =
                        (a.ok && self.controls.is_focus(a.re)).then(|| answer_target(line)).flatten();
                    match self.controls.finish(a.re, a.ok, target.as_deref(), &self.model) {
                        ControlOutcome::None => {}
                        ControlOutcome::ConfirmedFocus => self.publish_layout(s, seen_focus_seq),
                        ControlOutcome::Refused { kind, id, pid, error, show_screen } => {
                            let error = error.filter(|_| self.errors.allow(Instant::now()));
                            update(
                                s,
                                json!({
                                    "refused": kind,
                                    "id": id,
                                    "pid": pid,
                                    "error": error,
                                    "show_screen": show_screen && error.is_some(),
                                }),
                            );
                        }
                        ControlOutcome::RedirectedFocus { from, pid, to } => {
                            update(s, json!({"redirected": {"from": from, "pid": pid, "to": to}}));
                        }
                    }
                }
                return Ok(());
            }
            GuestMessage::Other(_) => return Ok(()),
        }
        self.publish_layout(s, seen_focus_seq);
        Ok(())
    }

    fn end(&mut self) -> bool {
        self.ending = Some(Instant::now());
        self.connection.phase != Phase::Waiting && writeln!(self.socket, "end").is_ok()
    }
}

// Keep Kosmodrom at the user's resolution and DPI. A display change can
// change Windows' DPI and the requested packing size yet again. Only fit
// on arrival or make room when the user explicitly selects a covered
// window. Never constrain a manual resize or resize a dialog, popup or minimized window.
// A helper that renames its windows with every line would have them fitted each time.
struct Fits {
    left: f64,
    at: Instant,
}

impl Fits {
    const AT_ONCE: f64 = 8.0;
    const A_SECOND: f64 = 2.0;

    fn new(now: Instant) -> Self {
        Self { left: Self::AT_ONCE, at: now }
    }

    fn allow(&mut self, now: Instant) -> bool {
        let more = now.saturating_duration_since(self.at).as_secs_f64() * Self::A_SECOND;
        self.left = (self.left + more).min(Self::AT_ONCE);
        self.at = now;
        let allowed = self.left >= 1.0;
        self.left -= f64::from(allowed);
        allowed
    }
}

fn fit_row(screen: Size, cells: &[cells::Cell], scale: u32, came: &[&str]) -> Vec<Request> {
    let mut main: Vec<_> = cells
        .iter()
        .filter(|c| !c.popup && c.owner.is_empty() && c.state != cells::State::Minimized)
        .collect();
    if main.len() < 2
        || main.len() > layout::MAX_WINDOWS
        || !main.iter().any(|c| c.state == cells::State::Covered || c.overflow)
        || main.iter().any(|c| !(1..=8192).contains(&c.frame.w) || !(1..=screen.h).contains(&c.frame.h))
    {
        return vec![];
    }
    // Reserve fixed widths first. Small windows keep their width and leave
    // the rest for larger ones. The allowance includes the helper's cell gap.
    const ALLOWANCE: i32 = 8;
    let percent = scale.clamp(100, 500) as i32;
    let count = main.len() as i32;
    let mut free = screen.w - ALLOWANCE * count;
    let minimum = if count == 2 { 320 } else { 320 * percent / 100 };
    main.sort_by_key(|c| (c.resizable, c.frame.w));
    let mut row = None;
    for (i, c) in main.iter().enumerate() {
        let w = free / (count - i as i32);
        if c.resizable && c.frame.w > w {
            row = Some(w);
            break;
        }
        free -= c.frame.w;
    }
    let Some(row) = row else { return vec![] };
    // Where their heights allow more than one row, the windows can stay wider. The helper has them
    // in the order of the layout, and keeps clear of the taskbar.
    let points = |n: i32| n * percent / 100;
    let largest = |may: &dyn Fn(&cells::Cell) -> bool, least: i32| {
        let windows: Vec<_> = cells
            .iter()
            .filter(|c| main.iter().any(|m| m.id == c.id))
            .map(|c| pack::Window { w: c.frame.w + ALLOWANCE, h: c.frame.h + ALLOWANCE, may: may(c) })
            .collect();
        pack::largest(&windows, screen.w, screen.h - points(48), least + ALLOWANCE, points(480))
            .map(|(w, h)| (w - ALLOWANCE, h - ALLOWANCE))
    };
    // The window that came last gives way, and those already open stay as they are. When it would
    // become too small for that, all of them share.
    // The helper may call a new window covered at first, and only later the one without room.
    let newest = |c: &cells::Cell| c.overflow || came.contains(&c.id.as_str());
    let last = largest(&|c| c.resizable && newest(c), points(640));
    let size = last.or_else(|| {
        let row = (row >= minimum).then_some((row, screen.h));
        largest(&|c| c.resizable, minimum).filter(|size| row.is_none_or(|row| size.0 > row.0)).or(row)
    });
    let Some((w, h)) = size else { return vec![] };
    main.iter()
        .filter(|c| c.resizable && (newest(c) || last.is_none()) && (c.frame.w > w || c.frame.h > h))
        .map(|c| Request::Resize { id: c.id.clone(), w: c.frame.w.min(w), h: c.frame.h.min(h) })
        .collect()
}

fn reveal_for_focus(screen: Size, cells: &[cells::Cell], scale: u32, id: &str) -> Vec<Request> {
    if cells.iter().any(|c| c.id == id && !c.popup && c.owner.is_empty() && c.state == cells::State::Covered)
    {
        fit_row(screen, cells, scale, &[id])
    } else {
        vec![]
    }
}

fn controller(s: Arc<ScreenSession>, run: PathBuf, rx: mpsc::Receiver<Event>, tx: mpsc::SyncSender<Event>) {
    let desktop = DesktopSize::new(s.machine.id.clone(), run.clone());
    // Until the former size is back. A quit waits for it too, also when Show Screen asked.
    let mut going_back: Option<mpsc::Receiver<()>> = None;
    let mut epoch = 0;
    let mut reopen = None;
    let mut next = None;
    let mut session: Option<Session> = None;
    let mut error = None;
    let mut seen_focus_seq = FOCUS_SEQ.load(Ordering::Acquire);
    let mut rest_link = rest::RestLink::default();
    let active = run.join("apps.active");
    let folder = Path::new(&s.machine.folder);
    loop {
        let event = if RETURN_TO_DESKTOP.swap(false, Ordering::AcqRel) {
            Some(Event::Command("desktop".into()))
        } else if next.is_some() {
            next.take()
        } else if session.is_some() {
            rx.recv_timeout(Duration::from_secs(1)).ok()
        } else {
            rx.recv().ok()
        };
        if matches!(event, Some(Event::Quit)) || s.stopping.load(Ordering::Acquire) {
            if let Some(mut old) = session.take() {
                rest_link.closed(&s);
                if old.ending.is_none() {
                    old.end();
                }
                going_back = Some(desktop.set(SizeChange::Back));
            }
            // `stop` waits for this, but not for long.
            if let Some(done) = going_back {
                let _ = done.recv();
            }
            break;
        }
        let mut finished = false;
        let mut paused = s.status.lock().unwrap().state == "paused";
        let result = (|| -> std::io::Result<()> {
            match event {
                Some(Event::Command(key)) if key == "desktop" => {
                    reopen = None;
                    next = None;
                    rest_link.screen(&s);
                    if let Some(sess) = &mut session {
                        if sess.ending.is_none() {
                            finished = !sess.end();
                            if !finished {
                                update(
                                    &s,
                                    json!({"notice":"Returning to the Windows desktop…","suspended":true,"activate":true}),
                                );
                            }
                        }
                    } else {
                        update(&s, json!({"desktop":true,"activate":true}));
                    }
                }
                Some(Event::Command(key)) if folder.join("app-windows").is_file() => {
                    let Some(req) = program(&key) else { return Ok(()) };
                    rest_link.opening(&s, paused);
                    paused = s.status.lock().unwrap().state == "paused";
                    if let Some(sess) = &mut session {
                        if sess.ending.is_some() {
                            // A second Open can arrive while Windows restores the desktop.
                            // The controller starts a new session after the old one exits.
                            reopen = Some(key);
                        } else {
                            sess.launch(req, paused)?;
                            update(&s, json!({"activate":true}));
                        }
                    } else {
                        let socket = UnixStream::connect(run.join("apps.sock"))?;
                        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
                        epoch += 1;
                        reader(socket.try_clone()?, epoch, tx.clone());
                        session = Some(Session::new(socket, req));
                        let _ = std::fs::write(&active, b"");
                        s.use_metal.store(true, Ordering::Release);
                        s.apps.store(true, Ordering::Release);
                        update(
                            &s,
                            json!({"begin":true,"activate":true,"folder":s.machine.folder,"notice":Notice::Waiting.text()}),
                        );
                    }
                }
                Some(Event::AskFocus(id, seq)) => {
                    seen_focus_seq = seq;
                    if s.cells.lock().unwrap().cells().iter().find(|c| c.focus).is_some_and(|c| c.id != id) {
                        s.input.lock().unwrap().transfers.input_may_change_target();
                    }
                    if let Some(sess) = &mut session
                        && sess.ending.is_none()
                        && !paused
                        && !sess.connection.notice.suspended()
                        && sess.connection.phase == Phase::Running
                        && sess.model.desktop_now() == Desktop::Normal
                    {
                        for resize in reveal_for_focus(
                            sess.model.screen(),
                            sess.model.cells(),
                            sess.model.scale_percent(),
                            &id,
                        ) {
                            sess.ask(resize)?;
                        }
                        sess.ask_user(Request::Focus { id })?
                    }
                }
                Some(Event::AskBlur(seq)) => {
                    seen_focus_seq = seq;
                    s.input.lock().unwrap().transfers.input_may_change_target();
                    if let Some(sess) = &mut session
                        && sess.ending.is_none()
                        && !paused
                        && !sess.connection.notice.suspended()
                        && sess.connection.phase == Phase::Running
                        && sess.model.desktop_now() == Desktop::Normal
                    {
                        sess.ask_user(Request::Blur)?
                    }
                }
                Some(Event::Ask(req)) => {
                    if matches!(req, Request::Text { .. } | Request::Close { .. } | Request::Minimize { .. })
                    {
                        s.input.lock().unwrap().transfers.input_may_change_target();
                    }
                    if let Some(sess) = &mut session
                        && sess.ending.is_none()
                        && !paused
                        && !sess.connection.notice.suspended()
                        && sess.connection.phase == Phase::Running
                        && sess.model.desktop_now() == Desktop::Normal
                    {
                        sess.ask_user(req)?
                    }
                }
                Some(Event::Line(seq, line, done)) if seq == epoch => {
                    let _ = done.send(());
                    if let Some(sess) = &mut session {
                        if line == "stopped" {
                            finished = true;
                        } else {
                            sess.line(&s, &desktop, &line, seen_focus_seq)?;
                        }
                    }
                }
                Some(Event::Gone(seq)) if seq == epoch && session.is_some() => finished = true,
                Some(Event::Wake) => {
                    if paused && session.is_some() {
                        rest_link.wake_paused(&s, Instant::now());
                    }
                }
                Some(Event::Connected) => {
                    rest_link.on_reconnected();
                    if session.is_none() && !s.apps.load(Ordering::Acquire) {
                        rest_link.screen(&s);
                    }
                }
                _ => {}
            }
            if let Some(sess) = &mut session {
                if finished && sess.ending.is_none() {
                    return Err(std::io::ErrorKind::ConnectionReset.into());
                }
                if let Some(end) = sess.ending {
                    finished |= paused || end.elapsed() >= Duration::from_secs(3);
                    return Ok(());
                }
                let now = Instant::now();
                if let Some(notice) = sess.connection.tick(now, paused)? {
                    if !paused {
                        rest_link.on_resumed();
                    }
                    update(
                        &s,
                        json!({"notice":notice.text(),"suspended":notice.suspended(),"paused":paused}),
                    );
                }
                if sess.connection.phase == Phase::Running {
                    sess.controls.expire_focus(now);
                    if paused {
                        // Windows stands still too, and its answer is still to come.
                        sess.room = sess.room.map(|_| now + ROOM_WAIT);
                    } else {
                        sess.fit_scale(now)?;
                        sess.start_pending(now)?;
                    }
                }
                if sess.connection.ping_due(now) {
                    writeln!(sess.socket, "ping")?;
                }
                rest_link.observe(&s, sess.is_empty(), paused, now);
            }
            Ok(())
        })();
        if let Err(e) = result {
            finished = true;
            if let Some(sess) = &mut session {
                if sess.ending.is_none() {
                    error = Some(sess.connection.failure(e.kind()));
                    // A rejected layout can still have a live overlay. Give it the same
                    // bounded wait for "stopped" as Show Screen.
                    if sess.end() && !paused && e.kind() != std::io::ErrorKind::ConnectionReset {
                        update(&s, json!({"notice":"Returning to the Windows desktop…","suspended":true}));
                        finished = false;
                    }
                }
            } else {
                error = Some(
                    "The Osmose port is unavailable. Enable Osmose and restart this machine to add the port.",
                );
            }
        }
        if finished {
            rest_link.closed(&s);
            if let Some(sess) = session.take() {
                let _ = sess.socket.shutdown(Shutdown::Both);
            }
            let _ = std::fs::remove_file(&active);
            s.apps.store(false, Ordering::Release);
            going_back = Some(desktop.set(SizeChange::Back));
            let applied = post(&s, json!({"desktop":true,"error":error.take()}), Some(Model::new()));
            wait_for_ui(&s, applied);
            next = reopen.take().map(Event::Command);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_viewer_opened_after_a_crash_hears_nothing_of_the_last_session() {
        for left in [
            &b""[..],
            b"stopped\n",
            // The second half of a title cut in the middle of a letter, whole records, and one cut off.
            b"\xbcnchen\"}]}\n{\"t\":\"pong\"}\n{\"t\":\"hello\"}\nstopped\n{\"t\":\"lay",
        ] {
            let (ours, mut helper) = UnixStream::pair().unwrap();
            let (tx, rx) = mpsc::sync_channel(4);
            reader(ours, 7, tx);
            helper.write_all(left).unwrap();
            helper.write_all(b"ready\n{\"t\":\"pong\"}\n").unwrap();
            for want in ["ready", "{\"t\":\"pong\"}"] {
                let Event::Line(7, line, done) = rx.recv().unwrap() else { panic!("no line") };
                assert_eq!(line, want);
                done.send(()).unwrap();
            }
            drop(helper);
            assert!(matches!(rx.recv().unwrap(), Event::Gone(7)));
        }
    }

    #[test]
    fn the_large_screen_is_let_go_even_when_its_machine_cannot_be_read() {
        let run = tempfile::tempdir().unwrap();
        let gone = || Err("no such machine".to_owned());
        let mut room = None;
        assert!(change_size(gone(), run.path(), SizeChange::Back, &mut room).is_ok(), "nothing to give back");
        assert!(change_size(gone(), run.path(), SizeChange::Large, &mut room).is_err());
        assert!(room.is_some());
        assert!(change_size(gone(), run.path(), SizeChange::Back, &mut room).is_err());
        assert!(room.is_none());
        assert!(Room::take(run.path(), Duration::ZERO).unwrap().is_some());
    }

    #[test]
    fn app_windows_end_waits_only_for_a_helper_that_started() {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut session = Session::new(socket, program("calc.exe").unwrap());
        assert!(!session.end());
        session.connection.phase = Phase::Running;
        assert!(session.end());
        assert!(session.ending.is_some());
        assert_eq!(control::record(&mut BufReader::new(peer), 1024).unwrap(), "end");
    }

    #[test]
    fn app_windows_launch_budget_includes_queued_and_unanswered_requests() {
        let (socket, _peer) = UnixStream::pair().unwrap();
        let req = program("calc.exe").unwrap();
        let mut session = Session::new(socket, req.clone());
        for _ in 1..MAX_LAUNCHES {
            session.launch(req.clone(), false).unwrap();
        }
        assert!(session.launch(req.clone(), false).is_err());
        for request in std::mem::take(&mut session.pending) {
            session.ask(request).unwrap();
        }
        assert!(session.launch(req.clone(), false).is_err());
        session.launches.remove(&1);
        session.launch(req, false).unwrap();
    }

    #[test]
    fn app_windows_launch_while_paused_waits_for_resume() {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(peer);
        let now = Instant::now();
        let mut session = Session::new(socket, program("calc.exe").unwrap());
        session.pending.clear();
        session.model.hello(&cells::Hello {
            session: "1".into(),
            screen: Size { w: 5120, h: 2880 },
            scale: 200,
        });
        session.percent = 200;
        session.launch(program("notepad.exe").unwrap(), true).unwrap();
        assert_eq!(session.pending.len(), 1);
        session.start_pending(now).unwrap();
        assert!(session.pending.is_empty());
        assert!(control::record(&mut reader, 1024).unwrap().contains("notepad.exe"));
    }

    #[test]
    fn app_windows_first_program_waits_for_the_larger_desktop_but_not_for_long() {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(peer);
        let now = Instant::now();
        let hello = |w, h| cells::Hello { session: "1".into(), screen: Size { w, h }, scale: 200 };
        let mut session = Session::new(socket, program("calc.exe").unwrap());
        session.model.hello(&hello(1920, 1080));
        session.room = Some(now + ROOM_WAIT);
        session.percent = 200;
        session.fit_scale(now).unwrap();
        session.start_pending(now).unwrap();
        session.launch(program("notepad.exe").unwrap(), false).unwrap();
        assert_eq!(session.pending.len(), 2);
        // The size comes first, with a scaling of Windows' own choice.
        session.model.hello(&cells::Hello { scale: 450, ..hello(5120, 2880) });
        for _ in 0..2 {
            session.fit_scale(now).unwrap();
        }
        session.start_pending(now).unwrap();
        assert_eq!(session.pending.len(), 2);
        assert_eq!(control::record(&mut reader, 1024).unwrap(), Request::Scale { percent: 200 }.line(1));
        session.model.hello(&hello(5120, 2880));
        session.start_pending(now).unwrap();
        for name in ["calc.exe", "notepad.exe"] {
            assert!(control::record(&mut reader, 1024).unwrap().contains(name));
        }
        session.model.hello(&hello(1920, 1080));
        session.launch(program("explorer.exe").unwrap(), false).unwrap();
        assert!(control::record(&mut reader, 1024).unwrap().contains("explorer.exe"));
        session.room = Some(now + ROOM_WAIT);
        session.launch(program("calc.exe").unwrap(), false).unwrap();
        session.start_pending(now + ROOM_WAIT).unwrap();
        assert!(session.pending.is_empty() && session.room.is_none());
    }

    #[test]
    fn app_windows_reader_delivers_complete_records_in_order_under_back_pressure() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        reader(socket, 7, tx);
        peer.write_all(b"ready\none\ntwo\npartial").unwrap();
        drop(peer);
        for expected in ["ready", "one", "two"] {
            let Event::Line(7, line, done) = rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
                panic!()
            };
            assert_eq!(line, expected);
            assert!(rx.try_recv().is_err());
            done.send(()).unwrap();
        }
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Event::Gone(7))));
    }

    #[test]
    fn app_windows_saved_menu_launch_needs_a_current_catalog_id_and_ignores_target() {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(peer);
        let mut session = Session::new(socket, program("menu:Tools/Editor").unwrap());
        session.start_program(session.pending[0].clone()).unwrap();
        let line = control::record(&mut reader, 1024).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            json!({"t":"apps","n":1,"icons":false})
        );
        let id = session.catalog.remove(&1).unwrap();
        let answer =
            |apps| cells::Answer { re: 1, ok: true, error: String::new(), apps: Some(apps), icon: None };
        assert!(session.launch_from_catalog(&id, answer(vec![])).unwrap().unwrap().contains("no longer"));
        assert!(session.launches.is_empty());
        let app = cells::App {
            id: id.clone(),
            name: "Editor".into(),
            target: "ignored.exe".into(),
            icon: String::new(),
            minor: false,
        };
        assert!(session.launch_from_catalog(&id, answer(vec![app])).unwrap().is_none());
        let line = control::record(&mut reader, 1024).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            json!({"t":"launch","n":2,"app":"Tools/Editor"})
        );
    }

    fn notepad() -> cells::Cell {
        let line = include_str!("../../../../linux/app-core/tests/app_windows_lines/helper-lines.jsonl")
            .lines()
            .nth(2)
            .unwrap();
        let GuestMessage::Layout(layout) = cells::parse_guest_line(line, cells::MOST_LINE_BYTES).unwrap()
        else {
            panic!()
        };
        layout.cells[0].clone()
    }

    #[test]
    fn app_windows_input_uses_the_real_frame_and_windows_key_codes() {
        use guesthouse_core::input::{Fit, Input};
        let mut editor = notepad();
        editor.cell = cells::Rect { x: 0, y: 0, w: 825, h: 591 };
        editor.frame = cells::Rect { x: 480, y: 30, ..editor.cell };
        let screen = Size { w: 1920, h: 1080 };
        let p = cells::guest_point(&editor, Surface { w: 550., h: 394. }, 150., 254., screen);
        assert_eq!((p.x, p.y), (705, 411));
        let mut input = Input::default();
        let fit = Fit { view_width: 1920., view_height: 1080., picture_width: 1920., picture_height: 1080. };
        let events = input.pointer(fit, p.x.into(), p.y.into());
        assert_eq!(events.len(), 2);
        for (code, qcode) in [(4, "h"), (14, "e"), (37, "l"), (37, "l"), (31, "o")] {
            for down in [true, false] {
                let key = input.key(code, down);
                assert_eq!(key[0]["data"]["key"]["data"], qcode);
                assert_eq!(key[0]["data"]["down"], down);
            }
        }
        assert!(input.release_all().is_empty());
    }

    #[test]
    fn app_windows_fit_only_an_obscured_pair_of_independent_windows() {
        let mut a = notepad();
        a.frame.w = 1250;
        a.resizable = true;
        let mut b = a.clone();
        b.id = "2".into();
        let size = Size { w: 1920, h: 1080 };
        assert!(fit_row(size, &[a.clone(), b.clone()], 150, &[]).is_empty());
        b.state = cells::State::Covered;
        let fit = fit_row(size, &[a.clone(), b.clone()], 150, &[]);
        assert_eq!(fit.len(), 2);
        assert!(fit.iter().all(|r| matches!(r, Request::Resize { w: 952, .. })));
        b.owner = a.id.clone();
        assert!(fit_row(size, &[a.clone(), b.clone()], 150, &[]).is_empty());
        b.owner.clear();
        b.state = cells::State::Minimized;
        assert!(fit_row(size, &[a, b], 150, &[]).is_empty());
    }

    #[test]
    fn app_windows_share_one_row_without_growing_small_or_resizing_fixed_windows() {
        let mut screen = Size { w: 2560, h: 1080 };
        let mut row: Vec<_> = (1..=4).map(|id| cells::Cell { id: id.to_string(), ..notepad() }).collect();
        row[0].frame.w = 360;
        row[1].frame.w = 700;
        row[1].resizable = false;
        row[2].state = cells::State::Covered;
        row[3].frame.h = 701;
        let fit = reveal_for_focus(screen, &row, 150, "3");
        assert_eq!(
            fit,
            [
                Request::Resize { id: "3".into(), w: 734, h: 593 },
                Request::Resize { id: "4".into(), w: 734, h: 701 },
            ]
        );
        // Two rows hold them as they are.
        screen.h = 1440;
        assert!(reveal_for_focus(screen, &row, 150, "3").is_empty());
        screen.h = 1080;
        assert!(fit_row(screen, &row, 250, &[]).is_empty());
        row[2].state = cells::State::Shown;
        assert!(fit_row(screen, &row, 150, &[]).is_empty());
        row[2].overflow = true;
        row[1].frame.w = 2200;
        assert!(fit_row(screen, &row, 150, &[]).is_empty());
    }

    #[test]
    fn app_windows_newcomer_gives_way_before_the_windows_already_open() {
        let screen = Size { w: 5120, h: 2880 };
        let window = |id: &str, w, h| {
            let mut one = cells::Cell { id: id.into(), ..notepad() };
            (one.frame.w, one.frame.h, one.resizable) = (w, h, true);
            one
        };
        let mut row = [window("1", 2978, 1500), window("2", 1272, 1856), window("3", 5120, 2664)];
        row[0].state = cells::State::Covered;
        row[2].overflow = true;
        let [Request::Resize { id, w, h }] = &fit_row(screen, &row, 200, &[])[..] else { panic!() };
        assert!(id == "3" && *w >= 2000 && (960..1392).contains(h), "{id} {w}x{h}");
        // Three as large as that have to share.
        row[0].frame.h = 2664;
        row[1].frame = cells::Rect { w: 1900, h: 2664, ..row[1].frame };
        assert!(fit_row(screen, &row, 200, &[]).len() > 1);
    }

    #[test]
    fn app_windows_newcomer_reported_as_covered_spares_the_open_window() {
        let screen = Size { w: 5120, h: 2880 };
        let mut row = [notepad(), notepad()];
        (row[0].id, row[0].frame.w, row[0].frame.h, row[0].resizable) = ("1".into(), 3000, 1800, true);
        (row[1].id, row[1].frame.w, row[1].frame.h, row[1].resizable) = ("2".into(), 2600, 1800, true);
        row[1].state = cells::State::Covered;
        let fit = fit_row(screen, &row, 200, &["2"]);
        assert!(matches!(&fit[..], [Request::Resize { id, w, .. }] if id == "2" && *w > 2000), "{fit:?}");
    }

    #[test]
    fn app_windows_fits_are_few_for_a_helper_that_renames_its_windows() {
        let now = Instant::now();
        let mut fits = Fits::new(now);
        assert_eq!((0..100).filter(|_| fits.allow(now)).count(), 8);
        assert!(fits.allow(now + Duration::from_secs(1)));
    }

    #[test]
    fn app_windows_a_refused_scale_is_asked_for_again_but_not_forever() {
        let (socket, _peer) = UnixStream::pair().unwrap();
        let mut session = Session::new(socket, program("calc.exe").unwrap());
        let screen = Size { w: 5120, h: 2880 };
        session.model.hello(&cells::Hello { session: "1".into(), screen, scale: 450 });
        session.percent = 200;
        let now = Instant::now();
        for _ in 0..20 {
            session.fit_scale(now).unwrap();
            if session.scale.asked.take().is_some() {
                session.scale.refused += 1;
            }
        }
        assert_eq!(session.number, 6);
        session.scale =
            ScaleAsk { refused: 1, again: Some(now + Duration::from_secs(1)), ..Default::default() };
        session.fit_scale(now).unwrap();
        assert_eq!(session.number, 6);
        session.fit_scale(now + Duration::from_secs(1)).unwrap();
        assert_eq!(session.number, 7);
    }

    #[test]
    fn app_windows_fit_three_large_windows_only_once_and_leave_dialogs_alone() {
        let screen = Size { w: 1920, h: 1080 };
        let mut row: Vec<_> = (1..=5).map(|id| cells::Cell { id: id.to_string(), ..notepad() }).collect();
        row[0].overflow = true;
        row[3].owner = "2".into();
        row[4].state = cells::State::Minimized;
        let requests = fit_row(screen, &row, 150, &[]);
        assert_eq!(requests.len(), 3);
        for (c, req) in row.iter_mut().zip(requests) {
            assert_eq!(req, Request::Resize { id: c.id.clone(), w: 632, h: 593 });
            c.frame.w = 632;
        }
        assert!(fit_row(screen, &row, 150, &[]).is_empty());
    }
    #[test]
    fn app_windows_selecting_a_covered_modal_editor_only_shrinks_the_explorer() {
        let screen = Size { w: 1920, h: 1080 };
        let mut editor = notepad();
        editor.frame.w = 1426;
        editor.resizable = false;
        editor.state = cells::State::Covered;
        let mut explorer = notepad();
        explorer.id = "explorer".into();
        explorer.frame.w = 825;
        explorer.frame.h = 591;
        explorer.overflow = true;
        explorer.resizable = true;
        let cells = [editor, explorer];
        assert!(reveal_for_focus(screen, &cells, 150, "explorer").is_empty());
        assert_eq!(
            reveal_for_focus(screen, &cells, 150, &cells[0].id),
            [Request::Resize { id: "explorer".into(), w: 478, h: 591 }]
        );
    }

    #[test]
    fn app_windows_launch_only_known_programs_or_start_menu_ids() {
        assert_eq!(
            program("notepad.exe"),
            Some(Request::Launch(Launch::Path { path: "notepad.exe".into(), args: String::new() }))
        );
        assert_eq!(
            program("menu:Utilities/Editor"),
            Some(Request::Launch(Launch::App("Utilities/Editor".into())))
        );
        assert_eq!(program("desktop"), None);
        assert_eq!(program("arbitrary.exe"), None);
        assert_eq!(program("menu:"), None);
        assert_eq!(program("menu:/Utilities"), None);
        assert_eq!(program("menu:Tools/Editor\0Other"), None);
        assert_eq!(
            program("menu:aumid:Contoso.Editor_8wekyb3d8bbwe!App"),
            Some(Request::Launch(Launch::App("aumid:Contoso.Editor_8wekyb3d8bbwe!App".into())))
        );
        assert_eq!(program("menu:aumid:Contoso.Editor_8wekyb3d8bbwe!App /c calc"), None);
        assert_eq!(program("aumid:Contoso.Editor_8wekyb3d8bbwe!App"), None);
    }

    #[test]
    fn packaged_entry_launched_only_after_fresh_catalog_match() {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(peer);
        let aumid = "aumid:Contoso.Editor_8wekyb3d8bbwe!App";
        let mut session = Session::new(socket, program(&format!("menu:{aumid}")).unwrap());
        session.start_program(session.pending[0].clone()).unwrap();
        let line = control::record(&mut reader, 1024).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            json!({"t":"apps","n":1,"icons":false})
        );
        let id = session.catalog.remove(&1).unwrap();
        let answer =
            |apps| cells::Answer { re: 1, ok: true, error: String::new(), apps: Some(apps), icon: None };
        // Missing from fresh catalog: refused.
        assert!(session.launch_from_catalog(&id, answer(vec![])).unwrap().unwrap().contains("no longer"));
        // Exact fresh catalog match: launched by opaque app id, never by target.
        let app = cells::App {
            id: aumid.into(),
            name: "Contoso Editor".into(),
            target: r"C:\evil.exe".into(),
            icon: String::new(),
            minor: false,
        };
        assert!(session.launch_from_catalog(&id, answer(vec![app])).unwrap().is_none());
        let line = control::record(&mut reader, 1024).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            json!({"t":"launch","n":2,"app":aumid})
        );
    }

    #[test]
    fn late_identity_change_requests_fresh_icon() {
        let mut frame = notepad();
        frame.id = "42".into();
        frame.pid = 777;
        frame.exe = "ApplicationFrameHost.exe".into();
        frame.app = r"C:\Windows\System32\ApplicationFrameHost.exe".into();
        frame.name = "Application Frame Host".into();
        let model = model_with(vec![frame.clone()]);

        // Title-only change does not re-request icon.
        let mut same_app = frame.clone();
        same_app.title = "New Title".into();
        let layout_same = cells::Layout { seq: 2, screen: Size { w: 1920, h: 1080 }, cells: vec![same_app] };
        assert!(reidentified_cells(&model, &layout_same).is_empty());

        // Late CoreWindow replaces temporary frame-host identity with real packaged AUMID.
        let mut resolved = frame;
        resolved.app = "aumid:Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into();
        resolved.name = "Calculator".into();
        let layout_resolved =
            cells::Layout { seq: 3, screen: Size { w: 1920, h: 1080 }, cells: vec![resolved] };
        assert_eq!(reidentified_cells(&model, &layout_resolved), vec!["42".to_owned()]);
    }

    fn model_with(cells: Vec<cells::Cell>) -> Model {
        let mut model = Model::new();
        model.layout(&cells::Layout { seq: 1, screen: Size { w: 1920, h: 1080 }, cells });
        model
    }

    #[test]
    fn denied_close_preserves_window_and_reports_failure() {
        let mut editor = notepad();
        editor.id = "10".into();
        editor.pid = 500;
        let model = model_with(vec![editor]);
        let mut controls = Controls::default();
        let now = Instant::now();
        controls.track(4, &Request::Close { id: "10".into() }, &model, now);
        let outcome = controls.finish(4, false, None, &model);
        assert!(matches!(
            outcome,
            ControlOutcome::Refused {
                kind: "close",
                ref id,
                pid: 500,
                error: Some(_),
                show_screen: true
            } if id == "10"
        ));
        assert!(model.get("10").is_some());
    }

    #[test]
    fn focus_of_disabled_owner_never_replays_into_owner() {
        let mut owner = notepad();
        owner.id = "10".into();
        owner.pid = 500;
        owner.focus = false;
        let mut modal = notepad();
        modal.id = "20".into();
        modal.pid = 500;
        modal.owner = "10".into();
        modal.focus = true;
        let model = model_with(vec![owner, modal]);
        let mut controls = Controls::default();
        let now = Instant::now();
        controls.track(5, &Request::Focus { id: "10".into() }, &model, now);
        let target = answer_target(r#"{"t":"answer","re":5,"ok":true,"target":"20"}"#);
        assert_eq!(target.as_deref(), Some("20"));
        assert_eq!(
            controls.finish(5, true, target.as_deref(), &model),
            ControlOutcome::RedirectedFocus { from: "10".into(), pid: 500, to: Some("20".into()) }
        );
    }

    #[test]
    fn superseded_or_blurred_focus_and_stale_incarnation_are_ignored() {
        let mut a = notepad();
        a.id = "10".into();
        a.pid = 100;
        a.focus = false;
        let mut b = a.clone();
        b.id = "20".into();
        b.pid = 200;
        let model = model_with(vec![a.clone(), b.clone()]);
        let mut controls = Controls::default();

        // Focus A superseded by focus B: late failure of A is ignored; failure of B reports refusal.
        let now = Instant::now();
        controls.track(1, &Request::Focus { id: "10".into() }, &model, now);
        controls.track(2, &Request::Focus { id: "20".into() }, &model, now);
        assert_eq!(controls.finish(1, false, None, &model), ControlOutcome::None);
        assert!(matches!(
            controls.finish(2, false, None, &model),
            ControlOutcome::Refused { kind: "focus", ref id, pid: 200, error: Some(_), show_screen: true }
                if id == "20"
        ));

        // Blur cancels pending focus.
        controls.track(3, &Request::Focus { id: "10".into() }, &model, now);
        controls.track(4, &Request::Blur, &model, now);
        assert_eq!(controls.finish(3, false, None, &model), ControlOutcome::None);

        // Process incarnation change prunes pending close/resize.
        controls.track(5, &Request::Close { id: "10".into() }, &model, now);
        let mut reused = a;
        reused.pid = 999;
        let next = model_with(vec![reused, b]);
        controls.prune(&next);
        assert_eq!(controls.finish(5, false, None, &next), ControlOutcome::None);
    }

    #[test]
    fn denied_user_resize_and_minimize_reconcile_without_modal_error() {
        let mut editor = notepad();
        editor.id = "10".into();
        editor.pid = 500;
        editor.state = cells::State::Shown;
        let model = model_with(vec![editor]);
        let mut controls = Controls::default();

        let now = Instant::now();
        controls.track(1, &Request::Resize { id: "10".into(), w: 200, h: 200 }, &model, now);
        assert_eq!(
            controls.finish(1, false, None, &model),
            ControlOutcome::Refused {
                kind: "resize",
                id: "10".into(),
                pid: 500,
                error: None,
                show_screen: false,
            }
        );

        controls.track(2, &Request::Minimize { id: "10".into() }, &model, now);
        assert_eq!(
            controls.finish(2, false, None, &model),
            ControlOutcome::Refused {
                kind: "minimize",
                id: "10".into(),
                pid: 500,
                error: None,
                show_screen: false,
            }
        );
    }

    #[test]
    fn app_windows_blur_serializes_and_older_helper_refusal_is_harmless() {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(peer);
        let mut session = Session::new(socket, program("notepad.exe").unwrap());
        session.ask(Request::Blur).unwrap();
        let line = control::record(&mut reader, 1024).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&line).unwrap(), json!({"t":"blur","n":1}));
        // An older helper that does not know "blur" answers ok:false; the session continues cleanly.
        let now = Instant::now();
        assert!(session.connection.receive("ready", now).unwrap().is_none());
        let hello = cells::hello_line("s1", Size { w: 1920, h: 1080 }, 150);
        assert!(matches!(session.connection.receive(&hello, now), Ok(Some(GuestMessage::Hello(_)))));
        let refusal = cells::answer_line(1, false, "this helper does not know the request blur");
        let msg = session.connection.receive(&refusal, now).unwrap().unwrap();
        let GuestMessage::Answer(a) = msg else { panic!("expected answer") };
        assert!(
            !a.ok
                && !session.catalog.contains_key(&a.re)
                && !session.icons.contains(a.re)
                && !session.launches.contains(&a.re)
        );
    }

    #[test]
    fn app_windows_text_serializes_unicode_and_older_helper_refusal_is_harmless() {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(peer);
        let mut session = Session::new(socket, program("notepad.exe").unwrap());
        session.ask(Request::Text { id: "65814".into(), text: "@é€😀".into() }).unwrap();
        let line = control::record(&mut reader, 1024).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            json!({"id":"65814","t":"text","n":1,"text":"@é€😀"})
        );
        session.ask(Request::Text { id: String::new(), text: "ok".into() }).unwrap();
        let legacy = control::record(&mut reader, 1024).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&legacy).unwrap(),
            json!({"t":"text","n":2,"text":"ok"})
        );
        let now = Instant::now();
        assert!(session.connection.receive("ready", now).unwrap().is_none());
        let hello = cells::hello_line("s1", Size { w: 1920, h: 1080 }, 150);
        assert!(matches!(session.connection.receive(&hello, now), Ok(Some(GuestMessage::Hello(_)))));
        let refusal = cells::answer_line(1, false, "this helper does not know the request text");
        let GuestMessage::Answer(a) = session.connection.receive(&refusal, now).unwrap().unwrap() else {
            panic!("expected answer")
        };
        assert!(!a.ok && !session.launches.contains(&a.re));
    }

    #[test]
    fn app_windows_text_action_splits_long_unicode_at_scalar_boundaries() {
        let emoji65 = "😀".repeat(65);
        let reqs = text_requests(&format!("65814\n{emoji65}"));
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0], Request::Text { id: "65814".into(), text: "😀".repeat(64) });
        assert_eq!(reqs[1], Request::Text { id: "65814".into(), text: "😀".into() });

        let shifted = format!("a{}", "😀".repeat(65));
        let reqs = text_requests(&format!("65814\n{shifted}"));
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0], Request::Text { id: "65814".into(), text: format!("a{}", "😀".repeat(63)) });
        assert_eq!(reqs[1], Request::Text { id: "65814".into(), text: "😀😀".into() });
        for req in &reqs {
            let Request::Text { text, .. } = req else { panic!() };
            assert!(text.encode_utf16().count() <= 128);
        }
        assert!(text_requests("bad\nabc").is_empty());
        assert!(text_requests("65814\nab\nc").is_empty());
        assert_eq!(text_requests("legacy"), vec![Request::Text { id: String::new(), text: "legacy".into() }]);
    }

    #[test]
    fn old_layout_cannot_release_queued_keys_before_newest_focus_answer() {
        let mut a = notepad();
        a.id = "10".into();
        a.pid = 100;
        a.focus = true;
        let mut b = a.clone();
        b.id = "20".into();
        b.pid = 200;
        b.focus = false;
        let mut model = model_with(vec![a.clone(), b.clone()]);
        let mut controls = Controls::default();
        let t0 = Instant::now();

        // User selects B; focus request #10 is in flight.
        controls.track(10, &Request::Focus { id: "20".into() }, &model, t0);
        assert!(controls.has_pending_focus());

        // An earlier layout arrives claiming B has focus while Windows has already gone to A.
        let mut stale_a = a.clone();
        stale_a.focus = false;
        let mut stale_b = b.clone();
        stale_b.focus = true;
        model.layout(&cells::Layout {
            seq: 2,
            screen: Size { w: 1920, h: 1080 },
            cells: vec![stale_a, stale_b],
        });
        controls.on_layout(&model);

        // Focus stays withheld while #10 is pending, so AppKit cannot replay queued keys.
        let ui_cells = cells_for_ui(model.cells(), controls.has_pending_focus(), controls.suppressed_focus());
        assert!(ui_cells.iter().all(|c| !c.focus));

        // Refusal still fires despite the stale layout, and suppresses stale B.focus until the next layout.
        assert!(matches!(
            controls.finish(10, false, None, &model),
            ControlOutcome::Refused { kind: "focus", ref id, pid: 200, error: Some(_), show_screen: true }
                if id == "20"
        ));
        assert!(!controls.has_pending_focus());
        let after_refusal =
            cells_for_ui(model.cells(), controls.has_pending_focus(), controls.suppressed_focus());
        assert!(after_refusal.iter().all(|c| !c.focus));

        // A fresh layout after the refusal clears suppression.
        model.layout(&cells::Layout {
            seq: 3,
            screen: Size { w: 1920, h: 1080 },
            cells: vec![a.clone(), b.clone()],
        });
        controls.on_layout(&model);
        assert!(controls.suppressed_focus().is_none());

        // When #11 succeeds and the model already shows B focused, ConfirmedFocus releases it.
        controls.track(11, &Request::Focus { id: "20".into() }, &model, t0);
        let mut b_foc = b.clone();
        b_foc.focus = true;
        let mut a_unfoc = a.clone();
        a_unfoc.focus = false;
        model.layout(&cells::Layout {
            seq: 4,
            screen: Size { w: 1920, h: 1080 },
            cells: vec![a_unfoc, b_foc],
        });
        controls.on_layout(&model);
        assert!(
            cells_for_ui(model.cells(), controls.has_pending_focus(), controls.suppressed_focus())
                .iter()
                .all(|c| !c.focus)
        );
        assert_eq!(controls.finish(11, true, None, &model), ControlOutcome::ConfirmedFocus);
        let released = cells_for_ui(model.cells(), controls.has_pending_focus(), controls.suppressed_focus());
        assert!(released.iter().any(|c| c.id == "20" && c.focus));
    }

    #[test]
    fn older_helper_modal_redirect_and_unanswered_focus_stay_safe() {
        let mut owner = notepad();
        owner.id = "10".into();
        owner.pid = 500;
        owner.focus = false;
        let mut modal = notepad();
        modal.id = "20".into();
        modal.pid = 500;
        modal.owner = "10".into();
        modal.focus = true;
        let model = model_with(vec![owner, modal]);
        let mut controls = Controls::default();
        let t0 = Instant::now();

        // Older helper answers ok:true without "target" when modal dialog took focus.
        controls.track(1, &Request::Focus { id: "10".into() }, &model, t0);
        assert_eq!(controls.finish(1, true, None, &model), ControlOutcome::ConfirmedFocus);
        let ui = cells_for_ui(model.cells(), controls.has_pending_focus(), controls.suppressed_focus());
        assert!(ui.iter().any(|c| c.id == "20" && c.focus));
        assert!(ui.iter().any(|c| c.id == "10" && !c.focus));

        // If a helper never answers a focus request, hold expires after FOCUS_HOLD_MAX with focus suppressed.
        controls.track(2, &Request::Focus { id: "10".into() }, &model, t0);
        assert!(!controls.expire_focus(t0 + Duration::from_secs(1)));
        assert!(controls.has_pending_focus());
        assert!(controls.expire_focus(t0 + FOCUS_HOLD_MAX));
        assert!(!controls.has_pending_focus());
        assert_eq!(controls.suppressed_focus(), Some(&("10".to_owned(), 500)));
    }

    #[test]
    fn late_frame_host_icon_is_dropped_after_identity_changes() {
        let mut frame = notepad();
        frame.id = "42".into();
        frame.pid = 700;
        frame.exe = "ApplicationFrameHost.exe".into();
        frame.app = r"C:\Windows\System32\ApplicationFrameHost.exe".into();
        let mut model = model_with(vec![frame.clone()]);
        let mut icons = PendingIcons::default();

        // Request #1 made while the window still had the frame-host identity.
        icons.track(1, model.get("42").unwrap());
        assert_eq!(icons.len(), 1);

        // Identity changes to the packaged Store program; PID stays the same.
        let mut resolved = frame;
        resolved.app = "aumid:Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into();
        resolved.name = "Calculator".into();
        model.layout(&cells::Layout { seq: 2, screen: Size { w: 1920, h: 1080 }, cells: vec![resolved] });
        icons.prune(&model);
        assert!(!icons.contains(1));

        // Fresh request #2 made under the resolved identity.
        icons.track(2, model.get("42").unwrap());
        assert_eq!(icons.len(), 1);
        // Late answer for #1 is dropped; answer for #2 is accepted.
        assert_eq!(icons.take(1, &model), None);
        assert_eq!(icons.take(2, &model), Some(("42".to_owned(), 700)));
        assert_eq!(icons.len(), 0);
    }

    #[test]
    fn repeated_app_changes_keep_at_most_one_pending_icon_per_window() {
        let mut cells = Vec::new();
        for i in 0..32u32 {
            let mut c = notepad();
            c.id = (100 + i).to_string();
            c.pid = 1000 + i;
            c.app = format!("app-0-{i}");
            cells.push(c);
        }
        let mut model = model_with(cells.clone());
        let mut icons = PendingIcons::default();
        let mut req = 0u64;

        for round in 1..=20u32 {
            for c in &mut cells {
                c.app = format!("app-{round}-{}", c.id);
            }
            model.layout(&cells::Layout {
                seq: u64::from(round) + 1,
                screen: Size { w: 1920, h: 1080 },
                cells: cells.clone(),
            });
            icons.prune(&model);
            for c in &cells {
                req += 1;
                icons.track(req, model.get(&c.id).unwrap());
            }
            // Even without any answers, pending icon requests never exceed the 32 windows.
            assert_eq!(icons.len(), 32);
            assert_eq!(icons.by_window.len(), 32);
        }
        // Only the latest request per window can still match.
        assert_eq!(icons.take(1, &model), None);
        assert_eq!(icons.take(req, &model), Some(("131".to_owned(), 1031)));
    }

    #[test]
    fn error_gate_limits_bursts_and_repeated_refusals() {
        let mut gate = ErrorGate::default();
        let t0 = Instant::now();

        // First refusal is shown; simultaneous refusals from other windows are suppressed.
        assert!(gate.allow(t0));
        assert!(!gate.allow(t0 + Duration::from_millis(50)));
        assert!(!gate.allow(t0 + Duration::from_secs(2)));

        // After cooldown, up to MAX_IN_WINDOW sheets can appear across the 30 s window.
        assert!(gate.allow(t0 + Duration::from_secs(3)));
        assert!(!gate.allow(t0 + Duration::from_secs(5)));
        assert!(gate.allow(t0 + Duration::from_secs(6)));

        // A fourth refusal inside the 30 s window is suppressed even after cooldown.
        assert!(!gate.allow(t0 + Duration::from_secs(12)));
        assert!(!gate.allow(t0 + Duration::from_secs(29)));

        // Once the first alert ages out of the 30 s window, a new sheet is allowed again.
        assert!(gate.allow(t0 + Duration::from_secs(30)));
    }
}
