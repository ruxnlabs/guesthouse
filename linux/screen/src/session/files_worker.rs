//! Pure-Rust file drag-in and drag-out helper bridge for Windows guests (zero GTK).

use super::clipboard_files::{
    CLIP_POLL_INTERVAL, COPIED_FOLDER, ClipboardFileOffer, check_dropped_limits, check_entries_limits,
};
use guesthouse_app_core::agent::{files_helper, start_guest_files, stop_guest_files};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::guest_files::{
    ClipFiles, DragState, Entry, Helper, Until, dropped_files, fetch, send,
};
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::Machine;
use guesthouse_daemon::slot::Slot;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const ESCAPE_EVDEV: u32 = 1;
const START_PATIENCE: Duration = Duration::from_secs(2);
const READY_PATIENCE: Duration = Duration::from_secs(15);
const BETWEEN_READY_LOOKS: Duration = Duration::from_millis(300);
const END_PATIENCE: Duration = Duration::from_secs(20);
const CANCEL_PATIENCE: Duration = Duration::from_secs(1);
const CATCH_TIME: Duration = Duration::from_millis(150);
const HANDOFF_ACK_PATIENCE: Duration = Duration::from_secs(2);
const DRAGGED_FOLDER: &str = "guesthouse/dragged";

static DROPS: AtomicU32 = AtomicU32::new(0);
static DRAGS: AtomicU32 = AtomicU32::new(0);
static CLIP_DROPS: AtomicU32 = AtomicU32::new(0);

/// Events posted back to the `calloop` main thread by background file-drop / drag-out threads.
pub enum FileEvent {
    HoldPointer(bool),
    PressLeft(bool),
    TapEscape,
    StirPointer(f64, f64),
    Toast(String),
    GuestClipboardFiles(Arc<ClipboardFileOffer>),
    StartHostDrag {
        title: String,
        landing: Arc<DragLanding>,
        stop: Arc<AtomicBool>,
        folder: PathBuf,
        ack: SyncSender<bool>,
    },
}

struct CatchGuard<'a>(&'a AtomicBool);

impl Drop for CatchGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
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
    starting: Mutex<()>,
    ready: AtomicBool,
    catching: AtomicBool,
    clipboard_on: Arc<AtomicBool>,
    stopped: AtomicBool,
    clip_seq: AtomicU32,
    clip_send_stop: Mutex<Option<Arc<AtomicBool>>>,
    tx: calloop::channel::Sender<FileEvent>,
    hovered: Hovered,
}

impl FileLink {
    pub fn new(
        context: Arc<Context>,
        machine: Machine,
        slot: Option<Slot>,
        clipboard_on: bool,
        tx: calloop::channel::Sender<FileEvent>,
    ) -> Arc<Self> {
        let helper = files_helper(&context, &machine, slot);
        let link = Arc::new(Self {
            context,
            machine,
            slot,
            helper,
            starting: Mutex::new(()),
            ready: AtomicBool::new(false),
            catching: AtomicBool::new(false),
            clipboard_on: Arc::new(AtomicBool::new(clipboard_on)),
            stopped: AtomicBool::new(false),
            clip_seq: AtomicU32::new(0),
            clip_send_stop: Mutex::new(None),
            tx,
            hovered: Hovered::default(),
        });
        let _ = fs::remove_dir_all(link.drag_cache_folder());
        let _ = fs::remove_dir_all(link.copied_cache_folder());
        let starting = link.clone();
        thread::spawn(move || {
            starting.ensure();
        });
        let poller = link.clone();
        thread::spawn(move || poller.poll_clipboard_files());
        link
    }

    pub fn set_clipboard_enabled(&self, on: bool) {
        self.clipboard_on.store(on, Ordering::Release);
    }

    fn copied_cache_folder(&self) -> PathBuf {
        self.context.paths.state.join(COPIED_FOLDER).join(&self.machine.id)
    }

