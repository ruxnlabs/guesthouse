//! Pure-Rust file drag-in and drag-out helper bridge for Windows guests (zero GTK).

use guesthouse_app_core::agent::{files_helper, start_guest_files, stop_guest_files};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::guest_files::{DragState, Entry, Helper, Until, dropped_files, fetch, send};
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::Machine;
use guesthouse_daemon::slot::Slot;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub const ESCAPE_EVDEV: u32 = 1;
const START_PATIENCE: Duration = Duration::from_secs(2);
const END_PATIENCE: Duration = Duration::from_secs(20);
const CANCEL_PATIENCE: Duration = Duration::from_secs(1);
const CATCH_TIME: Duration = Duration::from_millis(150);
const DRAGGED_FOLDER: &str = "guesthouse/dragged";

static DROPS: AtomicU32 = AtomicU32::new(0);
static DRAGS: AtomicU32 = AtomicU32::new(0);

/// Events posted back to the `calloop` main thread by background file-drop / drag-out threads.
pub enum FileEvent {
    HoldPointer(bool),
    PressLeft(bool),
    TapEscape,
    StirPointer(f64, f64),
    Toast(String),
    StartHostDrag { title: String, landing: Arc<DragLanding>, stop: Arc<AtomicBool>, folder: PathBuf },
}

/// Synchronization handle for a lazy host drag-out: blocks the drop target's URI request until
/// files finish downloading from the guest.
#[derive(Default)]
pub struct DragLanding {
    state: Mutex<Option<Result<Vec<PathBuf>, String>>>,
    ready: Condvar,
}

impl DragLanding {
    pub fn finish(&self, outcome: Result<Vec<PathBuf>, String>) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = Some(outcome);
            self.ready.notify_all();
        }
    }

    pub fn wait(&self) -> Result<Vec<PathBuf>, String> {
        let mut guard = self.state.lock().map_err(|_| "lock poisoned".to_owned())?;
        while guard.is_none() {
            guard = self.ready.wait(guard).map_err(|_| "lock poisoned".to_owned())?;
        }
        guard.clone().unwrap()
    }
}

