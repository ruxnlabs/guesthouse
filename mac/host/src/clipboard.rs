// SPDX-License-Identifier: GPL-2.0-or-later
//! Text, images and files shared between the Mac's clipboard and a Linux or Windows machine's, while its
//! screen is open.
//!
//! The machine has a port of its own for it (`PORT_NAME`, a `virtserialport`), which QEMU gives
//! the Mac as a socket in the machine's run folder. A helper in the guest's desktop holds the
//! other end. Each way a line is one JSON object: `{"text":"..."}` is what was just copied, and
//! the guest says `{"hello":1}` when it starts listening, which it also does each time this end
//! connects. Nothing is sent to a guest that has not said hello: with no helper there QEMU would
//! keep it for whoever opens the port next.
//!
//! A helper of version 2 says `{"hello":2,"kinds":[...]}` and is answered with this end's hello;
//! then PNG images cross too, as raw bytes after a header (`guesthouse_clipboard_core::wire`):
//! the viewer sends on command or answers a negotiated offer. It fetches guest offers and checks the
//! pasteboard generation before publishing them. Windows advertises extra RTF, file and drag
//! kinds on this port. An older helper is sent nothing of version 2.
//!
//! As with input, a thread of its own connects and writes, so the window never waits on QEMU or
//! on the guest, except in `fetch`, which waits for the guest's bytes by design. The window says
//! what the Mac's clipboard holds (`offer`, `offer_image`) and asks what the guest copied (`take`,
//! `take_image_offer`); which text or image both ends already have is kept here, so nothing goes
//! round twice.

use crate::link::connect_long;
use crate::store;
#[cfg(test)]
use crate::store::MACHINE_FILE;
pub use guesthouse_clipboard_core::image::png_from_guest;
pub use guesthouse_clipboard_core::policy::{Policy, Switch, ToGuest};
pub use guesthouse_clipboard_core::wire;
pub use guesthouse_clipboard_core::wire::{DRAG, DROP, FILES, MOST_DATA, PNG, RICH};
use guesthouse_clipboard_core::{Arrival, Out, Session, passes, read_line};
pub use guesthouse_clipboard_core::{FetchError, GuestOffer, ImageRefused};
#[cfg(test)]
use serde_json::Value;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Turns the machine's clipboard sharing on or off: the `clipboard` key of its `machine.json`, off
/// unless the person turned it on, as on the Linux host. Every other setting in the file stays.
pub fn set_enabled(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    set_switch(machines, id, Switch::Clipboard, on)
}

pub fn set_switch(machines: &Path, id: &str, switch: Switch, on: bool) -> Result<(), String> {
    store::update_settings_json(machines, id, |settings| {
        settings[switch.key()] = on.into();
        Ok(())
    })
}

pub fn set_to_guest(machines: &Path, id: &str, mode: ToGuest) -> Result<(), String> {
    store::update_settings_json(machines, id, |settings| {
        settings["clipboard_to_guest"] = mode.name().into();
        Ok(())
    })
}