    fn poll_clipboard_files(&self) {
        let Some(helper) = &self.helper else { return };
        loop {
            thread::sleep(CLIP_POLL_INTERVAL);
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            if !self.clipboard_on.load(Ordering::Acquire) || !self.is_ready() {
                continue;
            }
            match helper.clip_files(self.clip_seq.load(Ordering::Acquire)) {
                Ok(ClipFiles::Same(_) | ClipFiles::Busy) => {}
                Ok(ClipFiles::Unsupported) => {
                    self.log("files: guest helper does not support clipboard files");
                    break;
                }
                Ok(ClipFiles::None(seq)) => {
                    self.clip_seq.store(seq, Ordering::Release);
                }
                Ok(ClipFiles::Files { seq, entries }) => {
                    self.clip_seq.store(seq, Ordering::Release);
                    if let Err(msg) = check_entries_limits(&entries) {
                        let _ = self.tx.send(FileEvent::Toast(msg));
                        continue;
                    }
                    let folder = self.copied_cache_folder().join(seq.to_string());
                    let offer = Arc::new(ClipboardFileOffer::new(seq, entries, helper.clone(), folder));
                    let _ = self.tx.send(FileEvent::GuestClipboardFiles(offer));
                }
                Err(_) => {
                    self.ready.store(false, Ordering::Release);
                    self.ensure();
                }
            }
        }
    }

    /// Uploads host clipboard files to the guest and publishes them as `CF_HDROP`.
    pub fn send_clipboard_files(self: &Arc<Self>, paths: Vec<PathBuf>) {
        if !self.clipboard_on.load(Ordering::Acquire) || paths.is_empty() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.clip_send_stop.lock()
            && let Some(old) = guard.replace(stop.clone())
        {
            old.store(true, Ordering::Release);
        }
        let link = self.clone();
        thread::spawn(move || {
            let Some(helper) = &link.helper else { return };
            let files = dropped_files(&paths);
            if files.is_empty() {
                return;
            }
            if let Err(msg) = check_dropped_limits(&files) {
                let _ = link.tx.send(FileEvent::Toast(msg));
                return;
            }
            if !link.ensure() {
                return;
            }
            let drop_id = format!("c{}x{}", std::process::id(), CLIP_DROPS.fetch_add(1, Ordering::Relaxed));
            if let Err(err) = send(helper, &drop_id, &files, &stop) {
                let _ = helper.cancel(&drop_id);
                if err.kind() != ErrorKind::Interrupted {
                    link.log(&format!("files: clipboard upload failed: {err}"));
                }
                return;
            }
            if stop.load(Ordering::Acquire) {
                let _ = helper.cancel(&drop_id);
                return;
            }
            match helper.clip_set(&drop_id) {
                Ok(Some(seq)) => {
                    link.clip_seq.store(seq, Ordering::Release);
                    link.log("files: clipboard files sent to guest");
                }
                Ok(None) => {
                    let _ = helper.cancel(&drop_id);
                }
                Err(err) => {
                    let _ = helper.cancel(&drop_id);
                    link.log(&format!("files: clipboard set failed: {err}"));
                }
            }
        });
    }

    fn log(&self, text: &str) {
        let _ = write_log(&self.context, text);
    }

    fn ensure(&self) -> bool {
        let _one = self.starting.lock().unwrap_or_else(|e| e.into_inner());
        let Some(helper) = &self.helper else {
            self.ready.store(false, Ordering::Release);
            return false;
        };
        let ready = helper.answers() || self.start_and_wait(helper);
        self.ready.store(ready, Ordering::Release);
        ready
    }