/// Formats `PathBuf`s as RFC 2483 `text/uri-list` (`file://...` with percent-encoding).
pub fn paths_to_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for path in paths {
        out.push_str("file://");
        for byte in path.as_os_str().as_encoded_bytes() {
            if byte.is_ascii_alphanumeric() || b"/-_.~".contains(byte) {
                out.push(*byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out.push_str("\r\n");
    }
    out
}

/// Parses an incoming `text/uri-list` payload into local filesystem paths.
pub fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.strip_prefix("file://"))
        .filter_map(|rest| {
            let path_part = if let Some(after_host) = rest.strip_prefix("localhost/") {
                format!("/{after_host}")
            } else if rest.starts_with('/') {
                rest.to_owned()
            } else {
                return None;
            };
            percent_decode(&path_part).map(PathBuf::from)
        })
        .collect()
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let val = u8::from_str_radix(hex, 16).ok()?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub struct FileLink {
    context: Arc<Context>,
    machine: Machine,
    slot: Option<Slot>,
    helper: Option<Helper>,
    ready: AtomicBool,
    tx: calloop::channel::Sender<FileEvent>,
    active_drop: Mutex<Option<Arc<DropHandle>>>,
}

impl FileLink {
    pub fn new(
        context: Arc<Context>,
        machine: Machine,
        slot: Option<Slot>,
        tx: calloop::channel::Sender<FileEvent>,
    ) -> Arc<Self> {
        let helper = files_helper(&context, &machine, slot);
        let link = Arc::new(Self {
            context,
            machine,
            slot,
            helper,
            ready: AtomicBool::new(false),
            tx,
            active_drop: Mutex::new(None),
        });
        let _ = fs::remove_dir_all(link.drag_cache_folder());
        let starting = link.clone();
        thread::spawn(move || {
            starting.ensure();
        });
        link
    }

    fn log(&self, text: &str) {
        let _ = write_log(&self.context, text);
    }

    fn ensure(&self) -> bool {
        if self.ready.load(Ordering::Relaxed) {
            return true;
        }
        let ok = start_guest_files(&self.context, &self.machine, self.slot).unwrap_or(false);
        self.ready.store(ok, Ordering::Relaxed);
        ok
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    fn drag_cache_folder(&self) -> PathBuf {
        self.context.paths.state.join(DRAGGED_FOLDER).join(&self.machine.id)
    }

    pub fn stop(&self) {
        if self.ready.swap(false, Ordering::Relaxed) {
            stop_guest_files(&self.context, &self.machine, self.slot);
        }
    }

    pub fn stage_drop(self: &Arc<Self>, paths: Vec<PathBuf>) {
        let handle = self.begin_drop_in(paths, (0.0, 0.0));
        if let Ok(mut guard) = self.active_drop.lock()
            && let Some(old) = guard.replace(handle)
        {
            old.leave();
        }
    }

    pub fn finish(&self) {
        if let Ok(mut guard) = self.active_drop.lock()
            && let Some(h) = guard.take()
        {
            let (x, y) = h.position();
            h.drop_at(x, y);
        }
    }

    pub fn cancel_drop(&self) {
        if let Ok(mut guard) = self.active_drop.lock()
            && let Some(h) = guard.take()
        {
            h.leave();
        }
    }

    /// Starts an asynchronous file drop-in into the Windows guest.
    pub fn begin_drop_in(self: &Arc<Self>, paths: Vec<PathBuf>, at: (f64, f64)) -> Arc<DropHandle> {
        let number = DROPS.fetch_add(1, Ordering::Relaxed);
        let handle = Arc::new(DropHandle {
            drop: format!("d{}x{number}", std::process::id()),
            stop: AtomicBool::new(false),
            decision: Mutex::new(DropDecision::Pending),
            cv: Condvar::new(),
            at: Mutex::new(at),
        });
        let link = self.clone();
        let h = handle.clone();
        thread::spawn(move || link.run_drop_in(h, paths));
        handle
    }

    /// Checks whether the guest is dragging files when the pointer leaves the screen with LMB held.
    pub fn check_drag_out(self: &Arc<Self>) {
        if !self.is_ready() {
            return;
        }
        let link = self.clone();
        thread::spawn(move || {
            let Some(helper) = &link.helper else { return };
            let _ = link.tx.send(FileEvent::HoldPointer(true));
            let caught = helper.catch(CATCH_TIME);
            let _ = link.tx.send(FileEvent::HoldPointer(false));
            match caught {
                Ok(Some(entries)) if !entries.is_empty() => link.start_drag_out(entries),
                Ok(_) => {}
                Err(_) => {
                    link.ready.store(false, Ordering::Relaxed);
                    link.ensure();
                }
            }
        });
    }

    fn start_drag_out(self: &Arc<Self>, entries: Vec<Entry>) {
        let Some(helper) = &self.helper else { return };
        let title = drag_title(&entries);
        let landing = Arc::new(DragLanding::default());
        let stop = Arc::new(AtomicBool::new(false));
        let folder = self.drag_cache_folder().join(DRAGS.fetch_add(1, Ordering::Relaxed).to_string());
        let _ = self.tx.send(FileEvent::StartHostDrag {
            title,
            landing: landing.clone(),
            stop: stop.clone(),
            folder: folder.clone(),
        });
        let _ = self.tx.send(FileEvent::TapEscape);
        thread::sleep(Duration::from_millis(150));
        let _ = self.tx.send(FileEvent::PressLeft(false));
        let fetched = fetch(helper, &entries, &folder, &stop);
        self.log(&format!("dragged out: {fetched:?}"));
        if stop.load(Ordering::Relaxed) {
            let _ = fs::remove_dir_all(&folder);
        } else if let Err(error) = &fetched {
            let _ = self.tx.send(FileEvent::Toast(format!("The files didn't come out of Windows: {error}")));
        }
        landing.finish(fetched.map_err(|e| e.to_string()));
    }

    fn run_drop_in(&self, handle: Arc<DropHandle>, paths: Vec<PathBuf>) {
        let Some(helper) = &self.helper else { return };
        let files = dropped_files(&paths);
        if files.is_empty() {
            let _ = self
                .tx
                .send(FileEvent::Toast("Only files and folders on this PC can be dropped on a guest".into()));
            return;
        }
        if !self.ensure() {
            let _ = self.tx.send(FileEvent::Toast(
                "Windows isn't ready for files yet. Someone has to be logged in".into(),
            ));
            return;
        }
        let sent = send(helper, &handle.drop, &files, &handle.stop);
        self.log(&format!("drop {} sent: {sent:?}", handle.drop));
        if let Err(err) = sent {
            if err.kind() != ErrorKind::Interrupted {
                let _ = self.tx.send(FileEvent::Toast(format!("The files didn't reach Windows: {err}")));
            }
            let _ = helper.cancel(&handle.drop);
            return;
        }
        if handle.is_left() {
            let _ = helper.cancel(&handle.drop);
            return;
        }
        let _ = self.tx.send(FileEvent::HoldPointer(true));
        let shown = helper.drag(&handle.drop);
        let mut dragging = false;
        if !handle.is_left() && matches!(shown, Ok(true)) {
            let _ = self.tx.send(FileEvent::PressLeft(true));
            if matches!(helper.wait(Until::Started, START_PATIENCE), Ok(DragState::Dragging)) {
                dragging = true;
            } else {
                let _ = self.tx.send(FileEvent::PressLeft(false));
            }
        }
        let _ = self.tx.send(FileEvent::HoldPointer(false));
        if dragging {
            let (x, y) = handle.position();
            let _ = self.tx.send(FileEvent::StirPointer(x, y));
        }
        let decision = handle.wait_decision();
        if !dragging {
            if matches!(decision, DropDecision::Dropped(_)) {
                if helper.keep(&handle.drop).is_ok() {
                    let _ = self.tx.send(FileEvent::Toast(
                        "Windows didn't take the files there, so they are on its Desktop".into(),
                    ));
                }
            } else {
                let _ = helper.cancel(&handle.drop);
            }
            return;
        }
        match decision {
            DropDecision::Left => {
                let _ = helper.cancel(&handle.drop);
                let (x, y) = handle.position();
                let _ = self.tx.send(FileEvent::StirPointer(x, y));
                let _ = helper.wait(Until::Ended, CANCEL_PATIENCE);
                let _ = self.tx.send(FileEvent::PressLeft(false));
            }
            DropDecision::Dropped((x, y)) => {
                let _ = self.tx.send(FileEvent::StirPointer(x, y));
                thread::sleep(Duration::from_millis(120));
                let _ = self.tx.send(FileEvent::PressLeft(false));
                if matches!(helper.wait(Until::Ended, END_PATIENCE), Ok(DragState::OnDesktop)) {
                    let _ = self.tx.send(FileEvent::Toast(
                        "Windows didn't take the files there, so they are on its Desktop".into(),
                    ));
                }
            }
            DropDecision::Pending => {}
        }
    }
}

#[derive(Clone, Copy)]
enum DropDecision {
    Pending,
    Left,
    Dropped((f64, f64)),
}

pub struct DropHandle {
    drop: String,
    stop: AtomicBool,
    decision: Mutex<DropDecision>,
    cv: Condvar,
    at: Mutex<(f64, f64)>,
}

impl DropHandle {
    pub fn set_position(&self, x: f64, y: f64) {
        if let Ok(mut at) = self.at.lock() {
            *at = (x, y);
        }
    }

    fn position(&self) -> (f64, f64) {
        self.at.lock().map(|g| *g).unwrap_or((0.0, 0.0))
    }

    pub fn leave(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut d) = self.decision.lock()
            && matches!(*d, DropDecision::Pending)
        {
            *d = DropDecision::Left;
            self.cv.notify_all();
        }
    }

    pub fn drop_at(&self, x: f64, y: f64) {
        self.set_position(x, y);
        if let Ok(mut d) = self.decision.lock()
            && matches!(*d, DropDecision::Pending)
        {
            *d = DropDecision::Dropped((x, y));
            self.cv.notify_all();
        }
    }

    fn is_left(&self) -> bool {
        self.decision.lock().is_ok_and(|d| matches!(*d, DropDecision::Left))
    }

    fn wait_decision(&self) -> DropDecision {
        let Ok(mut d) = self.decision.lock() else { return DropDecision::Left };
        while matches!(*d, DropDecision::Pending) {
            let Ok(next) = self.cv.wait(d) else { return DropDecision::Left };
            d = next;
        }
        *d
    }
}

fn drag_title(entries: &[Entry]) -> String {
    let dragged: Vec<&Entry> = entries.iter().filter(|entry| entry.is_dragged_itself()).collect();
    match dragged.as_slice() {
        [one] => one.name.clone(),
        many => format!("{} files", many.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list_round_trips_spaces_and_special_chars() {
        let paths = vec![PathBuf::from("/tmp/my file.txt"), PathBuf::from("/home/user/100%ok.png")];
        let list = paths_to_uri_list(&paths);
        assert_eq!(parse_uri_list(&list), paths);
    }

    #[test]
    fn one_dragged_thing_goes_by_its_name_and_more_by_their_number() {
        let entry = |name: &str, is_folder: bool| Entry { name: name.to_owned(), is_folder, size: 0 };
        let folder = [entry("trip", true), entry("trip/a.txt", false), entry("trip/b.txt", false)];
        assert_eq!(drag_title(&folder), "trip");
        let two = [entry("a.txt", false), entry("b.txt", false)];
        assert_eq!(drag_title(&two), "2 files");
    }
}