pub fn policy(file: &Path) -> Policy {
    store::read_settings(file).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

pub fn plain_text_only(settings: &Path) -> bool {
    policy(settings).clipboard_plain_text
}

/// A rich item of the guest (its plain text, one NUL, its RTF) as the Mac's pasteboard gets it:
/// the text, and the item again with the RTF rewritten by `guesthouse_clipboard_core::rtf`, which
/// lets through text, formatting and web or mail links only. `None` for the item when `plain` is
/// set or the RTF cannot be rewritten: the text goes alone then. `None` at all when the item is
/// not of that form.
pub fn rich_from_guest(item: &[u8], plain: bool) -> Option<(String, Option<Vec<u8>>)> {
    let (text, rtf) = guesthouse_clipboard_core::rtf::split(item)?;
    let rich = rtf.filter(|_| !plain).map(|rtf| [text.as_bytes(), &[0], &rtf].concat());
    Some((text.to_string(), rich))
}

/// Turns the plain-text limit of the machine's clipboard on or off, leaving every other setting.
pub fn set_plain_text_only(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    set_switch(machines, id, Switch::PlainText, on)
}

/// The port's name in the guest: `/dev/virtio-ports/NAME` in Linux, `\\.\Global\NAME` in Windows.
pub const PORT_NAME: &str = "com.ruxn.guesthouse.clipboard";
/// How long to wait between tries to reach QEMU.
const RETRY: Duration = Duration::from_millis(250);
/// How long a text may take to write before the socket is given up on.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the guest may leave a body it is sending without a byte, and how long a whole body may
/// take: 64 MiB took about 2 s on the port (around 31 MiB/s measured), so a guest that
/// sends slower than about 2 MiB/s is cut off and the port is free again.
const BODY_IDLE: Duration = Duration::from_secs(5);
const BODY_WHOLE: Duration = Duration::from_secs(30);
/// The most answers that may wait for the writing thread. Only a hello is answered, so a helper
/// never has more than a few waiting; a guest that says hello without end, faster than the
/// answers leave or without reading them, is cut off here instead of growing the queue.
const MOST_ANSWERS_WAITING: usize = 64;
/// What a body's buffer starts at: it grows with the bytes that came, not with what the header
/// said, so a header alone makes the Mac hold no more than this.
const BODY_START: usize = 1 << 20;

enum Message {
    /// The Mac's clipboard holds this.
    Offer(String),
    /// The Mac's clipboard holds this PNG, numbered by `Clipboard::offer_image`.
    OfferImage(u64, Arc<Vec<u8>>),
    /// The `want` line of a fetch.
    Want(u64, Out),
    Announce(Vec<&'static str>, Arc<Transfer>),
    Send(u64, &'static str, Arc<Vec<u8>>, Arc<Transfer>),
    /// What to write, from the thread that reads connection number `.0`.
    Answer(u64, u64, Vec<Out>),
    /// Connection number `.0` ended.
    Gone(u64),
    Close,
}

/// The state both threads and the window share, and the bell `fetch` waits on.
#[derive(Default)]
struct Shared {
    session: Mutex<Session>,
    changed: Condvar,
    reader: AtomicU64,
    /// Answers the reading thread handed to the writing thread that it has not taken yet.
    answers_waiting: AtomicUsize,
}

/// One action in one helper session. A file worker obtains this before packing a tree.
pub struct Transfer {
    shared: Arc<Shared>,
    epoch: u64,
    policy: Policy,
    automatic: Option<Announcement>,
    cancelled: Arc<AtomicBool>,
    sent: AtomicU64,
    total: AtomicU64,
}

struct Announcement {
    id: u64,
    granted: std::sync::OnceLock<&'static str>,
    current: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Transfer {
    fn stale(&self) -> bool {
        self.cancelled() || self.automatic.as_ref().is_some_and(|a| !(a.current)())
    }

    pub fn take_request(&self) -> Option<&'static str> {
        let id = self.automatic.as_ref()?.id;
        if self.stale() {
            return None;
        }
        let kind = locked(&self.shared).take_request(id)?;
        self.automatic.as_ref()?.granted.set(kind).ok()?;
        Some(kind)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let mut session = locked(&self.shared);
        if let Some(a) = &self.automatic {
            session.withdraw(a.id);
        }
        self.shared.changed.notify_all();
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn progress(&self) -> (u64, u64) {
        (self.sent.load(Ordering::Acquire), self.total.load(Ordering::Acquire))
    }

    /// Text has no receipt in v1 or v2. For text only, wait for the local write.
    pub fn wait(&self, id: u64, text: bool, wait: Duration) -> Result<(), String> {
        let result = |session: &Session| {
            if self.epoch != session.epoch() || self.cancelled() {
                return Some(Err("Clipboard transfer interrupted".into()));
            }
            if text {
                let (sent, total) = self.progress();
                (total != 0 && sent == total).then_some(Ok(()))
            } else {
                session.delivery(id)
            }
        };
        let (session, _) = self
            .shared
            .changed
            .wait_timeout_while(locked(&self.shared), wait, |s| result(s).is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        result(&session).unwrap_or_else(|| {
            self.cancelled.store(true, Ordering::Release);
            Err("Clipboard transfer was not confirmed".into())
        })
    }
}

/// The window's end. Dropping it closes the socket.
pub struct Clipboard {
    sender: Sender<Message>,
    shared: Arc<Shared>,
    settings: Arc<PathBuf>,
    next_image: AtomicU64,
}

/// Whether the machine's `machine.json` has sharing on. Read at each call, so turning it off
/// stops text and images in both directions at once; a file that cannot be read means off.
fn switched_on(settings: &Path) -> bool {
    policy(settings).clipboard
}

fn locked(shared: &Shared) -> MutexGuard<'_, Session> {
    shared.session.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Clipboard {
    /// `path` need not exist yet: it is tried every second. `settings` is the machine's
    /// `machine.json`, whose `clipboard` key says whether anything may pass.
    pub fn open(path: PathBuf, settings: PathBuf) -> Clipboard {
        let (sender, receiver) = mpsc::channel();
        let shared: Arc<Shared> = Arc::default();
        let settings = Arc::new(settings);
        let (on_thread, to_self, file) = (shared.clone(), sender.clone(), settings.clone());
        thread::Builder::new()
            .name("guesthouse-clipboard".into())
            .spawn(move || run(&path, &receiver, &to_self, &on_thread, &file))
            .expect("a thread for the clipboard socket");
        Clipboard { sender, shared, settings, next_image: AtomicU64::new(1) }
    }

    /// Whether sharing is on for the machine.
    pub fn enabled(&self) -> bool {
        switched_on(&self.settings)
    }

    /// The Mac's clipboard holds `text`. It goes to the guest unless both ends have it already,
    /// or sharing is off.
    pub fn offer(&self, text: &str) {
        if passes(text) && policy(&self.settings).sends("text") {
            let _ = self.sender.send(Message::Offer(text.to_string()));
        }
    }

    /// What the guest copied since the last call, if anything.
    pub fn take(&self) -> Option<String> {
        let taken = locked(&self.shared).take_text();
        taken.filter(|_| policy(&self.settings).receives("text"))
    }

    /// Whether a text the guest copied waits for `take`. The window's tests wait on it.
    pub fn text_waiting(&self) -> bool {
        locked(&self.shared).texts().waiting_for_host().is_some()
    }

    pub fn supports(&self, kind: &str) -> bool {
        locked(&self.shared).supports(kind)
    }

    pub fn send_item(&self, kind: &'static str, data: Vec<u8>) -> Result<u64, String> {
        self.send_cancellable(kind, data, Arc::default())
    }

    pub fn send_cancellable(
        &self,
        kind: &'static str,
        data: Vec<u8>,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64, String> {
        let transfer = self.begin_transfer(cancel)?;
        self.send_transfer(kind, data, transfer)
    }

    pub fn begin_transfer(&self, cancelled: Arc<AtomicBool>) -> Result<Arc<Transfer>, String> {
        self.transfer(cancelled, None)
    }

    pub fn offer_epoch(&self) -> Option<u64> {
        let session = locked(&self.shared);
        session.accepts_mac_offers().then(|| session.epoch())
    }

    pub fn announce(
        &self,
        kinds: Vec<&'static str>,
        expected: Policy,
        epoch: u64,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Option<Arc<Transfer>> {
        if expected.clipboard_to_guest != ToGuest::Automatic || !kinds.iter().all(|k| expected.sends(k)) {
            return None;
        }
        // Distinct from guest IDs and explicit copies, including across viewer restarts.
        let mut nonce = [0; 8];
        std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut nonce).ok()?;
        let id = (1 << 48) | (u64::from_ne_bytes(nonce) & ((1 << 48) - 1));
        let transfer = self
            .transfer(
                Arc::default(),
                Some(Announcement { id, granted: Default::default(), current: Box::new(current) }),
            )
            .ok()?;
        if transfer.policy != expected || transfer.epoch != epoch {
            return None;
        }
        self.sender.send(Message::Announce(kinds, transfer.clone())).ok()?;
        Some(transfer)
    }

    fn transfer(
        &self,
        cancelled: Arc<AtomicBool>,
        automatic: Option<Announcement>,
    ) -> Result<Arc<Transfer>, String> {
        let session = locked(&self.shared);
        if session.version() == 0 {
            return Err("Clipboard is connecting. Try again when ready.".into());
        }
        Ok(Arc::new(Transfer {
            shared: self.shared.clone(),
            epoch: session.epoch(),
            policy: policy(&self.settings),
            automatic,
            cancelled,
            sent: AtomicU64::default(),
            total: AtomicU64::default(),
        }))
    }

    pub fn send_transfer(
        &self,
        kind: &'static str,
        data: Vec<u8>,
        transfer: Arc<Transfer>,
    ) -> Result<u64, String> {
        if transfer.automatic.as_ref().is_some_and(|a| a.granted.get().copied() != Some(kind))
            || !transfer.policy.sends(kind)
            || policy(&self.settings) != transfer.policy
            || (kind != "text" && !self.supports(kind))
        {
            return Err("Clipboard sharing unavailable".into());
        }
        if !Arc::ptr_eq(&self.shared, &transfer.shared)
            || transfer.stale()
            || locked(&self.shared).epoch() != transfer.epoch
        {
            return Err("Clipboard transfer interrupted".into());
        }
        if data.len() as u64 > wire::body_limit(kind) {
            return Err("Transfer exceeds the clipboard format limit".into());
        }
        if (kind == PNG && !wire::is_png(&data))
            || (kind == "text" && !std::str::from_utf8(&data).is_ok_and(|s| passes(s) && !s.contains('\0')))
        {
            return Err("Invalid clipboard contents".into());
        }
        // Keep the helper's low offer numbers distinct from outbound file acknowledgements.
        let id = transfer
            .automatic
            .as_ref()
            .map_or_else(|| (1 << 32) + self.next_image.fetch_add(1, Ordering::Relaxed), |a| a.id);
        if data.is_empty()
            || transfer
                .total
                .compare_exchange(0, data.len() as u64, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return Err("Invalid or repeated clipboard transfer".into());
        }
        self.sender.send(Message::Send(id, kind, Arc::new(data), transfer)).map_err(|_| "Disconnected")?;
        Ok(id)
    }

    /// Wait on the file worker, without holding the viewer input lock.
    pub fn wait_delivery(&self, id: u64, wait: Duration) -> Result<(), String> {
        let (session, _) = self
            .shared
            .changed
            .wait_timeout_while(locked(&self.shared), wait, |s| s.version() != 0 && s.delivery(id).is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        session.delivery(id).unwrap_or_else(|| Err("File transfer was not confirmed".into()))
    }

    pub fn current(&self, offer: &GuestOffer) -> bool {
        locked(&self.shared).current_offer() == Some(offer)
    }

    /// The version the guest's helper said hello with on this connection, 0 before it did.
    pub fn guest_version(&self) -> u64 {
        locked(&self.shared).version()
    }

    /// Whether the guest's helper takes images (version 2). One that does not is sent text only;
    /// the window need not read an image off the Mac's clipboard for it.
    pub fn takes_images(&self) -> bool {
        locked(&self.shared).takes_images()
    }

    /// The Mac's clipboard holds the PNG `png` (a TIFF is the window's to turn into PNG first).
    /// It goes to the guest unless both ends have it already: now if its helper takes images, else
    /// at its next hello if it does then. Its number is for `delivery`.
    pub fn offer_image(&self, png: Vec<u8>) -> Result<u64, ImageRefused> {
        if !policy(&self.settings).sends(PNG) {
            return Err(ImageRefused::Off);
        }
        wire::image_passes(&png)?;
        let id = self.next_image.fetch_add(1, Ordering::Relaxed);
        let _ = self.sender.send(Message::OfferImage(id, Arc::new(png)));
        Ok(id)
    }

    /// What the guest said of image `id`: on its clipboard, or why not. `None` while it said
    /// nothing (it may be an old helper, which says nothing).
    pub fn delivery(&self, id: u64) -> Option<Result<(), String>> {
        locked(&self.shared).delivery(id)
    }

    /// One offer from the helper. The caller chooses whether to fetch it.
    pub fn take_offer(&self) -> Option<GuestOffer> {
        let taken = locked(&self.shared).take_offer();
        taken.filter(|o| policy(&self.settings).receives(&o.kind))
    }

    /// The image-only interface used by the Linux clipboard probe.
    pub fn take_image_offer(&self) -> Option<GuestOffer> {
        self.take_offer().filter(|o| o.kind == PNG)
    }

    /// The bytes of the guest's offer `id`, waiting at most `wait` for them. Asks the guest only
    /// now, and only for its current offer.
    pub fn fetch(&self, id: u64, wait: Duration) -> Result<Arc<Vec<u8>>, FetchError> {
        if !self.enabled() {
            return Err(FetchError::Off);
        }
        let offer = locked(&self.shared).current_offer().cloned().ok_or(FetchError::NoOffer)?;
        if offer.id != id {
            return Err(FetchError::NoOffer);
        }
        self.fetch_offer(&offer, wait)
    }

    pub fn fetch_offer(&self, offer: &GuestOffer, wait: Duration) -> Result<Arc<Vec<u8>>, FetchError> {
        if !policy(&self.settings).receives(&offer.kind) {
            return Err(FetchError::Off);
        }
        let id = offer.id;
        let mut session = locked(&self.shared);
        if session.current_offer() != Some(offer) {
            return Err(FetchError::NoOffer);
        }
        let want = session.want(id)?;
        let _ = self.sender.send(Message::Want(session.epoch(), want));
        let until = Instant::now() + wait;
        loop {
            if let Some(result) = session.take_fetched(id) {
                return result;
            }
            let now = Instant::now();
            if now >= until {
                session.gave_up(id);
                return Err(FetchError::Timeout);
            }
            session = self
                .shared
                .changed
                .wait_timeout(session, until - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let _ = self.sender.send(Message::Close);
    }
}

fn run(
    path: &Path,
    receiver: &Receiver<Message>,
    to_self: &Sender<Message>,
    shared: &Arc<Shared>,
    settings: &Arc<PathBuf>,
) {
    let mut socket: Option<UnixStream> = None;
    let mut number = 0u64;
    let mut next_try = Instant::now();
    loop {
        if socket.is_none() && Instant::now() >= next_try {
            // A machine that is off, or one started before it had the port, has no socket: not
            // worth a line in the log every second.
            match connect(path) {
                Ok(stream) => {
                    number += 1;
                    if read_on_a_thread(&stream, number, to_self, shared, settings).is_ok() {
                        socket = Some(stream);
                    }
                }
                Err(_) => next_try = Instant::now() + RETRY,
            }
        }
        let mut stop = None;
        let message = receiver.recv_timeout(RETRY);
        if matches!(message, Ok(Message::Answer(..))) {
            shared.answers_waiting.fetch_sub(1, Ordering::AcqRel);
        }
        let outs = match message {
            Ok(Message::Offer(text)) => policy(settings)
                .sends("text")
                .then(|| locked(shared).offered(&text))
                .flatten()
                .map(Out::Line)
                .into_iter()
                .collect(),
            Ok(Message::OfferImage(id, png)) => {
                let out =
                    policy(settings).sends(PNG).then(|| locked(shared).offered_image(id, png).ok().flatten());
                out.flatten().into_iter().collect()
            }
            Ok(Message::Announce(kinds, transfer)) => {
                let Some(a) = transfer.automatic.as_ref() else { continue };
                if transfer.stale() || policy(settings) != transfer.policy {
                    continue;
                }
                let mut session = locked(shared);
                if session.epoch() != transfer.epoch || transfer.cancelled() {
                    continue;
                }
                let line = session.announce(a.id, kinds);
                stop = Some(transfer);
                line.into_iter().collect()
            }
            Ok(Message::Send(id, kind, data, transfer)) => {
                let mut session = locked(shared);
                if transfer.cancelled()
                    || session.epoch() != transfer.epoch
                    || policy(settings) != transfer.policy
                {
                    drop(session);
                    transfer.cancel();
                    continue;
                }
                let out = if transfer.automatic.is_some() {
                    session.reply(id, kind, data)
                } else {
                    session.send_once(id, kind, data)
                };
                stop = Some(transfer);
                out.into_iter().collect()
            }
            Ok(Message::Want(epoch, out)) if epoch == locked(shared).epoch() => vec![out],
            Ok(Message::Answer(from, epoch, outs)) if from == number && epoch == locked(shared).epoch() => {
                // Legacy callers may have offered an item before the first hello.
                // Keep the handshake even when sharing changed while they waited.
                let p = policy(settings);
                outs.into_iter()
                    .filter(|out| match out {
                        Out::Data { .. } => p.sends(PNG),
                        Out::Line(line) => {
                            p.sends("text") || line == &wire::hello_line() || line == &wire::extended_hello()
                        }
                    })
                    .collect()
            }
            Ok(Message::Gone(from)) if from == number => {
                hang_up(&mut socket, shared);
                next_try = Instant::now() + RETRY;
                Vec::new()
            }
            Ok(Message::Answer(..) | Message::Want(..) | Message::Gone(_))
            | Err(RecvTimeoutError::Timeout) => Vec::new(),
            Ok(Message::Close) | Err(RecvTimeoutError::Disconnected) => {
                hang_up(&mut socket, shared);
                return;
            }
        };
        if let Some(stream) = socket.as_mut()
            && outs.iter().any(|out| write_out(stream, out, settings, shared, stop.as_deref()).is_err())
        {
            // Part of a line or a body may be on its way; the guest drops what it cannot read.
            hang_up(&mut socket, shared);
            next_try = Instant::now() + RETRY;
        }
    }
}

fn write_out(
    stream: &mut UnixStream,
    out: &Out,
    settings: &Path,
    shared: &Shared,
    transfer: Option<&Transfer>,
) -> std::io::Result<()> {
    let until = Instant::now() + BODY_WHOLE;
    let stopped = || {
        Instant::now() >= until
            || transfer.is_some_and(|t| t.stale() || t.epoch != locked(shared).epoch())
            || transfer.map_or_else(|| !switched_on(settings), |t| policy(settings) != t.policy)
    };
    if stopped() && !matches!(out, Out::Line(s) if s == &wire::hello_line() || s == &wire::extended_hello()) {
        return Err(std::io::Error::other("Sharing stopped"));
    }
    match out {
        Out::Line(line) => {
            for chunk in line.as_bytes().chunks(32768) {
                if transfer.is_some() && stopped() {
                    return Err(std::io::Error::other("Transfer cancelled"));
                }
                stream.write_all(chunk)?;
            }
            if let Some(t) = transfer {
                let _session = locked(shared);
                t.sent.store(t.total.load(Ordering::Acquire), Ordering::Release);
                shared.changed.notify_all();
            }
            Ok(())
        }
        Out::Data { header, body } => {
            stream.write_all(header.as_bytes())?;
            // Never append another header to a cancelled frame. The receiver
            // publishes only after reading and verifying the entire body.
            for chunk in body.chunks(256 * 1024) {
                if stopped() {
                    return Err(std::io::Error::other("Transfer cancelled"));
                }
                stream.write_all(chunk)?;
                if let Some(t) = transfer {
                    t.sent.fetch_add(chunk.len() as u64, Ordering::Release);
                }
            }
            Ok(())
        }
    }
}

fn connect(path: &Path) -> std::io::Result<UnixStream> {
    let stream = connect_long(path)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    Ok(stream)
}

/// Closes the socket both ways, which also ends the thread that reads it.
fn hang_up(socket: &mut Option<UnixStream>, shared: &Shared) {
    if let Some(socket) = socket.take() {
        let _ = socket.shutdown(Shutdown::Both);
    }
    let mut session = locked(shared);
    shared.reader.store(0, Ordering::Release);
    session.hung_up();
    shared.changed.notify_all();
}

/// Reads the `bytes` raw bytes of a body, giving up when the guest leaves it idle or slow.
fn read_body(reader: &mut BufReader<UnixStream>, bytes: u64) -> Result<Vec<u8>, FetchError> {
    let until = Instant::now() + BODY_WHOLE;
    let _ = reader.get_ref().set_read_timeout(Some(BODY_IDLE));
    let mut body = Vec::with_capacity((bytes as usize).min(BODY_START));
    let mut chunk = vec![0u8; 1 << 16];
    let result = loop {
        let left = bytes - body.len() as u64;
        if left == 0 {
            break Ok(body);
        }
        if Instant::now() >= until {
            break Err(FetchError::Timeout);
        }
        let most = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        match reader.read(&mut chunk[..most]) {
            Ok(0) => break Err(FetchError::Ended),
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break Err(FetchError::Timeout);
            }
            Err(_) => break Err(FetchError::Ended),
        }
    };
    let _ = reader.get_ref().set_read_timeout(None);
    result
}

/// Reads the guest's lines and bodies until the connection ends, and says so then.
fn read_on_a_thread(
    stream: &UnixStream,
    number: u64,
    to_writer: &Sender<Message>,
    shared: &Arc<Shared>,
    settings: &Arc<PathBuf>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    shared.reader.store(number, Ordering::Release);
    let (to_writer, shared, settings) = (to_writer.clone(), shared.clone(), settings.clone());
    thread::Builder::new().name("guesthouse-clipboard-read".into()).spawn(move || {
        // A line too long or not UTF-8, a body cut off or a header not asked for ends the
        // connection, and the next one starts clean.
        while let Ok(Some(line)) = read_line(&mut reader) {
            let mut session = locked(&shared);
            if shared.reader.load(Ordering::Acquire) != number {
                return;
            }
            let p = policy(&settings);
            let arrival = session.arrived_if(&line, p.clipboard, |kind| p.receives(kind));
            let epoch = session.epoch();
            drop(session);
            shared.changed.notify_all();
            match arrival {
                Arrival::Answer(outs) if !outs.is_empty() => {
                    if shared.answers_waiting.fetch_add(1, Ordering::AcqRel) >= MOST_ANSWERS_WAITING {
                        shared.answers_waiting.fetch_sub(1, Ordering::AcqRel);
                        // The writing thread may be held in a write the guest does not read.
                        let _ = reader.get_ref().shutdown(Shutdown::Both);
                        break;
                    }
                    if to_writer.send(Message::Answer(number, epoch, outs)).is_err() {
                        shared.answers_waiting.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                Arrival::Answer(_) => {}
                Arrival::Body { id, bytes } => {
                    let body = read_body(&mut reader, bytes);
                    let ended = body.is_err();
                    let mut session = locked(&shared);
                    if session.epoch() != epoch {
                        return;
                    }
                    session.body_read(id, body, switched_on(&settings));
                    shared.changed.notify_all();
                    if ended {
                        break;
                    }
                }
                Arrival::Broken => break,
            }
        }
        let _ = to_writer.send(Message::Gone(number));
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Read};
    use std::os::unix::net::UnixListener;

    /// The guest's end, as QEMU hands it on: a socket that is listened on before or after.
    #[test]
    fn the_socket_is_found_when_it_comes_and_again_after_it_went() {
        let path = std::env::temp_dir().join(format!("guesthouse-clip-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let clipboard = Clipboard::open(path.clone(), on_file());
        clipboard.offer("early");
        let listener = UnixListener::bind(&path).unwrap();
        let (mut guest, _) = listener.accept().unwrap();
        guest.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        guest.write_all(b"{\"hello\":1}\n").unwrap();
        let mut lines = BufReader::new(guest.try_clone().unwrap());
        let mut line = String::new();
        lines.read_line(&mut line).unwrap();
        assert_eq!(line, "{\"text\":\"early\"}\n");
        guest.write_all("{\"text\":\"gr\u{fc}\u{df}e\"}\n".as_bytes()).unwrap();
        let waited = Instant::now();
        let taken = loop {
            if let Some(text) = clipboard.take() {
                break text;
            }
            assert!(waited.elapsed() < Duration::from_secs(10), "nothing came from the guest");
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(taken, "gr\u{fc}\u{df}e");
        assert_eq!(clipboard.take(), None);
        // The guest restarts: the port closes, and the next connection gets what there is.
        drop(lines);
        guest.shutdown(Shutdown::Both).unwrap();
        let (mut guest, _) = listener.accept().unwrap();
        guest.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        clipboard.offer("while nobody listened");
        // The offer is looked at on the clipboard's thread, which the guest's hello must not beat:
        // once it is held, the hello is answered with it. Wait for that, not for a guessed time.
        let waited = Instant::now();
        while locked(&clipboard.shared).texts().last_text() != Some("while nobody listened") {
            assert!(waited.elapsed() < Duration::from_secs(10), "the offer was never looked at");
            thread::sleep(Duration::from_millis(5));
        }
        guest.write_all(b"{\"hello\":1}\n").unwrap();
        let mut lines = BufReader::new(guest.try_clone().unwrap());
        line.clear();
        lines.read_line(&mut line).unwrap();
        assert_eq!(line, "{\"text\":\"while nobody listened\"}\n");
        drop(clipboard);
        let mut rest = Vec::new();
        lines.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty(), "closing sends nothing more");
        let _ = std::fs::remove_file(&path);
    }

    /// A settings file with sharing on, for tests of the socket alone.
    fn on_file() -> PathBuf {
        let file = std::env::temp_dir().join(format!("guesthouse-clip-{}.json", std::process::id()));
        std::fs::write(&file, r#"{"clipboard":true}"#).unwrap();
        file
    }

    /// A machine's folder made as the app makes one, with the clipboard key left alone.
    fn a_machine() -> (PathBuf, PathBuf) {
        use crate::create::{self, NewMachine};
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("gh-clip-{}-{number}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let machines = root.join("Machines");
        std::fs::create_dir_all(&machines).unwrap();
        let source = |file: &str| {
            let path = root.join(file);
            std::fs::write(&path, file).unwrap();
            path
        };
        let request = NewMachine {
            name: "m".into(),
            cores: 2,
            memory_mb: 4096,
            disk: source("disk"),
            firmware_code: source("code"),
            firmware_vars: source("vars"),
            disk_folder: None,
            host_memory_mb: 16384,
            host_cores: 8,
        };
        create::create(&machines, &request).unwrap();
        (root, machines)
    }

    #[test]
    fn cli_clipboard_settings_round_trip_and_preserve_unrelated_keys() {
        let (root, machines) = a_machine();
        let file = store::default_folder_of(&machines, "m").join(MACHINE_FILE);
        let run = |args: &[&str]| {
            let mut out = Vec::new();
            crate::cli::run(&machines, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &mut out)?;
            Ok::<_, crate::cli::Problem>(String::from_utf8(out).unwrap())
        };
        assert!(run(&["show", "m"]).unwrap().contains("clipboard-to-guest: automatic"));
        for switch in Switch::ALL {
            let key = switch.key().replace('_', "-");
            let value = if switch.on(Policy::default()) { "off" } else { "on" };
            run(&["set", "m", &key, value]).unwrap();
            assert!(run(&["show", "m"]).unwrap().contains(&format!("{key}: {value}")));
        }
        for mode in ["off", "automatic", "command"] {
            run(&["set", "m", "clipboard-to-guest", mode]).unwrap();
            assert_eq!(policy(&file).clipboard_to_guest.name(), mode);
        }
        assert!(run(&["set", "m", "clipboard-to-guest", "on"]).is_err());
        assert!(run(&["set", "m", "clipboard-to-mac", "always"]).is_err());
        assert_eq!(store::find(&machines, "m").unwrap().cores, 2);
        std::fs::write(&file, r#"{"clipboard":true,"clipboard_to_mac":"bad"}"#).unwrap();
        assert!(!policy(&file).clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sharing_is_off_when_the_key_is_absent_and_reads_back_what_was_set() {
        let (root, machines) = a_machine();
        let file = store::default_folder_of(&machines, "m").join(MACHINE_FILE);
        assert!(!store::find(&machines, "m").unwrap().clipboard_shared);
        assert!(!store::clipboard_enabled(&file));
        assert!(!store::clipboard_enabled(&root.join("nothing.json")), "no file is off");
        set_enabled(&machines, "m", true).unwrap();
        assert!(store::find(&machines, "m").unwrap().clipboard_shared);
        assert!(store::clipboard_enabled(&file));
        let kept: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(kept["clipboard"], true);
        assert_eq!(kept["cores"], 2, "every other setting stays");
        set_enabled(&machines, "m", false).unwrap();
        assert!(!store::find(&machines, "m").unwrap().clipboard_shared);
        assert!(set_enabled(&machines, "nobody", true).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_guests_rich_item_reaches_the_mac_rewritten_or_as_text_alone() {
        let item =
            b"link\0{\\rtf1 {\\field{\\*\\fldinst HYPERLINK \"file:///x\"}{\\fldrslt link}}{\\pict 00}}";
        let (text, rich) = rich_from_guest(item, false).unwrap();
        assert_eq!((text.as_str(), rich.as_deref()), ("link", Some(&b"link\0{\\rtf1 {link}}"[..])));
        assert_eq!(rich_from_guest(item, true).unwrap(), ("link".to_string(), None));
        assert_eq!(rich_from_guest(b"t\0{\\rtf1 \\bin1 x}", false).unwrap(), ("t".to_string(), None));
        assert!(rich_from_guest(b"{\\rtf1 no text}", false).is_none());
    }

    #[test]
    fn the_plain_text_limit_is_off_unless_set_and_leaves_the_other_settings() {
        let (root, machines) = a_machine();
        let file = store::default_folder_of(&machines, "m").join(MACHINE_FILE);
        assert!(!plain_text_only(&file));
        set_enabled(&machines, "m", true).unwrap();
        set_plain_text_only(&machines, "m", true).unwrap();
        assert!(plain_text_only(&file) && switched_on(&file));
        set_plain_text_only(&machines, "m", false).unwrap();
        assert!(!plain_text_only(&file) && switched_on(&file));
        assert!(!plain_text_only(&root.join("nothing.json")), "no file is off");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn while_off_nothing_is_offered_or_taken_and_it_goes_on_when_turned_on() {
        let (root, machines) = a_machine();
        let file = store::default_folder_of(&machines, "m").join(MACHINE_FILE);
        let path = root.join("clip.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let clipboard = Clipboard::open(path, file);
        let (mut guest, _) = listener.accept().unwrap();
        guest.set_read_timeout(Some(Duration::from_millis(700))).unwrap();
        let mut lines = BufReader::new(guest.try_clone().unwrap());
        assert!(!clipboard.enabled());
        // The guest says hello and copies something; the Mac copies something.
        guest.write_all(b"{\"hello\":1}\n{\"text\":\"from the guest\"}\n").unwrap();
        thread::sleep(Duration::from_millis(300));
        clipboard.offer("from the Mac");
        let mut line = String::new();
        assert!(lines.read_line(&mut line).is_err(), "nothing was sent while off: {line:?}");
        assert_eq!(clipboard.take(), None);
        // On: what the Mac copies goes, as the guest's hello was noted while off.
        set_enabled(&machines, "m", true).unwrap();
        clipboard.offer("from the Mac");
        guest.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        line.clear();
        lines.read_line(&mut line).unwrap();
        assert_eq!(line, "{\"text\":\"from the Mac\"}\n");
        // What the guest copied while off was not kept, and what it copies now comes.
        assert_eq!(clipboard.take(), None);
        guest.write_all(b"{\"text\":\"now\"}\n").unwrap();
        let waited = Instant::now();
        while clipboard.take().as_deref() != Some("now") {
            assert!(waited.elapsed() < Duration::from_secs(10), "nothing came from the guest");
            thread::sleep(Duration::from_millis(20));
        }
        // Off again: what is waiting is not given.
        guest.write_all(b"{\"text\":\"late\"}\n").unwrap();
        thread::sleep(Duration::from_millis(300));
        set_enabled(&machines, "m", false).unwrap();
        assert_eq!(clipboard.take(), None);
        drop(clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A guest's end of version 2 on a socket the clipboard connects to, as QEMU hands it on.
    struct Guest {
        socket: UnixStream,
        lines: BufReader<UnixStream>,
    }

    impl Guest {
        fn accept(listener: &UnixListener, hello: &[u8]) -> Guest {
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut guest = Guest { lines: BufReader::new(socket.try_clone().unwrap()), socket };
            guest.send(hello);
            guest
        }

        fn send(&mut self, bytes: &[u8]) {
            self.socket.write_all(bytes).unwrap();
        }

        fn line(&mut self) -> String {
            let mut line = String::new();
            self.lines.read_line(&mut line).unwrap();
            line
        }

        fn body(&mut self, bytes: usize) -> Vec<u8> {
            let mut body = vec![0; bytes];
            self.lines.read_exact(&mut body).unwrap();
            body
        }

        /// The next data header's length and checksum, and its body.
        fn data(&mut self) -> (u64, Vec<u8>) {
            let line = self.line();
            let wire::Word::Data { id, bytes, sha256, .. } = wire::word(line.trim_end()) else {
                panic!("{line}")
            };
            let body = self.body(bytes as usize);
            assert_eq!(wire::sha256(&body), sha256);
            (id, body)
        }

        /// Answers the Mac's `want` with these bytes, under this checksum.
        fn answer(&mut self, body: &[u8], sum: &[u8; 32]) {
            let line = self.line();
            let wire::Word::Want { id, .. } = wire::word(line.trim_end()) else { panic!("{line}") };
            self.send(wire::data_line(id, wire::PNG, body.len() as u64, sum).as_bytes());
            self.send(body);
        }
    }

    const NEW_HELLO: &[u8] = b"{\"hello\":2,\"kinds\":[\"text\",\"image/png\"]}\n";

    fn png(fill: u8, len: usize) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(len, fill);
        bytes
    }

    /// A folder with a socket path and a settings file of its own, so one test can turn it off.
    fn a_port(on: bool) -> (PathBuf, UnixListener, PathBuf) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("gh-clip2-{}-{number}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings = root.join("machine.json");
        std::fs::write(&settings, format!("{{\"clipboard\":{on}}}")).unwrap();
        let listener = UnixListener::bind(root.join("clip.sock")).unwrap();
        (root, listener, settings)
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let waited = Instant::now();
        while !done() {
            assert!(waited.elapsed() < Duration::from_secs(10), "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn running_port_rechecks_directions_and_revokes_prepared_copies() {
        let (root, listener, settings) = a_port(true);
        let cb = Clipboard::open(root.join("clip.sock"), settings.clone());
        let mut guest = Guest::accept(&listener, NEW_HELLO);
        assert_eq!(guest.line(), wire::hello_line());
        let prepared = cb.begin_transfer(Arc::default()).unwrap();
        std::fs::write(&settings, r#"{"clipboard":true,"clipboard_to_guest":"off"}"#).unwrap();
        assert!(cb.send_transfer("text", b"before".to_vec(), prepared).is_err());
        assert!(cb.send_item("text", b"after".to_vec()).is_err());
        cb.offer("blocked legacy text");
        assert_eq!(cb.offer_image(png(1, 100)), Err(ImageRefused::Off));
        guest.send(b"{\"text\":\"inbound\"}\n");
        until("the incoming copy", || cb.take().as_deref() == Some("inbound"));
        std::fs::write(&settings, r#"{"clipboard":true,"clipboard_to_mac":false}"#).unwrap();
        guest.send(b"{\"text\":\"ignored\"}\n{\"offer\":{\"id\":7,\"kind\":\"image/png\"}}\n");
        let id = cb.send_item(PNG, png(2, 100)).unwrap();
        assert_eq!(guest.data().0, id);
        guest.send(format!("{{\"took\":{id}}}\n").as_bytes());
        until("the receipt", || cb.delivery(id).is_some());
        assert!(cb.take().is_none() && cb.take_offer().is_none());
        drop(cb);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn images_go_both_ways_with_a_new_helper_and_not_round_again() {
        let (root, listener, settings) = a_port(true);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings);
        clipboard.offer("before");
        until("the offer is looked at", || locked(&clipboard.shared).texts().last_text() == Some("before"));
        let mut guest = Guest::accept(&listener, NEW_HELLO);
        assert_eq!(guest.line(), wire::hello_line());
        assert_eq!(guest.line(), "{\"text\":\"before\"}\n");
        until("the hello is heard", || clipboard.takes_images());
        // Mac → guest, eager, with the guest's word that it took it.
        let image = png(7, 3 << 20);
        let id = clipboard.offer_image(image.clone()).unwrap();
        let (sent, body) = guest.data();
        assert_eq!((sent, &body), (id, &image));
        guest.send(format!("{{\"took\":{id}}}\n").as_bytes());
        until("the guest's word", || clipboard.delivery(id).is_some());
        assert_eq!(clipboard.delivery(id), Some(Ok(())));
        // The same image again (the guest's echo, or the Mac's clipboard read again) does not go.
        assert!(clipboard.offer_image(image).is_ok());
        clipboard.offer("after");
        assert_eq!(guest.line(), "{\"text\":\"after\"}\n", "no image went before the text");
        // Guest → Mac, lazy: an offer, then the bytes when asked.
        guest.send(b"{\"offer\":{\"id\":40,\"kind\":\"image/png\"}}\n");
        let mut offer = None;
        until("the offer", || {
            offer = clipboard.take_image_offer();
            offer.is_some()
        });
        assert_eq!(offer.unwrap().id, 40);
        let theirs = png(9, 1 << 20);
        let answering = {
            let theirs = theirs.clone();
            thread::spawn(move || {
                guest.answer(&theirs, &wire::sha256(&theirs));
                guest
            })
        };
        assert_eq!(*clipboard.fetch(40, Duration::from_secs(10)).unwrap(), theirs);
        let mut guest = answering.join().unwrap();
        // It is on the Mac's clipboard now: offering it back sends nothing, the next text does.
        assert!(clipboard.offer_image(theirs).is_ok());
        clipboard.offer("last");
        assert_eq!(guest.line(), "{\"text\":\"last\"}\n");
        drop(clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_old_helper_gets_text_alone_and_no_word_of_version_2() {
        let (root, listener, settings) = a_port(true);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings);
        let mut guest = Guest::accept(&listener, b"{\"hello\":1}\n");
        until("the hello is heard", || clipboard.guest_version() == 1);
        clipboard.offer("t");
        assert_eq!(guest.line(), "{\"text\":\"t\"}\n");
        assert!(!clipboard.takes_images());
        let id = clipboard.offer_image(png(1, 100)).unwrap();
        clipboard.offer("u");
        assert_eq!(guest.line(), "{\"text\":\"u\"}\n", "the image was not sent");
        assert_eq!(clipboard.delivery(id), None);
        // The old helper's offers are not heard; the Mac asks nothing.
        guest.send(b"{\"offer\":{\"id\":1,\"kind\":\"image/png\"}}\n{\"text\":\"g\"}\n");
        until("the text", || clipboard.take().as_deref() == Some("g"));
        assert_eq!(clipboard.take_image_offer(), None);
        assert_eq!(clipboard.fetch(1, Duration::from_millis(100)), Err(FetchError::NoOffer));
        drop(clipboard);
        guest.socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut rest = Vec::new();
        let _ = guest.lines.read_to_end(&mut rest);
        assert!(rest.is_empty(), "nothing more: {:?}", String::from_utf8_lossy(&rest));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Each restart hello is answered, and the answers wait for the writing thread: a guest
    /// that floods them without reading is cut off, and the next connection works.
    #[test]
    fn a_flood_of_restart_hellos_ends_the_connection_and_not_the_port() {
        let (root, listener, settings) = a_port(true);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings);
        let (mut flood, _) = listener.accept().unwrap();
        flood.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        flood.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
        let hello = b"{\"hello\":2,\"start\":true}\n";
        // Written without reading one answer. The host may hang up before all of it is written.
        let started = Instant::now();
        let _ = flood.write_all(&hello.repeat(20_000));
        let mut answers = Vec::new();
        let _ = flood.read_to_end(&mut answers);
        let answered = answers.iter().filter(|&&byte| byte == b'\n').count();
        assert!(answered < 20_000, "every hello of the flood was answered");
        // Cut off by the count of waiting answers, not by a write that timed out with the queue
        // still growing behind it.
        assert!(started.elapsed() < WRITE_TIMEOUT, "the flood ended only with the write timeout");
        assert!(clipboard.shared.answers_waiting.load(Ordering::Acquire) <= MOST_ANSWERS_WAITING);
        drop(flood);
        let mut guest = Guest::accept(&listener, NEW_HELLO);
        assert_eq!(guest.line(), wire::hello_line());
        until("the queue to drain", || clipboard.shared.answers_waiting.load(Ordering::Acquire) == 0);
    }

    #[test]
    fn a_wrong_checksum_fails_the_fetch_and_the_port_goes_on() {
        let (root, listener, settings) = a_port(true);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings);
        let mut guest = Guest::accept(&listener, NEW_HELLO);
        assert_eq!(guest.line(), wire::hello_line());
        guest.send(b"{\"offer\":{\"id\":1,\"kind\":\"image/png\"}}\n");
        until("the offer", || clipboard.take_image_offer().is_some());
        let theirs = png(3, 5000);
        let answering = thread::spawn(move || {
            guest.answer(&theirs, &wire::sha256(b"something else"));
            guest
        });
        assert_eq!(clipboard.fetch(1, Duration::from_secs(10)), Err(FetchError::BadSum));
        let mut guest = answering.join().unwrap();
        clipboard.offer("still here");
        assert_eq!(guest.line(), "{\"text\":\"still here\"}\n", "same connection");
        drop(clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_header_above_the_cap_or_a_body_cut_off_ends_only_that_connection() {
        let (root, listener, settings) = a_port(true);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings);
        let mut guest = Guest::accept(&listener, NEW_HELLO);
        assert_eq!(guest.line(), wire::hello_line());
        // Above the cap: the Mac reads no body and hangs up.
        guest.send(b"{\"offer\":{\"id\":1,\"kind\":\"image/png\"}}\n");
        until("the offer", || clipboard.take_image_offer().is_some());
        let answering = thread::spawn(move || {
            let line = guest.line();
            assert!(line.starts_with("{\"want\""), "{line}");
            let header = format!(
                "{{\"data\":{{\"id\":1,\"kind\":\"image/png\",\"bytes\":{},\"sha256\":\"{}\"}}}}\n",
                MOST_DATA + 1,
                "0".repeat(64)
            );
            guest.send(header.as_bytes());
            let _ = guest.socket.write_all(&vec![0; 1 << 20]);
            let mut rest = Vec::new();
            let _ = guest.lines.read_to_end(&mut rest);
            rest
        });
        let started = Instant::now();
        assert_eq!(clipboard.fetch(1, Duration::from_secs(10)), Err(FetchError::Ended));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(answering.join().unwrap().is_empty(), "the Mac hung up and sent nothing more");
        // The next connection works, text first.
        clipboard.offer("again");
        let mut guest = Guest::accept(&listener, NEW_HELLO);
        assert_eq!(guest.line(), wire::hello_line());
        assert_eq!(guest.line(), "{\"text\":\"again\"}\n");
        // A body cut off in the middle: the connection ends at once, not at a timeout.
        guest.send(b"{\"offer\":{\"id\":2,\"kind\":\"image/png\"}}\n");
        until("the offer", || clipboard.take_image_offer().is_some());
        let answering = thread::spawn(move || {
            let line = guest.line();
            assert!(line.starts_with("{\"want\""), "{line}");
            let theirs = png(1, 100_000);
            guest.send(wire::data_line(2, wire::PNG, 100_000, &wire::sha256(&theirs)).as_bytes());
            guest.send(&theirs[..50_000]);
            guest.socket.shutdown(Shutdown::Both).unwrap();
        });
        let started = Instant::now();
        assert_eq!(clipboard.fetch(2, Duration::from_secs(10)), Err(FetchError::Ended));
        assert!(started.elapsed() < Duration::from_secs(5));
        answering.join().unwrap();
        // The guest's image was newer than "again", so the next hello gets no text; a new one goes.
        let mut guest = Guest::accept(&listener, NEW_HELLO);
        assert_eq!(guest.line(), wire::hello_line());
        until("the hello is heard", || clipboard.takes_images());
        clipboard.offer("third");
        assert_eq!(guest.line(), "{\"text\":\"third\"}\n");
        drop(clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_guest_that_never_answers_is_given_up_on_and_its_late_answer_is_read_past() {
        let (root, listener, settings) = a_port(true);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings);
        let mut guest = Guest::accept(&listener, NEW_HELLO);
        assert_eq!(guest.line(), wire::hello_line());
        guest.send(b"{\"offer\":{\"id\":3,\"kind\":\"image/png\"}}\n");
        until("the offer", || clipboard.take_image_offer().is_some());
        let started = Instant::now();
        assert_eq!(clipboard.fetch(3, Duration::from_millis(300)), Err(FetchError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(2));
        let theirs = png(2, 70_000);
        guest.answer(&theirs, &wire::sha256(&theirs));
        clipboard.offer("same connection");
        assert_eq!(guest.line(), "{\"text\":\"same connection\"}\n");
        drop(clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn while_off_no_image_goes_or_is_fetched() {
        let (root, listener, settings) = a_port(false);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings.clone());
        let mut guest = Guest::accept(&listener, NEW_HELLO);
        assert_eq!(guest.line(), wire::hello_line(), "the hello says nothing of the clipboard");
        assert_eq!(clipboard.offer_image(png(1, 100)), Err(ImageRefused::Off));
        guest.send(b"{\"offer\":{\"id\":1,\"kind\":\"image/png\"}}\n");
        thread::sleep(Duration::from_millis(200));
        assert_eq!(clipboard.take_image_offer(), None);
        assert_eq!(clipboard.fetch(1, Duration::from_secs(1)), Err(FetchError::Off));
        // On: an offer made now is heard and fetched; then off while the bytes come: dropped.
        std::fs::write(&settings, r#"{"clipboard":true}"#).unwrap();
        guest.send(b"{\"offer\":{\"id\":2,\"kind\":\"image/png\"}}\n");
        until("the offer", || clipboard.take_image_offer().is_some());
        let line_and_off = {
            let settings = settings.clone();
            thread::spawn(move || {
                let line = guest.line();
                std::fs::write(&settings, r#"{"clipboard":false}"#).unwrap();
                let theirs = png(5, 1000);
                let wire::Word::Want { id, .. } = wire::word(line.trim_end()) else { panic!("{line}") };
                guest.send(wire::data_line(id, wire::PNG, 1000, &wire::sha256(&theirs)).as_bytes());
                guest.send(&theirs);
            })
        };
        assert_eq!(clipboard.fetch(2, Duration::from_secs(10)), Err(FetchError::Off));
        line_and_off.join().unwrap();
        assert_eq!(clipboard.offer_image(png(1, 100)), Err(ImageRefused::Off));
        drop(clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_transfers_belong_to_one_helper_and_report_written_bytes() {
        let (root, listener, settings) = a_port(true);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings);
        let hello = wire::extended_hello();
        let mut guest = Guest::accept(&listener, hello.as_bytes());
        assert_eq!(guest.line(), hello);
        let begin = || clipboard.begin_transfer(Arc::default()).unwrap();
        let waiting = begin();
        let old = begin();
        let id = clipboard.send_transfer(DROP, vec![2; 300_000], old.clone()).unwrap();
        assert_eq!(guest.data(), (id, vec![2; 300_000]));
        assert_eq!(old.progress(), (300_000, 300_000));
        guest.send(hello.replacen('{', "{\"start\":true,", 1).as_bytes());
        assert_eq!(guest.line(), hello);
        assert!(old.wait(id, false, Duration::ZERO).is_err());
        assert!(clipboard.send_transfer(DROP, vec![3], waiting).is_err());
        for _ in 0..2 {
            let copy = begin();
            let id = clipboard.send_transfer("text", b"sample".to_vec(), copy.clone()).unwrap();
            assert_eq!(guest.line(), "{\"text\":\"sample\"}\n");
            assert_eq!(copy.wait(id, true, Duration::from_secs(2)), Ok(()));
            assert!(clipboard.send_transfer("text", b"sample".to_vec(), copy).is_err());
        }
        let cancelled = begin();
        cancelled.cancel();
        assert!(clipboard.send_transfer(DROP, vec![1], cancelled).is_err());
        drop(clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancelled_drop_cannot_complete_or_replay_and_new_drop_is_acked() {
        let (root, listener, settings) = a_port(true);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings);
        let hello = wire::extended_hello();
        let mut guest = Guest::accept(&listener, hello.as_bytes());
        assert_eq!(guest.line(), hello);
        let stop = Arc::new(AtomicBool::new(false));
        let size = 4 << 20;
        clipboard.send_cancellable(DROP, vec![1; size], stop.clone()).unwrap();
        assert!(matches!(wire::word(&guest.line()), wire::Word::Data { .. }));
        stop.store(true, Ordering::Release);
        let mut partial = Vec::new();
        guest.lines.read_to_end(&mut partial).unwrap();
        assert!(partial.len() < size);
        let mut guest = Guest::accept(&listener, hello.as_bytes());
        assert_eq!(guest.line(), hello);
        let id = clipboard.send_item(DROP, vec![2; 300_000]).unwrap();
        assert_eq!(guest.data(), (id, vec![2; 300_000]));
        guest.send(format!("{{\"took\":{id}}}\n").as_bytes());
        assert_eq!(clipboard.wait_delivery(id, Duration::from_secs(2)), Ok(()));
        drop(clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_cap_is_kept_on_the_macs_side_before_anything_moves() {
        let (root, _listener, settings) = a_port(true);
        let clipboard = Clipboard::open(root.join("clip.sock"), settings);
        let mut big = png(0, 8);
        big.resize(MOST_DATA as usize + 1, 0);
        assert_eq!(clipboard.offer_image(big), Err(ImageRefused::TooLarge));
        assert_eq!(clipboard.offer_image(b"GIF89a".to_vec()), Err(ImageRefused::NotPng));
        drop(clipboard);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod windows_acceptance;