    fn start_and_wait(&self, helper: &Helper) -> bool {
        if !start_guest_files(&self.context, &self.machine, self.slot).unwrap_or(false) {
            return false;
        }
        let end = Instant::now() + READY_PATIENCE;
        while Instant::now() < end {
            if helper.answers() {
                return true;
            }
            thread::sleep(BETWEEN_READY_LOOKS);
        }
        false
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn drag_cache_folder(&self) -> PathBuf {
        self.context.paths.state.join(DRAGGED_FOLDER).join(&self.machine.id)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if self.ready.swap(false, Ordering::AcqRel) {
            stop_guest_files(&self.context, &self.machine, self.slot);
        }
    }

    /// A drag of the host's is over the guest's screen. Nothing of it goes to the guest until it is
    /// let go there: a drag only passing over on its way elsewhere is not the guest's to have.
    pub fn stage_drop(&self, paths: Vec<PathBuf>, at: (f64, f64)) {
        self.hovered.enter(paths, at);
    }

    pub fn update_drop_position(&self, x: f64, y: f64) {
        self.hovered.move_to((x, y));
    }

    /// The drag was let go over the guest: now its files are sent, and dropped where it was.
    pub fn finish(self: &Arc<Self>, at: Option<(f64, f64)>) {
        if let Some((paths, was_at)) = self.hovered.take() {
            let (x, y) = at.unwrap_or(was_at);
            self.begin_drop_in(paths, (x, y)).drop_at(x, y);
        }
    }

    pub fn cancel_drop(&self) {
        self.hovered.take();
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
    pub fn check_drag_out(self: &Arc<Self>, still_held: Arc<AtomicBool>) {
        if !self.is_ready() || self.catching.swap(true, Ordering::AcqRel) {
            return;
        }
        let link = self.clone();
        thread::spawn(move || {
            let _guard = CatchGuard(&link.catching);
            let Some(helper) = &link.helper else { return };
            let _ = link.tx.send(FileEvent::HoldPointer(true));
            let caught = helper.catch(CATCH_TIME);
            let _ = link.tx.send(FileEvent::HoldPointer(false));
            link.log(&format!(
                "files: a drag left the screen, the guest's carries: {:?}",
                caught.as_ref().map(|files| files.as_ref().map(Vec::len))
            ));
            match caught {
                Ok(Some(entries)) if !entries.is_empty() && still_held.load(Ordering::Acquire) => {
                    link.start_drag_out(entries);
                }
                Ok(_) => {}
                Err(_) => {
                    link.ready.store(false, Ordering::Release);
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
        let (ack_tx, ack_rx) = sync_channel(1);
        let _ = self.tx.send(FileEvent::StartHostDrag {
            title,
            landing: landing.clone(),
            stop: stop.clone(),
            folder: folder.clone(),
            ack: ack_tx,
        });
        if !matches!(ack_rx.recv_timeout(HANDOFF_ACK_PATIENCE), Ok(true)) {
            return;
        }
        let _ = self.tx.send(FileEvent::TapEscape);
        thread::sleep(Duration::from_millis(150));
        let _ = self.tx.send(FileEvent::PressLeft(false));
        let fetched = fetch(helper, &entries, &folder, &stop);
        self.log(&format!("files: dragged out: {fetched:?}"));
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

/// The files of a drag that is over the guest's screen and not let go yet, and where it is.
#[derive(Default)]
struct Hovered(Mutex<Option<Carried>>);

/// A drag's files and where it is.
type Carried = (Vec<PathBuf>, (f64, f64));

impl Hovered {
    fn enter(&self, paths: Vec<PathBuf>, at: (f64, f64)) {
        if let Ok(mut held) = self.0.lock() {
            *held = Some((paths, at));
        }
    }

    fn move_to(&self, at: (f64, f64)) {
        if let Ok(mut held) = self.0.lock()
            && let Some(held) = held.as_mut()
        {
            held.1 = at;
        }
    }

    /// What was held, which is then held no more: a drop or a leave ends the drag.
    fn take(&self) -> Option<Carried> {
        self.0.lock().ok()?.take()
    }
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

    #[test]
    fn a_drag_over_the_guest_is_only_remembered_until_it_is_let_go_or_leaves() {
        let hovered = Hovered::default();
        hovered.move_to((1.0, 1.0));
        assert_eq!(hovered.take(), None, "nothing came over");
        hovered.enter(vec![PathBuf::from("/tmp/a")], (0.0, 0.0));
        hovered.move_to((5.0, 6.0));
        assert_eq!(hovered.take(), Some((vec![PathBuf::from("/tmp/a")], (5.0, 6.0))));
        assert_eq!(hovered.take(), None, "a drop or a leave ends it");
    }

    #[test]
    fn drop_handle_keeps_latest_position_for_drop() {
        let handle = DropHandle {
            drop: "d1".into(),
            stop: AtomicBool::new(false),
            decision: Mutex::new(DropDecision::Pending),
            cv: Condvar::new(),
            at: Mutex::new((10.0, 20.0)),
        };
        handle.set_position(123.5, 456.25);
        assert_eq!(handle.position(), (123.5, 456.25));
        handle.drop_at(300.0, 400.0);
        assert!(matches!(handle.wait_decision(), DropDecision::Dropped((x, y)) if x == 300.0 && y == 400.0));
    }
}
