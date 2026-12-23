// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Viewer side of the session clipboard. Socket waits and tree I/O run off the input thread.
use crate::ffi::*;
use guesthouse_core::clipboard::{
    Clipboard, DRAG, DROP, FILES, GuestOffer, PNG, Policy, RICH, ToGuest, Transfer, png_from_guest, policy,
    rich_from_guest,
};
use guesthouse_core::guest_files::bundle::{self, Staged};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

const REPLACED: &str = "Guest copy replaced the Mac clipboard";
const REFUSED: &str = "Could not accept guest files. Check names, size and folder depth.";
const FETCH_PAUSE: Duration = Duration::from_secs(1);
const DROP_SETTLE_WAIT: Duration = Duration::from_secs(2);

const WATCH_ARMED: u8 = 0;
const WATCH_DISARMED: u8 = 1;
const WATCH_CHANGED: u8 = 2;

struct DropTargetWatch {
    state: AtomicU8,
}

impl DropTargetWatch {
    fn armed() -> Self {
        Self { state: AtomicU8::new(WATCH_ARMED) }
    }

    fn trip(&self) -> bool {
        self.state.compare_exchange(WATCH_ARMED, WATCH_CHANGED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    fn disarm(&self) -> bool {
        self.state.compare_exchange(WATCH_ARMED, WATCH_DISARMED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    fn changed(&self) -> bool {
        self.state.load(Ordering::Acquire) == WATCH_CHANGED
    }
}

struct DropReservation {
    port: Arc<Clipboard>,
    transfer: Arc<Transfer>,
    id: Option<u64>,
}

impl DropReservation {
    fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for DropReservation {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.port.cancel_drop(id, &self.transfer);
        }
    }
}

enum Received {
    /// Text alone: a rich item whose formatting is not passed on.
    Text(String),
    Data(i32, Arc<Vec<u8>>),
    Files(Staged, u64),
}

struct Incoming {
    offer: GuestOffer,
    policy: Policy,
    cancelled: bool,
    change: i64,
    result: Receiver<Option<Received>>,
}

pub struct Bridge {
    port: Arc<Clipboard>,
    /// Read again for every command and receipt, including the end of a long fetch.
    settings: PathBuf,
    focused: bool,
    observed: Option<(i64, Policy, u64)>,
    announced: Option<Arc<Transfer>>,
    prepared: std::sync::Weak<Transfer>,
    seen: Option<i64>,
    incoming: Option<Incoming>,
    next_fetch: Instant,
    next_reply: Instant,
    clipboard_files: Option<Staged>,
    drag_files: Option<Staged>,
    pending_drag: Option<(GuestOffer, u64)>,
    notice: Option<&'static str>,
    pending_copy: Option<(i64, Arc<Transfer>)>,
    drop_settle_wait: Duration,
}

fn change() -> i64 {
    unsafe { gh_screen_pasteboard_change_count() }
}

impl Bridge {
    pub fn open(sock: &str, settings: PathBuf) -> Self {
        Self {
            port: Arc::new(Clipboard::open(sock.into(), settings.clone())),
            settings,
            focused: false,
            observed: None,
            announced: None,
            prepared: Default::default(),
            seen: None,
            incoming: None,
            next_fetch: Instant::now(),
            next_reply: Instant::now(),
            clipboard_files: None,
            drag_files: None,
            pending_drag: None,
            notice: None,
            pending_copy: None,
            drop_settle_wait: DROP_SETTLE_WAIT,
        }
    }

    pub fn take_notice(&mut self) -> Option<&'static str> {
        self.notice.take()
    }

    fn withdraw(&mut self) {
        if let Some(transfer) = self.announced.take() {
            transfer.cancel();
        }
    }

    pub fn set_focus(&mut self, focused: bool) {
        self.focused = focused;
        if !focused {
            self.withdraw();
            if let Some(transfer) = self.prepared.upgrade() {
                transfer.cancel();
            }
            self.observed = None;
            self.pending_drag = None;
            if let Some(incoming) = self.incoming.as_mut() {
                incoming.cancelled = true;
            }
        }
    }

    pub fn cancel(&mut self) {
        self.withdraw();
        // Drain any in-flight body before asking for another. A cancelled
        // reply must neither become pasteboard contents nor start a drag.
        if let Some(incoming) = self.incoming.as_mut() {
            incoming.cancelled = true;
        }
        self.pending_copy = None;
        self.pending_drag = None;
    }

    pub fn negotiating(&self) -> bool {
        self.port.guest_version() == 0
    }

    pub fn supports_drop(&self) -> bool {
        self.port.supports(DROP)
    }

    pub fn prepare(
        &mut self,
        paths: Vec<PathBuf>,
        copy: Option<i64>,
        to_desktop: bool,
        same_target: impl Fn() -> bool + Send + 'static,
    ) -> Result<Job, String> {
        if !self.focused || !policy(&self.settings).sends(if copy.is_some() { FILES } else { DROP }) {
            return Err("File sharing in this direction is off".into());
        }
        let (kind, transfer, reserved_id) = match copy {
            Some(cc) => {
                let Some((count, transfer)) = self.pending_copy.take() else {
                    return Err("File copy expired".into());
                };
                if cc != count || cc != change() {
                    return Err("Clipboard changed".into());
                }
                (FILES, transfer, None)
            }
            None => {
                let transfer = self.port.begin_transfer(Arc::default())?;
                // Settle Windows' target Explorer tab/folder before packing starts. An older helper
                // knows nothing of it and takes the window in front when the files come.
                let settles = self.port.settles_drops();
                let id = settles.then(|| self.port.reserve_drop(&transfer)).transpose()?;
                (DROP, transfer, id)
            }
        };
        let port = Arc::clone(&self.port);
        let settle_wait = self.drop_settle_wait;
        self.cancel();
        self.prepared = Arc::downgrade(&transfer);
        let done = if copy.is_some() {
            "Copied to Windows clipboard"
        } else if to_desktop {
            "Copied to Windows Desktop"
        } else {
            "Copied to Windows"
        };
        let target_watch = copy.is_none().then(|| Arc::new(DropTargetWatch::armed()));
        let watch_for_job = target_watch.clone();
        Ok(Job::new_with_watch(transfer, target_watch, move |transfer| {
            let mut reservation =
                DropReservation { port: Arc::clone(&port), transfer: Arc::clone(&transfer), id: reserved_id };
            let target_changed = || !same_target() || watch_for_job.as_ref().is_some_and(|w| w.changed());
            let cancelled =
                || transfer.cancelled() || !port.enabled() || copy.is_some_and(|count| change() != count);
            if target_changed() {
                return Err("The drop target changed".into());
            }
            if cancelled() {
                return Err("File transfer cancelled".into());
            }
            if let Some(id) = reservation.id {
                let settled = port.wait_drop(id, &transfer, settle_wait);
                if target_changed() {
                    return Err("The drop target changed".into());
                }
                if let Some(w) = watch_for_job.as_ref()
                    && !w.disarm()
                {
                    return Err("The drop target changed".into());
                }
                settled?;
            }
            if target_changed() {
                return Err("The drop target changed".into());
            }
            if cancelled() {
                return Err("File transfer cancelled".into());
            }
            let data = bundle::pack_cancellable(&paths, || transfer.cancelled() || target_changed())
                .map_err(
                    |e| if target_changed() { "The drop target changed".into() } else { e.to_string() },
                )?;
            if target_changed() {
                return Err("The drop target changed".into());
            }
            if cancelled() {
                return Err("File transfer cancelled".into());
            }
            let id = match reservation.id {
                Some(id) => port.send_transfer_with_id(id, kind, data, transfer.clone()),
                None => port.send_transfer(kind, data, transfer.clone()),
            }
            .map_err(|e| if target_changed() { "The drop target changed".into() } else { e })?;
            reservation.disarm();
            let delivered = transfer.wait(id, false, Duration::from_secs(30));
            if let Some(w) = watch_for_job.as_ref() {
                w.disarm();
            }
            match delivered {
                Ok(()) => Ok(done.into()),
                // The watch trips only while the drop can still be stopped.
                Err(_) if watch_for_job.as_ref().is_some_and(|w| w.changed()) => {
                    Err("The drop target changed".into())
                }
                Err(e) => Err(e),
            }
        }))
    }

    fn fetch(&mut self, ui: GHScreenUIPtr) {
        if self.incoming.is_some() || Instant::now() < self.next_fetch {
            return;
        }
        let (offer, drag) = if let Some(offer) = self.port.take_offer() {
            self.pending_drag = None;
            let drag = if offer.kind == DRAG { unsafe { gh_screen_drag_id(ui) } } else { 0 };
            (offer, drag)
        } else if let Some(pending) = self.pending_drag.take() {
            pending
        } else {
            return;
        };
        let settings = policy(&self.settings);
        let plain = settings.clipboard_plain_text;
        // With the plain-text limit an image or a file copy of the guest stays there.
        if !settings.receives(&offer.kind) {
            return;
        }
        if offer.kind == DRAG {
            if drag == 0 || drag != unsafe { gh_screen_drag_id(ui) } || !self.port.current(&offer) {
                return;
            }
            if !unsafe { gh_screen_drag_outside(ui, drag) } {
                self.pending_drag = Some((offer, drag));
                return;
            }
        }
        let (send, result) = mpsc::channel();
        let port = self.port.clone();
        self.incoming = Some(Incoming {
            offer: offer.clone(),
            policy: settings,
            cancelled: false,
            change: change(),
            result,
        });
        thread::spawn(move || {
            let kind = offer.kind.as_str();
            let value = port.fetch_offer(&offer, Duration::from_secs(30)).ok().and_then(|bytes| match kind {
                // The system's decoders read a PNG this end wrote, never the guest's bytes.
                PNG => png_from_guest(&bytes).map(|png| Received::Data(1, Arc::new(png))),
                // The guest's RTF never reaches a Mac program as it came: it is rewritten here,
                // and without a rewritten document the text goes alone.
                RICH => rich_from_guest(&bytes, plain).map(|(text, rich)| match rich {
                    Some(item) => Received::Data(2, Arc::new(item)),
                    None => Received::Text(text),
                }),
                FILES | DRAG => bundle::stage(&bytes).ok().map(|s| Received::Files(s, drag)),
                _ => None,
            });
            let _ = send.send(value);
        });
    }

    fn receive(&mut self, ui: GHScreenUIPtr) {
        let Some(incoming) = self.incoming.take() else { return };
        let received = match incoming.result.try_recv() {
            Ok(value) => value,
            Err(TryRecvError::Empty) => {
                self.incoming = Some(incoming);
                return;
            }
            Err(TryRecvError::Disconnected) => None,
        };
        // Include decoding, staging, cancellation and refused bodies in the pause.
        // Leave the latest offer on the port until it can actually be fetched.
        self.next_fetch = Instant::now() + FETCH_PAUSE;
        if incoming.cancelled
            || policy(&self.settings) != incoming.policy
            || !self.port.current(&incoming.offer)
            || incoming.change != change()
        {
            return;
        }
        let Some(received) = received else {
            if matches!(incoming.offer.kind.as_str(), FILES | DRAG) {
                self.notice = Some(REFUSED);
            }
            return;
        };
        let is_file = matches!(received, Received::Files(..));
        match received {
            Received::Text(text) => {
                if !unsafe { gh_screen_pasteboard_set_string(cstr(&text).as_ptr()) } {
                    return;
                }
            }
            Received::Data(kind, bytes) => {
                if !unsafe { gh_screen_put_item(kind, bytes.as_ptr(), bytes.len()) } {
                    return;
                }
            }
            Received::Files(staged, drag) => {
                let Ok(paths) = serde_json::to_string(&staged.roots) else { return };
                if !unsafe { gh_screen_receive_files(ui, cstr(&paths).as_ptr(), drag) } {
                    return;
                }
                if drag != 0 {
                    self.drag_files = Some(staged);
                    return;
                }
                self.clipboard_files = Some(staged);
            }
        }
        if !is_file {
            self.clipboard_files = None;
        }
        self.seen = Some(change());
        self.notice = Some(REPLACED);
    }

    // Never finish a background fetch into another application's clipboard.
    pub fn sync(&mut self, ui: GHScreenUIPtr, focused: bool) {
        self.set_focus(focused);
        if self.clipboard_files.is_some() && self.seen != Some(change()) {
            self.clipboard_files = None;
        }
        if focused
            && let Some(text) = self.port.take()
            && unsafe { gh_screen_pasteboard_set_string(cstr(&text).as_ptr()) }
        {
            self.notice = Some(REPLACED);
            self.seen = Some(change());
            self.clipboard_files = None;
        }
        self.receive(ui);
        if focused {
            self.fetch(ui);
            self.update_offer();
        }
    }

    fn update_offer(&mut self) {
        let p = policy(&self.settings);
        let Some(epoch) = self
            .port
            .offer_epoch()
            .filter(|_| self.focused && p.clipboard && p.clipboard_to_guest == ToGuest::Automatic)
        else {
            self.withdraw();
            self.observed = None;
            return;
        };
        let cc = change();
        let state = (cc, p, epoch);
        if self.observed == Some(state) {
            return;
        }
        self.withdraw();
        self.observed = Some(state);
        if self.pending_copy.as_ref().is_some_and(|(at, _)| *at != cc) {
            self.pending_copy = None;
        }
        // Never echo a guest copy or prompt again while its confirmation sheet is up.
        if self.seen == Some(cc) || self.pending_copy.is_some() {
            return;
        }
        let formats = unsafe { gh_screen_board_formats() };
        let kinds: Vec<_> = [(1, "text"), (2, PNG), (4, RICH), (8, FILES)]
            .into_iter()
            .filter_map(|(bit, kind)| {
                (formats & bit != 0 && p.sends(kind) && (kind == "text" || self.port.supports(kind)))
                    .then_some(kind)
            })
            .collect();
        if !kinds.is_empty() && cc == change() {
            self.announced = self.port.announce(kinds, p, epoch, move || change() == cc);
        }
    }

    pub fn requested(&mut self, ui: GHScreenUIPtr) -> Result<Option<Job>, String> {
        if !self.focused || Instant::now() < self.next_reply {
            return Ok(None);
        }
        let Some(kind) = self.announced.as_ref().and_then(|a| a.take_request()) else { return Ok(None) };
        let transfer = self.announced.take().unwrap();
        let Some((cc, p, epoch)) = self.observed else { return Ok(None) };
        if cc != change() || p != policy(&self.settings) || self.port.offer_epoch() != Some(epoch) {
            return Ok(None);
        }
        self.next_reply = Instant::now() + FETCH_PAUSE;
        self.read_mac(ui, transfer, cc, Some(kind))
    }

    /// Called only by the viewer's explicit Send Mac Clipboard command.
    pub fn send_mac(&mut self, ui: GHScreenUIPtr) -> Result<Option<Job>, String> {
        if !self.focused {
            return Err("Focus this machine first".into());
        }
        self.cancel();
        let transfer = self.port.begin_transfer(Arc::default())?;
        self.read_mac(ui, transfer, change(), None)
    }

    fn read_mac(
        &mut self,
        ui: GHScreenUIPtr,
        transfer: Arc<Transfer>,
        cc: i64,
        requested: Option<&str>,
    ) -> Result<Option<Job>, String> {
        let mut kind = -1;
        let mut len = 0;
        let settings = policy(&self.settings);
        if !settings.sends("text") {
            return Err("Mac to guest clipboard sharing is off".into());
        }
        let plain = settings.clipboard_plain_text;
        let rich = requested.is_none_or(|k| k == RICH) && self.port.supports(RICH) && !plain;
        let images = requested.is_none_or(|k| k == PNG) && self.port.takes_images() && !plain;
        let raw = unsafe { gh_screen_read_item(rich, images, requested == Some(PNG), &mut kind, &mut len) };
        if raw.is_null() {
            if kind == 3 && plain {
                return Err("This machine's clipboard passes plain text only".into());
            }
            if kind == 3
                && requested.is_none_or(|k| k == FILES)
                && settings.sends(FILES)
                && self.port.supports(FILES)
                && cc == change()
            {
                self.pending_copy = Some((cc, transfer));
                unsafe { gh_screen_confirm_files(ui, cc) };
                return Ok(None);
            }
            return Err("No shareable item on the Mac clipboard".into());
        }
        let bytes = unsafe { std::slice::from_raw_parts(raw, len) }.to_vec();
        unsafe { libc::free(raw.cast()) };
        let format = match kind {
            0 => "text",
            1 => PNG,
            2 => RICH,
            _ => return Err("Unsupported clipboard format".into()),
        };
        if requested.is_some_and(|k| k != format) {
            return Err("Clipboard format changed".into());
        }
        let port = self.port.clone();
        self.prepared = Arc::downgrade(&transfer);
        Ok(Some(Job::new(transfer, move |transfer| {
            if cc != change() {
                return Err("Clipboard changed".into());
            }
            let id = port.send_transfer(format, bytes, transfer.clone())?;
            transfer.wait(id, format == "text", Duration::from_secs(30))?;
            Ok("Sent to guest clipboard".into())
        })))
    }
}

pub struct Job {
    desktop_stop: Option<Arc<AtomicBool>>,
    transfer: Option<Arc<Transfer>>,
    target_watch: Option<Arc<DropTargetWatch>>,
    run: Box<dyn FnOnce() -> Result<String, String> + Send>,
}

impl Job {
    fn new(
        transfer: Arc<Transfer>,
        run: impl FnOnce(Arc<Transfer>) -> Result<String, String> + Send + 'static,
    ) -> Self {
        Self::new_with_watch(transfer, None, run)
    }

    fn new_with_watch(
        transfer: Arc<Transfer>,
        target_watch: Option<Arc<DropTargetWatch>>,
        run: impl FnOnce(Arc<Transfer>) -> Result<String, String> + Send + 'static,
    ) -> Self {
        Self {
            desktop_stop: None,
            transfer: Some(transfer.clone()),
            target_watch,
            run: Box::new(move || run(transfer)),
        }
    }

    pub fn desktop(run: impl FnOnce(&dyn Fn() -> bool) -> Result<String, String> + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        Self {
            desktop_stop: Some(stop.clone()),
            transfer: None,
            target_watch: None,
            run: Box::new(move || run(&|| stop.load(Ordering::Acquire))),
        }
    }
}

struct Running {
    desktop_stop: Option<Arc<AtomicBool>>,
    transfer: Option<Arc<Transfer>>,
    target_watch: Option<Arc<DropTargetWatch>>,
    result: Receiver<Result<String, String>>,
    shown: Option<u64>,
}

#[derive(Default)]
pub struct TransferStatus {
    running: Option<Running>,
    clear_at: Option<Instant>,
}

fn progress(sent: u64, total: u64) -> Option<String> {
    if total < 1 << 20 {
        return None;
    }
    if sent == total {
        return Some("Waiting for guest confirmation…".into());
    }
    Some(format!(
        "Sending to guest · {}% of {:.1} MiB · Esc to cancel",
        sent * 100 / total,
        total as f64 / 1048576.0
    ))
}

impl TransferStatus {
    pub fn can_start(&self, key_window: bool) -> bool {
        key_window && self.running.is_none()
    }

    #[cfg(test)]
    pub(crate) fn arm_drop_watch_for_test(&mut self) {
        let (_tx, rx) = mpsc::channel();
        self.running = Some(Running {
            desktop_stop: None,
            transfer: None,
            target_watch: Some(Arc::new(DropTargetWatch::armed())),
            result: rx,
            shown: None,
        });
    }

    #[cfg(test)]
    pub(crate) fn target_changed_for_test(&self) -> bool {
        self.running.as_ref().and_then(|r| r.target_watch.as_ref()).is_some_and(|w| w.changed())
    }

    pub fn cancel(&self) {
        if let Some(stop) = self.running.as_ref().and_then(|r| r.desktop_stop.as_ref()) {
            stop.store(true, Ordering::Release);
        }
        if let Some(transfer) = self.running.as_ref().and_then(|r| r.transfer.as_ref()) {
            transfer.cancel();
        }
    }

    /// Cancels an active drop whose destination has not yet settled (or, with an older helper,
    /// has not yet been packed and sent) when user input may switch Explorer tabs or folders.
    pub fn input_may_change_target(&self) {
        let Some(running) = self.running.as_ref() else { return };
        let Some(watch) = running.target_watch.as_ref() else { return };
        if let Some(transfer) = running.transfer.as_ref() {
            transfer.cancel_in_time(|| watch.trip());
        } else {
            watch.trip();
        }
    }

    pub fn note(&mut self, ui: GHScreenUIPtr, msg: &str) {
        unsafe { gh_screen_ui_set_pointer_note(ui, cstr(msg).as_ptr()) };
        self.clear_at = Some(Instant::now() + Duration::from_secs(4));
    }

    pub fn start(&mut self, ui: GHScreenUIPtr, job: Job) {
        let (send, result) = mpsc::channel();
        let note = if job.transfer.is_some() {
            "Sending to guest… · Esc to cancel"
        } else {
            "Sending files to guest Desktop…"
        };
        self.note(ui, note);
        self.clear_at = None;
        self.running = Some(Running {
            desktop_stop: job.desktop_stop,
            transfer: job.transfer,
            target_watch: job.target_watch,
            result,
            shown: None,
        });
        thread::spawn(move || {
            let _ = send.send((job.run)());
        });
    }

    // Only the session ticker touches the view. A worker can finish after the window closes.
    pub fn tick(&mut self, ui: GHScreenUIPtr) {
        let Some(running) = self.running.as_mut() else {
            if self.clear_at.is_some_and(|t| t <= Instant::now()) {
                self.clear_at = None;
                unsafe { gh_screen_ui_set_pointer_note(ui, std::ptr::null()) };
            }
            return;
        };
        let msg = match running.result.try_recv() {
            Ok(Ok(msg)) => msg,
            Ok(Err(msg)) => msg,
            Err(TryRecvError::Disconnected) => "Transfer interrupted".into(),
            Err(TryRecvError::Empty) => {
                if let Some(transfer) = &running.transfer {
                    let (sent, total) = transfer.progress();
                    if running.shown != Some(sent)
                        && let Some(msg) = progress(sent, total)
                    {
                        running.shown = Some(sent);
                        unsafe { gh_screen_ui_set_pointer_note(ui, cstr(&msg).as_ptr()) };
                    }
                }
                return;
            }
        };
        self.running = None;
        self.note(ui, &msg);
    }
}

impl Drop for TransferStatus {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
#[test]
fn only_the_focused_idle_viewer_accepts_a_send_command() {
    let mut status = TransferStatus::default();
    assert!(!status.can_start(false));
    assert!(status.can_start(true));
    let (send, result) = mpsc::channel();
    status.running =
        Some(Running { desktop_stop: None, transfer: None, target_watch: None, result, shown: None });
    assert!(!status.can_start(true));
    assert!(!status.can_start(false));
    send.send(Ok("Done".into())).unwrap();
    status.tick(std::ptr::null_mut());
    assert!(status.can_start(true));
}

#[cfg(test)]
#[test]
fn progress_distinguishes_sending_from_guest_confirmation() {
    assert_eq!(progress(0, 0), None);
    assert_eq!(progress(10, 100), None);
    assert_eq!(progress(1 << 20, 4 << 20).unwrap(), "Sending to guest · 25% of 4.0 MiB · Esc to cancel");
    assert_eq!(progress(4 << 20, 4 << 20).unwrap(), "Waiting for guest confirmation…");
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
#[test]
fn drop_respects_drag_settings_and_reports_desktop_destination() {
    use std::io::{BufReader, Read, Write};
    use std::os::unix::net::UnixListener;
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("hello.txt");
    std::fs::write(&sample, b"hi").unwrap();
    let settings = tmp.path().join("machine.json");
    let socket = tmp.path().join("clip");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut bridge = Bridge::open(socket.to_str().unwrap(), settings.clone());
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut reader = BufReader::new(peer.try_clone().unwrap());
    let kinds = format!("[\"text\",\"{DROP}\",\"{}\"]", guesthouse_core::clipboard::DROP_TARGET);
    peer.write_all(format!("{{\"hello\":2,\"start\":true,\"kinds\":{kinds}}}\n").as_bytes()).unwrap();
    let hello = guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    assert!(hello.contains("\"hello\":2"));
    bridge.set_focus(true);
    // Drag off, clipboard off, or plain-text-only must refuse the drop.
    for json in [
        r#"{"clipboard":false}"#,
        r#"{"clipboard":true,"clipboard_drag_to_guest":false}"#,
        r#"{"clipboard":true,"clipboard_plain_text":true}"#,
        r#"{"clipboard":true,"clipboard_to_guest":"off"}"#,
    ] {
        std::fs::write(&settings, json).unwrap();
        let err = bridge.prepare(vec![sample.clone()], None, false, || true).err().unwrap();
        assert_eq!(err, "File sharing in this direction is off");
    }
    std::fs::write(&settings, r#"{"clipboard":true,"clipboard_drag_to_guest":true}"#).unwrap();
    bridge.drop_settle_wait = Duration::from_millis(150);
    for (to_desktop, expected) in [(false, "Copied to Windows"), (true, "Copied to Windows Desktop")] {
        let job = bridge.prepare(vec![sample.clone()], None, to_desktop, || true).unwrap();
        // The drop-target settle line goes out immediately before packing even starts on the worker.
        let settle_line =
            guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
        let settle: serde_json::Value = serde_json::from_str(&settle_line).unwrap();
        let reserved = settle["drop"]["id"].as_u64().unwrap();
        let handle = thread::spawn(move || (job.run)());
        // Helper confirms the settled folder before the worker packs and sends the body.
        peer.write_all(format!("{{\"drop\":{{\"id\":{reserved},\"folder\":\"C:\\\\TabA\"}}}}\n").as_bytes())
            .unwrap();
        let line = guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
        let header: serde_json::Value = serde_json::from_str(&line).unwrap();
        let id = header["data"]["id"].as_u64().unwrap();
        assert_eq!(id, reserved);
        let size = header["data"]["bytes"].as_u64().unwrap() as usize;
        assert_eq!(header["data"]["kind"].as_str(), Some(DROP));
        let mut body = vec![0u8; size];
        reader.read_exact(&mut body).unwrap();
        peer.write_all(format!("{{\"took\":{id}}}\n").as_bytes()).unwrap();
        assert_eq!(handle.join().unwrap().unwrap(), expected);
    }
    // Switching the target window cancels immediately with a clear message and frees the reservation.
    let still_same = Arc::new(AtomicBool::new(true));
    let check_same = Arc::clone(&still_same);
    let job = bridge
        .prepare(vec![sample.clone()], None, false, move || check_same.load(Ordering::Acquire))
        .unwrap();
    let settle_line =
        guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let reserved =
        serde_json::from_str::<serde_json::Value>(&settle_line).unwrap()["drop"]["id"].as_u64().unwrap();
    still_same.store(false, Ordering::Release);
    assert_eq!((job.run)().unwrap_err(), "The drop target changed");
    let cancel_line =
        guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let cancel: serde_json::Value = serde_json::from_str(&cancel_line).unwrap();
    assert_eq!(cancel["drop"]["id"].as_u64(), Some(reserved));
    assert_eq!(cancel["drop"]["cancel"].as_bool(), Some(true));
    // Failed packing after settling also frees the reservation.
    let missing = tmp.path().join("does-not-exist.txt");
    let job = bridge.prepare(vec![missing], None, false, || true).unwrap();
    let settle_line =
        guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let reserved =
        serde_json::from_str::<serde_json::Value>(&settle_line).unwrap()["drop"]["id"].as_u64().unwrap();
    peer.write_all(format!("{{\"drop\":{{\"id\":{reserved},\"folder\":\"C:\\\\TabA\"}}}}\n").as_bytes())
        .unwrap();
    assert!((job.run)().is_err());
    let cancel_line =
        guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let cancel: serde_json::Value = serde_json::from_str(&cancel_line).unwrap();
    assert_eq!(cancel["drop"]["id"].as_u64(), Some(reserved));
    assert_eq!(cancel["drop"]["cancel"].as_bool(), Some(true));
    // Refusal during reservation stops immediately before packing.
    let job = bridge.prepare(vec![sample.clone()], None, false, || true).unwrap();
    let settle_line =
        guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let reserved =
        serde_json::from_str::<serde_json::Value>(&settle_line).unwrap()["drop"]["id"].as_u64().unwrap();
    let handle = thread::spawn(move || (job.run)());
    peer.write_all(
        format!("{{\"refuse\":{{\"id\":{reserved},\"why\":\"Expected a local Explorer folder\"}}}}\n")
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(handle.join().unwrap().unwrap_err(), "Expected a local Explorer folder");
    // Older/unresponsive helper that never answers the reservation is refused cleanly and cancelled.
    let job = bridge.prepare(vec![sample.clone()], None, false, || true).unwrap();
    let settle_line =
        guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let reserved =
        serde_json::from_str::<serde_json::Value>(&settle_line).unwrap()["drop"]["id"].as_u64().unwrap();
    assert_eq!((job.run)().unwrap_err(), "Windows did not confirm the drop folder in time");
    let cancel_line =
        guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let cancel: serde_json::Value = serde_json::from_str(&cancel_line).unwrap();
    assert_eq!(cancel["drop"]["id"].as_u64(), Some(reserved));
    assert_eq!(cancel["drop"]["cancel"].as_bool(), Some(true));
    // A guest refusal after packing (e.g. Explorer tab switched during packing) surfaces clearly.
    let job = bridge.prepare(vec![sample.clone()], None, false, || true).unwrap();
    let settle_line =
        guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let reserved =
        serde_json::from_str::<serde_json::Value>(&settle_line).unwrap()["drop"]["id"].as_u64().unwrap();
    let handle = thread::spawn(move || (job.run)());
    peer.write_all(format!("{{\"drop\":{{\"id\":{reserved},\"folder\":\"C:\\\\TabA\"}}}}\n").as_bytes())
        .unwrap();
    let line = guesthouse_basics::capped_line::read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let header: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(header["data"]["id"].as_u64(), Some(reserved));
    let mut body = vec![0u8; header["data"]["bytes"].as_u64().unwrap() as usize];
    reader.read_exact(&mut body).unwrap();
    peer.write_all(
        format!("{{\"refuse\":{{\"id\":{reserved},\"why\":\"Keep the target Explorer tab open and selected\"}}}}\n")
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(handle.join().unwrap().unwrap_err(), "Keep the target Explorer tab open and selected");
}

#[cfg(test)]
#[test]
fn a_helper_that_settles_no_folder_gets_the_files_as_before() {
    use guesthouse_basics::capped_line::read_capped_line;
    use std::io::{BufReader, Read, Write};
    use std::os::unix::net::UnixListener;
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("hello.txt");
    std::fs::write(&sample, b"hi").unwrap();
    let settings = tmp.path().join("machine.json");
    std::fs::write(&settings, r#"{"clipboard":true}"#).unwrap();
    let listener = UnixListener::bind(tmp.path().join("clip")).unwrap();
    let mut bridge = Bridge::open(tmp.path().join("clip").to_str().unwrap(), settings);
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut reader = BufReader::new(peer.try_clone().unwrap());
    peer.write_all(format!("{{\"hello\":2,\"start\":true,\"kinds\":[\"{DROP}\"]}}\n").as_bytes()).unwrap();
    read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    bridge.set_focus(true);
    let job = bridge.prepare(vec![sample], None, false, || true).unwrap();
    let handle = thread::spawn(move || (job.run)());
    // The files come at once, with no word of a target before them.
    let line = read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let header: serde_json::Value = serde_json::from_str(&line).unwrap();
    let mut body = vec![0u8; header["data"]["bytes"].as_u64().unwrap() as usize];
    reader.read_exact(&mut body).unwrap();
    peer.write_all(format!("{{\"took\":{}}}\n", header["data"]["id"]).as_bytes()).unwrap();
    assert_eq!(handle.join().unwrap().unwrap(), "Copied to Windows");
    // With an older helper (no drop-target), user input before files are packed and sent cancels
    // with "The drop target changed" and sends no data frame.
    let job = bridge.prepare(vec![tmp.path().join("hello.txt")], None, false, || true).unwrap();
    let mut status = TransferStatus::default();
    let (tx, rx) = mpsc::channel();
    status.running = Some(Running {
        desktop_stop: None,
        transfer: job.transfer.clone(),
        target_watch: job.target_watch.clone(),
        result: rx,
        shown: None,
    });
    status.input_may_change_target();
    let err = (job.run)().unwrap_err();
    assert_eq!(err, "The drop target changed");
    let _ = tx.send(Err(err));
    status.tick(std::ptr::null_mut());
    // Once Windows has every byte it takes the files, whatever is clicked then. What it says counts:
    // that it took them, or why it did not.
    for (said, shown) in [
        ("{\"took\":ID}\n", Ok("Copied to Windows".to_owned())),
        ("{\"refuse\":{\"id\":ID,\"why\":\"No room\"}}\n", Err("No room".to_owned())),
    ] {
        let job = bridge.prepare(vec![tmp.path().join("hello.txt")], None, false, || true).unwrap();
        status.running = Some(Running {
            desktop_stop: None,
            transfer: job.transfer.clone(),
            target_watch: job.target_watch.clone(),
            result: mpsc::channel().1,
            shown: None,
        });
        let worker = thread::spawn(move || (job.run)());
        let line = read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
        let header: serde_json::Value = serde_json::from_str(&line).unwrap();
        let mut body = vec![0u8; header["data"]["bytes"].as_u64().unwrap() as usize];
        reader.read_exact(&mut body).unwrap();
        status.input_may_change_target();
        peer.write_all(said.replace("ID", &header["data"]["id"].to_string()).as_bytes()).unwrap();
        assert_eq!(worker.join().unwrap(), shown);
    }
    // With a settling helper, user input before the helper confirms the drop folder cancels
    // immediately with "The drop target changed" and frees the reservation.
    peer.write_all(
        format!(
            "{{\"hello\":2,\"start\":true,\"kinds\":[\"text\",\"{DROP}\",\"{}\"]}}\n",
            guesthouse_core::clipboard::DROP_TARGET
        )
        .as_bytes(),
    )
    .unwrap();
    read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let job = bridge.prepare(vec![tmp.path().join("hello.txt")], None, false, || true).unwrap();
    let settle_line = read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let reserved =
        serde_json::from_str::<serde_json::Value>(&settle_line).unwrap()["drop"]["id"].as_u64().unwrap();
    let (tx, rx) = mpsc::channel();
    status.running = Some(Running {
        desktop_stop: None,
        transfer: job.transfer.clone(),
        target_watch: job.target_watch.clone(),
        result: rx,
        shown: None,
    });
    let worker = thread::spawn(move || (job.run)());
    // Give the worker a moment to enter wait_drop, then simulate a click/key switching tabs.
    thread::sleep(Duration::from_millis(20));
    status.input_may_change_target();
    let err = worker.join().unwrap().unwrap_err();
    assert_eq!(err, "The drop target changed");
    let cancel_line = read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let cancel: serde_json::Value = serde_json::from_str(&cancel_line).unwrap();
    assert_eq!(cancel["drop"]["id"].as_u64(), Some(reserved));
    assert_eq!(cancel["drop"]["cancel"].as_bool(), Some(true));
    let _ = tx.send(Err(err));
    status.tick(std::ptr::null_mut());
    // After a settling helper has confirmed the folder, input_may_change_target() does not cancel it.
    let job = bridge.prepare(vec![tmp.path().join("hello.txt")], None, false, || true).unwrap();
    let settle_line = read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let reserved =
        serde_json::from_str::<serde_json::Value>(&settle_line).unwrap()["drop"]["id"].as_u64().unwrap();
    let (tx, rx) = mpsc::channel();
    status.running = Some(Running {
        desktop_stop: None,
        transfer: job.transfer.clone(),
        target_watch: job.target_watch.clone(),
        result: rx,
        shown: None,
    });
    let worker = thread::spawn(move || (job.run)());
    peer.write_all(format!("{{\"drop\":{{\"id\":{reserved},\"folder\":\"C:\\\\TabA\"}}}}\n").as_bytes())
        .unwrap();
    let line = read_capped_line(&mut reader, 1 << 16).unwrap().unwrap();
    let header: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(header["data"]["id"].as_u64(), Some(reserved));
    // Now settled and already sending: late user input does not trip the disarmed watch.
    status.input_may_change_target();
    let mut body = vec![0u8; header["data"]["bytes"].as_u64().unwrap() as usize];
    reader.read_exact(&mut body).unwrap();
    peer.write_all(format!("{{\"took\":{reserved}}}\n").as_bytes()).unwrap();
    assert_eq!(worker.join().unwrap().unwrap(), "Copied to Windows");
    let _ = tx.send(Ok("Copied to Windows".into()));
    status.tick(std::ptr::null_mut());
}

#[cfg(test)]
#[test]
fn private_pasteboard_round_trip() {
    assert_eq!(unsafe { gh_screen_test_pasteboard() }, 0);
}

/// The next line the viewer wrote to its port, without the line end.
#[cfg(all(test, private_drag_board))]
fn next_line(reader: &mut impl std::io::BufRead) -> String {
    guesthouse_basics::capped_line::read_capped_line(reader, 1 << 16).unwrap().expect("a line")
}

/// The private board is one for the process: the tests that write to it take turns.
#[cfg(all(test, private_drag_board))]
static PRIVATE_BOARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

// GH_TEST_FULL_DRAG links a unique pasteboard in place of the Mac's general clipboard.
#[cfg(all(test, private_drag_board))]
#[test]
fn only_the_explicit_command_sends_a_private_board_item() {
    let _turn = PRIVATE_BOARD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixListener;
    unsafe extern "C" {
        fn gh_test_set_private_board(concealed: bool);
    }
    let tmp = tempfile::tempdir().unwrap();
    let settings = tmp.path().join("machine.json");
    std::fs::write(&settings, r#"{"clipboard":true}"#).unwrap();
    let socket = tmp.path().join("clip");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut bridge = Bridge::open(socket.to_str().unwrap(), settings);
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut lines = BufReader::new(peer.try_clone().unwrap());
    let hello = b"{\"hello\":2,\"start\":true,\"kinds\":[\"text\",\"image/png\"]}\n";
    let ui = std::ptr::null_mut();
    unsafe { gh_test_set_private_board(false) };
    peer.write_all(hello).unwrap();
    let greeting = next_line(&mut lines);
    assert!(greeting.contains("\"hello\":2"));
    bridge.sync(ui, true);
    bridge.sync(ui, true);
    // A restart is a barrier on the port. No sleep or live desktop is needed.
    peer.write_all(hello).unwrap();
    assert_eq!(next_line(&mut lines), greeting);
    unsafe { gh_test_set_private_board(true) };
    assert!(bridge.send_mac(ui).is_err());
    unsafe { gh_test_set_private_board(false) };
    let job = bridge.send_mac(ui).unwrap().unwrap();
    (job.run)().unwrap();
    assert_eq!(next_line(&mut lines), r#"{"text":"test copy"}"#);
    peer.write_all(hello).unwrap();
    assert_eq!(next_line(&mut lines), greeting);
    let job = bridge.send_mac(ui).unwrap().unwrap();
    unsafe { gh_test_set_private_board(true) };
    assert!((job.run)().is_err());
    unsafe { gh_test_set_private_board(false) };
    let job = bridge.send_mac(ui).unwrap().unwrap();
    job.transfer.as_ref().unwrap().cancel();
    assert!((job.run)().is_err());
    peer.write_all(hello).unwrap();
    assert_eq!(next_line(&mut lines), greeting);
}

/// What the private board holds as text, for the tests below.
#[cfg(all(test, private_drag_board))]
fn private_board_text() -> Option<String> {
    let (mut kind, mut len) = (-1, 0);
    let raw = unsafe { gh_screen_read_item(false, false, false, &mut kind, &mut len) };
    if raw.is_null() || kind != 0 {
        return None;
    }
    let text = String::from_utf8(unsafe { std::slice::from_raw_parts(raw, len) }.to_vec()).ok();
    unsafe { libc::free(raw.cast()) };
    text
}

// The guest may write to the Mac's pasteboard only while its window has the person's focus.
#[cfg(all(test, private_drag_board))]
#[test]
fn a_guest_copy_waits_for_the_viewers_focus_before_it_replaces_the_board() {
    let _turn = PRIVATE_BOARD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixListener;
    unsafe extern "C" {
        fn gh_test_set_private_board(concealed: bool);
    }
    let tmp = tempfile::tempdir().unwrap();
    let settings = tmp.path().join("machine.json");
    std::fs::write(&settings, r#"{"clipboard":true}"#).unwrap();
    let socket = tmp.path().join("clip");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut bridge = Bridge::open(socket.to_str().unwrap(), settings);
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut lines = BufReader::new(peer.try_clone().unwrap());
    let ui = std::ptr::null_mut();
    // The person copied this in another Mac app, and the machine's window is in the background.
    unsafe { gh_test_set_private_board(false) };
    let before = change();
    peer.write_all(b"{\"hello\":2,\"start\":true,\"kinds\":[\"text\",\"image/png\"]}\n").unwrap();
    assert!(next_line(&mut lines).contains("\"hello\":2"));
    peer.write_all(b"{\"text\":\"guest one\"}\n{\"text\":\"guest two\"}\n").unwrap();
    let arrived = |what: &str, mut done: Box<dyn FnMut() -> bool + '_>| {
        let waited = Instant::now();
        while !done() {
            assert!(waited.elapsed() < Duration::from_secs(3), "{what} never arrived");
            thread::sleep(Duration::from_millis(5));
        }
    };
    arrived("the guest's text", Box::new(|| bridge.port.text_waiting()));
    for _ in 0..3 {
        bridge.sync(ui, false);
    }
    assert_eq!(change(), before, "an unfocused viewer wrote to the pasteboard");
    assert_eq!(private_board_text().as_deref(), Some("test copy"));
    // The person comes back to the machine: its latest copy is taken, once.
    bridge.sync(ui, true);
    assert_eq!(private_board_text().as_deref(), Some("guest two"));
    let after = change();
    bridge.sync(ui, true);
    assert_eq!(change(), after);
    // The same for an offer of bytes: nothing is asked of the guest from the background.
    unsafe { gh_test_set_private_board(false) };
    let before = change();
    peer.write_all(b"{\"offer\":{\"id\":7,\"kind\":\"image/png\"}}\n").unwrap();
    // Asking for the offer without waiting says whether it arrived, and leaves it untaken.
    let asked =
        || bridge.port.fetch(7, Duration::ZERO) == Err(guesthouse_core::clipboard::FetchError::Timeout);
    arrived("the guest's offer", Box::new(asked));
    for _ in 0..3 {
        bridge.sync(ui, false);
    }
    assert!(bridge.incoming.is_none(), "an unfocused viewer took the guest's offer");
    assert_eq!(change(), before);
    bridge.sync(ui, true);
    assert!(bridge.incoming.is_some(), "the focused viewer did not take the guest's offer");
    assert_eq!(private_board_text().as_deref(), Some("test copy"));
}

// What a Mac program finds on the pasteboard after the guest copied rich text.
#[cfg(all(test, private_drag_board))]
#[test]
fn a_guests_rich_text_reaches_the_board_rewritten_and_as_text_alone_under_the_limit() {
    use guesthouse_core::clipboard::wire;
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixListener;
    unsafe extern "C" {
        fn gh_test_set_private_board(concealed: bool);
    }
    let _turn = PRIVATE_BOARD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let settings = tmp.path().join("machine.json");
    std::fs::write(&settings, r#"{"clipboard":true}"#).unwrap();
    let socket = tmp.path().join("clip");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut bridge = Bridge::open(socket.to_str().unwrap(), settings.clone());
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut lines = BufReader::new(peer.try_clone().unwrap());
    let ui = std::ptr::null_mut();
    peer.write_all(b"{\"hello\":2,\"start\":true,\"kinds\":[\"text\",\"text/rtf+plain\"]}\n").unwrap();
    assert!(next_line(&mut lines).contains("text/rtf+plain"));
    // The board's item as `text NUL rtf`, or its text alone, with the kind the shim names.
    let board = || {
        let (mut kind, mut len) = (-1, 0);
        let raw = unsafe { gh_screen_read_item(true, false, false, &mut kind, &mut len) };
        if raw.is_null() {
            return (kind, Vec::new());
        }
        let bytes = unsafe { std::slice::from_raw_parts(raw, len) }.to_vec();
        unsafe { libc::free(raw.cast()) };
        (kind, bytes)
    };
    let mut copy = |bridge: &mut Bridge, id: u64, text: &str| {
        unsafe { gh_test_set_private_board(false) };
        let body = format!(
            "{text}\0{{\\rtf1\\ansi {{\\field{{\\*\\fldinst HYPERLINK \"file:///Users/Shared/x.command\"}}\
             {{\\fldrslt {text}}}}}{{\\pict\\pngblip 8950}}{{\\object\\objemb{{\\*\\objdata 01}}}}}}"
        );
        peer.write_all(format!("{{\"offer\":{{\"id\":{id},\"kind\":\"text/rtf+plain\"}}}}\n").as_bytes())
            .unwrap();
        let waited = Instant::now();
        while bridge.incoming.is_none() {
            assert!(waited.elapsed() < Duration::from_secs(3), "the offer never arrived");
            bridge.sync(ui, true);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(next_line(&mut lines), wire::want_line(id, RICH).trim_end());
        let sum = wire::sha256(body.as_bytes());
        peer.write_all(wire::data_line(id, RICH, body.len() as u64, &sum).as_bytes()).unwrap();
        peer.write_all(body.as_bytes()).unwrap();
        let waited = Instant::now();
        while bridge.incoming.is_some() {
            assert!(waited.elapsed() < Duration::from_secs(3), "the item never arrived");
            bridge.sync(ui, true);
            thread::sleep(Duration::from_millis(5));
        }
    };
    copy(&mut bridge, 1, "first");
    assert_eq!(board(), (2, b"first\0{\\rtf1 \\ansi {first}}".to_vec()));
    std::fs::write(&settings, r#"{"clipboard":true,"clipboard_plain_text":true}"#).unwrap();
    copy(&mut bridge, 2, "second");
    assert_eq!(board(), (0, b"second".to_vec()));
    // Under the limit the explicit command sends text alone, and no Finder items.
    assert!(bridge.send_mac(ui).unwrap().is_some());
}

// What the system's decoder and a Mac program get after the guest copied an image.
#[cfg(all(test, private_drag_board))]
#[test]
fn a_guests_image_reaches_the_board_written_anew_without_what_it_carried() {
    use guesthouse_core::clipboard::wire;
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixListener;
    unsafe extern "C" {
        fn gh_test_set_private_board(concealed: bool);
    }
    // One pixel with a text chunk, as a guest may send it.
    const CARRIED: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\x16\x74\x45\x58\x74\x43\x6f\x6d\x6d\x65\x6e\x74\x00\x66\x72\x6f\x6d\x20\x74\x68\x65\x20\x67\x75\x65\x73\x74\x15\x40\x06\x84\x00\x00\x00\x0d\x49\x44\x41\x54\x78\x9c\x63\x10\x54\x32\xfe\x0f\x00\x02\x14\x01\x66\x04\xe0\xde\x7f\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";
    let _turn = PRIVATE_BOARD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let settings = tmp.path().join("machine.json");
    std::fs::write(&settings, r#"{"clipboard":true}"#).unwrap();
    let socket = tmp.path().join("clip");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut bridge = Bridge::open(socket.to_str().unwrap(), settings);
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut lines = BufReader::new(peer.try_clone().unwrap());
    let ui = std::ptr::null_mut();
    unsafe { gh_test_set_private_board(false) };
    peer.write_all(b"{\"hello\":2,\"start\":true,\"kinds\":[\"text\",\"image/png\"]}\n").unwrap();
    assert!(next_line(&mut lines).contains("\"hello\":2"));
    peer.write_all(b"{\"offer\":{\"id\":3,\"kind\":\"image/png\"}}\n").unwrap();
    let waited = Instant::now();
    while bridge.incoming.is_none() {
        assert!(waited.elapsed() < Duration::from_secs(3), "the offer never arrived");
        bridge.sync(ui, true);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(next_line(&mut lines), wire::want_line(3, PNG).trim_end());
    peer.write_all(wire::data_line(3, PNG, CARRIED.len() as u64, &wire::sha256(CARRIED)).as_bytes()).unwrap();
    peer.write_all(CARRIED).unwrap();
    let waited = Instant::now();
    while bridge.incoming.is_some() {
        assert!(waited.elapsed() < Duration::from_secs(3), "the image never arrived");
        bridge.sync(ui, true);
        thread::sleep(Duration::from_millis(5));
    }
    let (mut kind, mut len) = (-1, 0);
    let raw = unsafe { gh_screen_read_item(false, true, false, &mut kind, &mut len) };
    assert!(!raw.is_null() && kind == 1);
    let png = unsafe { std::slice::from_raw_parts(raw, len) }.to_vec();
    unsafe { libc::free(raw.cast()) };
    assert!(CARRIED.windows(4).any(|chunk| chunk == b"tEXt"));
    assert!(!png.windows(4).any(|chunk| chunk == b"tEXt") && png != CARRIED);
    assert_eq!(png_from_guest(&png).as_deref(), png_from_guest(CARRIED).as_deref());
}

#[cfg(all(test, private_drag_board))]
mod offers;
