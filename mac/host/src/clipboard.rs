// SPDX-License-Identifier: GPL-2.0-or-later
//! Text shared between the Mac's clipboard and a Linux machine's, while its screen is open.
//!
//! The machine has a port of its own for it (`PORT_NAME`, a `virtserialport`), which QEMU gives
//! the Mac as a socket in the machine's run folder. A helper in the guest's desktop holds the
//! other end. Each way a line is one JSON object: `{"text":"..."}` is what was just copied, and
//! the guest says `{"hello":1}` when it starts listening, which it also does each time this end
//! connects. Nothing is sent to a guest that has not said hello: with no helper there QEMU would
//! keep it for whoever opens the port next.
//!
//! As with input, a thread of its own connects and writes, so the window never waits on QEMU or
//! on the guest. The window says what the Mac's clipboard holds (`offer`) and asks what the guest
//! copied (`take`); which text both ends already have is kept here, so nothing goes round twice.

use crate::link::connect_long;
use guesthouse_basics::capped_line::read_capped_line;
use serde_json::{Value, json};
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// The port's name in the guest, where it is `/dev/virtio-ports/NAME`.
pub const PORT_NAME: &str = "com.ruxn.guesthouse.clipboard";
/// The most text the clipboard passes either way, as on the other hosts.
pub const MOST_CLIPBOARD_TEXT: usize = 1 << 20;
/// The longest line read from the guest: JSON writes some characters as six.
const MOST_LINE: usize = 6 * MOST_CLIPBOARD_TEXT + 64;
/// How long to wait between tries to reach QEMU.
const RETRY: Duration = Duration::from_secs(1);
/// How long a text may take to write before the socket is given up on.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether `text` is something the clipboard passes: some text, and not too much of it.
fn passes(text: &str) -> bool {
    !text.is_empty() && text.len() <= MOST_CLIPBOARD_TEXT
}

fn text_line(text: &str) -> String {
    format!("{}\n", json!({ "text": text }))
}

/// What the two ends hold.
#[derive(Default)]
struct Texts {
    /// The text both ends have, or will once the guest listens.
    last: Option<String>,
    /// What the guest copied and the Mac has not taken yet.
    for_mac: Option<String>,
    /// Whether the guest's helper said hello on this connection.
    listening: bool,
}

impl Texts {
    /// The Mac's clipboard holds `text`. Returns the line to send now, if any.
    fn offered(&mut self, text: &str) -> Option<String> {
        if !passes(text) || self.last.as_deref() == Some(text) {
            return None;
        }
        self.last = Some(text.to_string());
        // What the guest copied before is older than this.
        self.for_mac = None;
        self.listening.then(|| text_line(text))
    }

    /// A line came from the guest. Returns the line to answer with, if any.
    fn arrived(&mut self, line: &str) -> Option<String> {
        let message: Value = serde_json::from_str(line).ok()?;
        if message.get("hello").is_some() {
            self.listening = true;
            return self.last.as_deref().map(text_line);
        }
        let text = message.get("text")?.as_str()?;
        if passes(text) && !text.contains('\0') && self.last.as_deref() != Some(text) {
            self.last = Some(text.to_string());
            self.for_mac = Some(text.to_string());
        }
        None
    }

    fn hung_up(&mut self) {
        self.listening = false;
    }
}

enum Message {
    /// The Mac's clipboard holds this.
    Offer(String),
    /// A line to write, from the thread that reads connection number `.0`.
    Answer(u64, String),
    /// Connection number `.0` ended.
    Gone(u64),
    Close,
}

/// The window's end. Dropping it closes the socket.
pub struct Clipboard {
    sender: Sender<Message>,
    texts: Arc<Mutex<Texts>>,
}

fn locked(texts: &Mutex<Texts>) -> MutexGuard<'_, Texts> {
    texts.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Clipboard {
    /// `path` need not exist yet: it is tried every second.
    pub fn open(path: PathBuf) -> Clipboard {
        let (sender, receiver) = mpsc::channel();
        let texts: Arc<Mutex<Texts>> = Arc::default();
        let (on_thread, to_self) = (texts.clone(), sender.clone());
        thread::Builder::new()
            .name("guesthouse-clipboard".into())
            .spawn(move || run(&path, &receiver, &to_self, &on_thread))
            .expect("a thread for the clipboard socket");
        Clipboard { sender, texts }
    }

    /// The Mac's clipboard holds `text`. It goes to the guest unless both ends have it already.
    pub fn offer(&self, text: &str) {
        if passes(text) {
            let _ = self.sender.send(Message::Offer(text.to_string()));
        }
    }

    /// What the guest copied since the last call, if anything.
    pub fn take(&self) -> Option<String> {
        locked(&self.texts).for_mac.take()
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let _ = self.sender.send(Message::Close);
    }
}

fn run(path: &Path, receiver: &Receiver<Message>, to_self: &Sender<Message>, texts: &Arc<Mutex<Texts>>) {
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
                    if read_on_a_thread(&stream, number, to_self, texts).is_ok() {
                        socket = Some(stream);
                    }
                }
                Err(_) => next_try = Instant::now() + RETRY,
            }
        }
        let line = match receiver.recv_timeout(RETRY) {
            Ok(Message::Offer(text)) => locked(texts).offered(&text),
            Ok(Message::Answer(from, line)) if from == number => Some(line),
            Ok(Message::Gone(from)) if from == number => {
                hang_up(&mut socket, texts);
                next_try = Instant::now() + RETRY;
                None
            }
            Ok(Message::Answer(..) | Message::Gone(_)) | Err(RecvTimeoutError::Timeout) => None,
            Ok(Message::Close) | Err(RecvTimeoutError::Disconnected) => {
                hang_up(&mut socket, texts);
                return;
            }
        };
        if let (Some(stream), Some(line)) = (socket.as_mut(), line)
            && stream.write_all(line.as_bytes()).is_err()
        {
            // Part of a line may be on its way; the guest drops a line it cannot read.
            hang_up(&mut socket, texts);
            next_try = Instant::now() + RETRY;
        }
    }
}

fn connect(path: &Path) -> std::io::Result<UnixStream> {
    let stream = connect_long(path)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    Ok(stream)
}

/// Closes the socket both ways, which also ends the thread that reads it.
fn hang_up(socket: &mut Option<UnixStream>, texts: &Mutex<Texts>) {
    if let Some(socket) = socket.take() {
        let _ = socket.shutdown(Shutdown::Both);
    }
    locked(texts).hung_up();
}

/// Reads the guest's lines until the connection ends, and says so then.
fn read_on_a_thread(
    stream: &UnixStream,
    number: u64,
    to_writer: &Sender<Message>,
    texts: &Arc<Mutex<Texts>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let (to_writer, texts) = (to_writer.clone(), texts.clone());
    thread::Builder::new().name("guesthouse-clipboard-read".into()).spawn(move || {
        // A line too long or not UTF-8 ends the connection, and the next one starts clean.
        while let Ok(Some(line)) = read_capped_line(&mut reader, MOST_LINE) {
            if let Some(answer) = locked(&texts).arrived(&line) {
                let _ = to_writer.send(Message::Answer(number, answer));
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

    #[test]
    fn a_text_goes_once_and_only_to_a_guest_that_listens() {
        let mut texts = Texts::default();
        assert_eq!(texts.offered("one"), None, "nobody said hello yet");
        assert_eq!(texts.arrived(r#"{"hello":1}"#).as_deref(), Some("{\"text\":\"one\"}\n"));
        assert_eq!(texts.offered("one"), None, "both ends have it");
        assert_eq!(
            texts.offered("two\n\"quoted\"").as_deref(),
            Some("{\"text\":\"two\\n\\\"quoted\\\"\"}\n")
        );
        assert_eq!(texts.offered(""), None);
        assert_eq!(texts.offered(&"x".repeat(MOST_CLIPBOARD_TEXT + 1)), None);
        texts.hung_up();
        assert_eq!(texts.offered("three"), None);
        assert_eq!(texts.arrived(r#"{"hello":1}"#).as_deref(), Some("{\"text\":\"three\"}\n"));
    }

    #[test]
    fn what_the_guest_copied_is_taken_once_and_its_echo_of_ours_is_not() {
        let mut texts = Texts::default();
        assert_eq!(texts.arrived(r#"{"hello":1}"#), None, "nothing to give it yet");
        assert_eq!(texts.offered("ours").as_deref(), Some("{\"text\":\"ours\"}\n"));
        assert_eq!(texts.arrived(r#"{"text":"ours"}"#), None);
        assert_eq!(texts.for_mac, None, "the guest's helper saw what it had just set");
        assert_eq!(texts.arrived(r#"{"text":"theirs"}"#), None);
        assert_eq!(texts.for_mac.take().as_deref(), Some("theirs"));
        assert_eq!(texts.offered("theirs"), None, "the Mac's clipboard now holds what the guest gave");
        for line in
            ["", "not json", r#"{"text":5}"#, r#"{"text":""}"#, r#"{"text":"a\u0000b"}"#, r#"["text"]"#]
        {
            assert_eq!(texts.arrived(line), None, "{line}");
            assert_eq!(texts.for_mac, None, "{line}");
        }
        assert_eq!(texts.arrived(r#"{"text":"theirs again"}"#), None);
        assert_eq!(texts.offered("ours again").as_deref(), Some("{\"text\":\"ours again\"}\n"));
        assert_eq!(texts.for_mac, None, "what the Mac copied since is newer");
    }

    /// The guest's end, as QEMU hands it on: a socket that is listened on before or after.
    #[test]
    fn the_socket_is_found_when_it_comes_and_again_after_it_went() {
        let path = std::env::temp_dir().join(format!("guesthouse-clip-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let clipboard = Clipboard::open(path.clone());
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
}
