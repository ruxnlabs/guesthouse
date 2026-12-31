//! The agent's connections. Whoever reaches the port may be another than the host, so everything until
//! the token is known has a limit: the time for a line, its length, and how many callers may be waiting
//! to send one. Each is read on a thread of its own, so a silent one holds up nobody.

use super::Token;
use super::sealed::{self, SealedRequest};
use super::turn::Way;
use guesthouse_agent_link_core::{MAX_HEAD_BYTES, PREFIX as SEALED_PREFIX, Sealer, same};
use guesthouse_basics::text::base64_decode;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How long a caller has for its whole line, from the connection on.
pub const LINE_TIME: Duration = Duration::from_secs(10);
/// The longest line. The host's longest has this whole program in it, twice in Base64.
const LONGEST_LINE: usize = 64 << 20;
/// How many callers may be waiting to send their line. One more takes the place of the first.
pub const MOST_WAITING: usize = 16;
/// How long a caller has to take its answer. The host's own waits are shorter for all but a few.
pub(super) const ANSWER_TIME: Duration = Duration::from_secs(60);
/// How long a caller has to close after its answer.
pub(super) const CLOSE_TIME: Duration = Duration::from_secs(2);
const PIECE: usize = 64 << 10;
/// What stands in a script's place for a connection that goes on with frames of `guesthouse-guest-exec`,
/// and the answer to it. No script is so: an agent that doesn't know the word closes the connection, as
/// Base64 has a length that four divides.
const FRAMES: &[u8] = b"frames1";
const FRAMES_ANSWER: &[u8] = b"OK frames1\n";
/// A listener that fails this often in a row, with a pause after each, is given up.
const MOST_FAILURES: u32 = 100;
const FAILURE_PAUSE: Duration = Duration::from_millis(100);
/// How often the loop looks around when no request comes, and how often once the agent is to end.
const IDLE_LOOK: Duration = Duration::from_secs(1);
const ENDING_LOOK: Duration = Duration::from_millis(100);

/// Who is at the door, for all threads.
#[derive(Default)]
struct Callers {
    /// Those whose line hasn't come yet, the first of them first, each with a number of its own.
    waiting: VecDeque<(u64, Arc<TcpStream>)>,
    next_number: u64,
    /// How many requests came whole and aren't answered to the end.
    requests: usize,
    /// Nobody is let in for now.
    is_held: bool,
    is_closed: bool,
}

#[derive(Default)]
struct SharedInner {
    callers: Mutex<Callers>,
    /// Monotonic latch set immediately by [`Latch::close`] and [`Door::close_if_idle`] so
    /// shutdown and connection checks never block on `callers`.
    closed: AtomicBool,
}

#[derive(Clone, Default)]
struct Shared(Arc<SharedInner>);

impl Shared {
    fn callers(&self) -> MutexGuard<'_, Callers> {
        self.0.callers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::SeqCst)
    }

    fn close(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
    }

    /// A place among the waiting, if need be that of the one who waits longest.
    fn place(&self, stream: &Arc<TcpStream>) -> Option<Place> {
        let mut callers = self.callers();
        if self.is_closed() || callers.is_closed || callers.is_held {
            return None;
        }
        if callers.waiting.len() >= MOST_WAITING
            && let Some((_, first)) = callers.waiting.pop_front()
        {
            // Its thread's read ends with this.
            close(&first);
        }
        let number = callers.next_number;
        callers.next_number += 1;
        callers.waiting.push_back((number, Arc::clone(stream)));
        Some(Place { shared: self.clone(), number })
    }
}

/// A caller's place among the waiting, for as long as this lives.
pub(super) struct Place {
    shared: Shared,
    number: u64,
}

impl Place {
    /// Goes from waiting to asking in one step, so there is no moment in which the agent seems to have
    /// nothing to do. `None` for a caller whose place was taken, whose connection is closed, and for one that
    /// comes too late.
    pub(super) fn into_counted(self) -> Option<Counted> {
        let mut callers = self.shared.callers();
        if self.shared.is_closed() || callers.is_closed {
            return None;
        }
        let at = callers.waiting.iter().position(|(number, _)| *number == self.number)?;
        callers.waiting.remove(at);
        callers.requests += 1;
        Some(Counted(self.shared.clone()))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.shared.callers().waiting.retain(|(number, _)| *number != self.number);
    }
}

/// Closes the door from another thread, for an agent that ends whoever is there.
pub struct Latch(Shared);

impl Latch {
    /// Nobody is let in from now on, and whoever is in with a connection of frames begins nothing new there.
    pub fn close(&self) {
        self.0.close();
    }
}

/// Counts as a request for as long as this lives.
pub(super) struct Counted(Shared);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.callers().requests -= 1;
    }
}

/// Either a legacy single-line request or a sealed `gh-agent-2` request.
enum RequestKind {
    Legacy(Line),
    Sealed { token: String, script: String, answer: Sealer },
}

/// A request whose line has come. It is run even when its caller has gone since: the host starts long
/// work so, and doesn't wait for its end.
struct Request {
    kind: RequestKind,
    stream: Arc<TcpStream>,
    counted: Counted,
}

/// Messages delivered from connection listeners to [`Door::serve`].
enum Event {
    Request(Request),
    /// The primary TCP listener stopped accepting; `serve` exits even if other entries stay alive.
    TcpEnded,
}

/// Ensures [`Event::TcpEnded`] is sent whenever the TCP listener thread exits.
struct TcpEndGuard(Sender<Event>);

impl Drop for TcpEndGuard {
    fn drop(&mut self) {
        let _ = self.0.send(Event::TcpEnded);
    }
}

impl Request {
    /// The script, if it is one. A token that was right as the line came can be the old one by the time
    /// the request has its turn.
    fn script(&mut self, token: &Token) -> Option<String> {
        match &mut self.kind {
            RequestKind::Legacy(line) => {
                if !line.is_in_force(token) {
                    return None;
                }
                let packed = std::str::from_utf8(&line.script).ok()?;
                let packed = packed.strip_suffix('\r').unwrap_or(packed);
                let bytes = packed.len().is_multiple_of(4).then(|| base64_decode(packed))??;
                Some(String::from_utf8_lossy(&bytes).into_owned())
            }
            RequestKind::Sealed { token: snapshot, script, .. } => {
                same(snapshot.as_bytes(), token.now().as_bytes()).then(|| std::mem::take(script))
            }
        }
    }

    /// Sends the answer on a thread of its own, so a caller that takes it slowly doesn't hold up the next
    /// script. For a legacy request, nothing to send is a close; for a sealed one, an empty answer is
    /// `said 0` and a missing one is `failed 0`.
    fn answer(self, said: Option<String>) {
        let Self { kind, stream, counted } = self;
        match kind {
            RequestKind::Legacy(_) => {
                let Some(said) = said.filter(|said| !said.is_empty()) else {
                    close(&stream);
                    return;
                };
                // Without a thread the caller gets no answer, and the closure dropped closes the connection.
                let _ = thread::Builder::new().spawn(move || {
                    let _counted = counted;
                    // It fails for a caller that has gone or has had enough, as the host has after 4 MiB.
                    let _ = send(&stream, said.as_bytes());
                    close(&stream);
                });
            }
            RequestKind::Sealed { answer, .. } => {
                let _ = thread::Builder::new().spawn(move || {
                    let _counted = counted;
                    let _ = sealed::send_answer(&stream, answer, said.as_deref());
                    close(&stream);
                });
            }
        }
    }
}

/// Sends the whole answer and its end, and waits for the caller to close: closing with something of the
/// caller's unread can throw away what is still on its way to it.
fn send(stream: &TcpStream, said: &[u8]) -> io::Result<()> {
    let mut out = Timed { stream, until: Instant::now() + ANSWER_TIME };
    for piece in said.chunks(PIECE) {
        out.write_all(piece)?;
    }
    stream.shutdown(Shutdown::Write)?;
    let mut rest = Timed { stream, until: Instant::now() + CLOSE_TIME };
    let mut piece = [0; 1024];
    while rest.read(&mut piece)? > 0 {}
    Ok(())
}

/// Ends the connection itself and not only our handle of it, which a program that a script started may
/// have a copy of.
fn close(stream: &TcpStream) {
    let _ = stream.shutdown(Shutdown::Both);
}

/// A connection whose reads and writes all end by one time, however little comes at once.
pub(super) struct Timed<'a> {
    pub(super) stream: &'a TcpStream,
    pub(super) until: Instant,
}

impl Timed<'_> {
    /// The time left, which a socket's timeout can take: none left is an error here, as a timeout of
    /// zero is one of another kind.
    fn left(&self) -> io::Result<Duration> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() { Err(ErrorKind::TimedOut.into()) } else { Ok(left) }
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.left()?))?;
        let mut stream = self.stream;
        stream.read(buf)
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.left()?))?;
        let mut stream = self.stream;
        stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A line with the right token.
#[derive(Debug, PartialEq, Eq)]
pub struct Line {
    pub token: String,
    /// What came after the token and its space, up to the line end.
    pub script: Vec<u8>,
}

impl Line {
    /// Whether the caller wants to go on with frames, and has no script.
    pub fn asks_for_frames(&self) -> bool {
        self.script.strip_suffix(b"\r").unwrap_or(&self.script) == FRAMES
    }

    /// Whether its token is the one in force now. One that was right as the line came can be the old one
    /// by the time it counts.
    fn is_in_force(&self, token: &Token) -> bool {
        same(self.token.as_bytes(), token.now().as_bytes())
    }
}

/// Reads one legacy line and gives it if its token is right. Of a line with another nothing is
/// kept, so nobody fills the memory without the token.
#[cfg(test)]
pub fn read_line(stream: &mut impl Read, token: &Token) -> Option<Line> {
    match read_first(stream, token, Accepted::Any) {
        Some(First::Legacy(line)) => Some(line),
        _ => None,
    }
}

/// What the first line of a connection turned out to be.
pub(super) enum First {
    Legacy(Line),
    /// A `gh-agent-2 ` opening line, including its trailing `\n`, with no bytes received after it.
    Sealed(Vec<u8>),
}

/// Which request formats an entry of [`Door`] accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Accepted {
    /// Both `gh-agent-2` and the legacy single-line format (TCP listener).
    Any,
    /// Only `gh-agent-2`; any other opening line is rejected immediately (Hyper-V socket).
    SealedOnly,
}

/// Reads the opening line, checking for the `gh-agent-2 ` prefix first. On the sealed path, any
/// byte received after the line end or any line past `MAX_HEAD_BYTES` is rejected. On the legacy
/// path (only allowed under [`Accepted::Any`]), nothing is kept for a wrong token while still
/// reading to the line end.
pub(super) fn read_first(stream: &mut impl Read, token: &Token, accepted: Accepted) -> Option<First> {
    enum Mode {
        Unknown,
        Sealed,
        Legacy { wanted: Option<String>, is_right: Option<bool> },
    }
    let prefix = SEALED_PREFIX.as_bytes();
    let mut mode = Mode::Unknown;
    let mut kept = Vec::new();
    let mut length = 0usize;
    let mut piece = vec![0; PIECE];
    loop {
        let read = match stream.read(&mut piece) {
            Ok(0) => return None,
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let end = piece[..read].iter().position(|&byte| byte == b'\n');
        let part = &piece[..end.unwrap_or(read)];
        length += part.len();
        if length > LONGEST_LINE {
            return None;
        }
        if matches!(mode, Mode::Unknown) {
            let need = prefix.len() - kept.len();
            if part.len() >= need {
                if part[..need] == prefix[kept.len()..] {
                    mode = Mode::Sealed;
                } else if accepted == Accepted::SealedOnly {
                    return None;
                } else {
                    mode = Mode::Legacy { wanted: None, is_right: None };
                }
            } else if part == &prefix[kept.len()..kept.len() + part.len()] && end.is_none() {
                kept.extend_from_slice(part);
                continue;
            } else if accepted == Accepted::SealedOnly {
                return None;
            } else {
                mode = Mode::Legacy { wanted: None, is_right: None };
            }
        }
        match &mut mode {
            Mode::Unknown => unreachable!(),
            Mode::Sealed => {
                if end.is_some_and(|at| at + 1 < read) {
                    return None;
                }
                let total = kept.len() + part.len() + usize::from(end.is_some());
                if total > MAX_HEAD_BYTES {
                    return None;
                }
                kept.extend_from_slice(part);
                if end.is_some() {
                    kept.push(b'\n');
                    return Some(First::Sealed(kept));
                }
                if kept.len() >= MAX_HEAD_BYTES {
                    return None;
                }
            }
            Mode::Legacy { wanted, is_right } => {
                let token = wanted.get_or_insert_with(|| token.now());
                if *is_right != Some(false) {
                    kept.extend_from_slice(part);
                }
                if is_right.is_none() && (kept.len() > token.len() || end.is_some()) {
                    *is_right = Some(has_token(&kept, token));
                    kept = kept.split_off(kept.len().min(token.len() + 1));
                    if *is_right == Some(false) {
                        kept = Vec::new();
                    }
                }
                if end.is_some() {
                    return (*is_right == Some(true))
                        .then(|| First::Legacy(Line { token: token.clone(), script: kept }));
                }
            }
        }
    }
}

/// Whether a line starts with the token and a space. No line has an empty token.
pub fn has_token(line: &[u8], token: &str) -> bool {
    let Some((given, rest)) = line.split_at_checked(token.len()) else { return false };
    let is_token = same(given, token.as_bytes());
    is_token && !token.is_empty() && rest.first() == Some(&b' ')
}

/// How the serving came to its end.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// Another agent is to take its place.
    Changed,
    /// The port takes no more callers.
    NoListener,
}

/// A second entry into [`Door`] that accepts only sealed `gh-agent-2` connections.
pub(super) struct SealedEntry {
    shared: Shared,
    token: Arc<Token>,
    give: Sender<Event>,
    line_time: Duration,
    nonce: fn() -> Option<String>,
}

impl SealedEntry {
    /// Hands an accepted connection into the door's shared caller pool under [`Accepted::SealedOnly`].
    pub(super) fn accept(&self, stream: TcpStream) {
        let_in(
            stream,
            &self.shared,
            &self.token,
            &self.give,
            self.line_time,
            self.nonce,
            Accepted::SealedOnly,
        );
    }

    /// Whether the door has closed for shutdown.
    pub(super) fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }
}

/// The agent's port, open.
pub struct Door {
    shared: Shared,
    events: Receiver<Event>,
    give: Sender<Event>,
    token: Arc<Token>,
    line_time: Duration,
    nonce: fn() -> Option<String>,
}

impl Door {
    /// Takes callers from now on. Only `host` is answered, whatever the firewall lets through.
    pub fn open(
        listener: TcpListener,
        host: IpAddr,
        token: Token,
        line_time: Duration,
        nonce: fn() -> Option<String>,
    ) -> io::Result<Self> {
        let (shared, token) = (Shared::default(), Arc::new(token));
        let (give, events) = channel();
        let door = Self {
            shared: shared.clone(),
            events,
            give: give.clone(),
            token: Arc::clone(&token),
            line_time,
            nonce,
        };
        thread::Builder::new().spawn(move || {
            let _ended = TcpEndGuard(give.clone());
            let mut failures = 0;
            while failures < MOST_FAILURES {
                match listener.accept() {
                    Ok((stream, caller)) => {
                        failures = 0;
                        if caller.ip().to_canonical() == host {
                            let_in(stream, &shared, &token, &give, line_time, nonce, Accepted::Any);
                        } else {
                            close(&stream);
                        }
                    }
                    Err(_) => {
                        failures += 1;
                        thread::sleep(FAILURE_PAUSE);
                    }
                }
            }
        })?;
        Ok(door)
    }

    /// Returns a second entry into this door that accepts only sealed `gh-agent-2` requests.
    pub(super) fn sealed_entry(&self) -> SealedEntry {
        SealedEntry {
            shared: self.shared.clone(),
            token: Arc::clone(&self.token),
            give: self.give.clone(),
            line_time: self.line_time,
            nonce: self.nonce,
        }
    }

    /// Runs the scripts, one at a time in the order their lines came, until the agent is to go and nobody is at
    /// the door, or the port is gone. `run` gives what a script wrote, or `None` when its PowerShell ended with
    /// it. `way` is asked after each script and at least once a second, also while one runs: what comes in
    /// another way has to hear of a hand-over then too. `ends_the_rest` is asked last, once nobody is at the
    /// door: whether nothing runs that came in another way, after which nothing may come in there any more.
    pub fn serve(
        &self,
        mut run: impl FnMut(&str) -> Option<String> + Send,
        mut way: impl FnMut() -> Way,
        mut ends_the_rest: impl FnMut() -> bool,
    ) -> End {
        let mut look = || {
            let way = way();
            self.shared.callers().is_held = way == Way::Now;
            way
        };
        let mut wait = IDLE_LOOK;
        loop {
            match self.events.recv_timeout(wait) {
                Ok(Event::Request(mut request)) => {
                    let script = request.script(&self.token);
                    let said = script.and_then(|script| run_beside(&mut run, &script, &mut look));
                    request.answer(said);
                }
                Ok(Event::TcpEnded) | Err(RecvTimeoutError::Disconnected) => return End::NoListener,
                Err(RecvTimeoutError::Timeout) => {}
            }
            let way = look();
            wait = IDLE_LOOK;
            if way != Way::Stay {
                if self.close_if_idle(&mut ends_the_rest) {
                    return End::Changed;
                }
                wait = ENDING_LOOK;
            }
        }
    }

    /// Takes nobody in any more, if nobody waits and no request is under way, here or anywhere else.
    fn close_if_idle(&self, ends_the_rest: &mut impl FnMut() -> bool) -> bool {
        let mut callers = self.shared.callers();
        let is_idle = callers.waiting.is_empty() && callers.requests == 0 && ends_the_rest();
        if is_idle {
            callers.is_closed = true;
            self.shared.close();
        }
        is_idle
    }

    pub fn latch(&self) -> Latch {
        Latch(self.shared.clone())
    }
}

/// Runs a script on a thread of its own, and looks around once a second until it is over.
fn run_beside(
    run: &mut (impl FnMut(&str) -> Option<String> + Send),
    script: &str,
    look: &mut impl FnMut() -> Way,
) -> Option<String> {
    thread::scope(|scope| {
        let (give, said) = channel();
        let running = thread::Builder::new().name("agent script".to_owned());
        // Without a thread nothing was run, and the caller gets no answer.
        let running = running.spawn_scoped(scope, move || give.send(run(script))).ok()?;
        loop {
            match said.recv_timeout(IDLE_LOOK) {
                Ok(said) => return said,
                Err(RecvTimeoutError::Timeout) => _ = look(),
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        // It ended without a word, so it panicked. That ends the agent, and the service starts another.
        running.join().map_or_else(|why| resume_unwind(why), |_| None)
    })
}

/// Makes a connection one of frames, on the caller's own thread and beside the scripts, which it neither
/// waits for nor holds up. It counts as a request to its end, so the agent doesn't give way to another
/// while a command of the host's runs.
///
/// The host sends nothing after its line until it has the answer, so no frame is lost with the line.
fn go_on_with_frames(stream: TcpStream, line: &Line, token: &Token, counted: Counted) {
    let door = counted.0.clone();
    let _counted = counted;
    let mut answer = Timed { stream: &stream, until: Instant::now() + LINE_TIME };
    if !line.is_in_force(token) || answer.write_all(FRAMES_ANSWER).is_err() {
        close(&stream);
        return;
    }
    // The times were the line's and the answer's. A command may be silent for as long as it likes, and
    // what it says in small pieces is not to wait for more.
    let is_untimed = stream.set_read_timeout(None).and_then(|()| stream.set_write_timeout(None));
    if is_untimed.and_then(|()| stream.set_nodelay(true)).is_err() {
        close(&stream);
        return;
    }
    crate::exec::serve_stream(stream, move || door.is_closed());
}

/// Reads a caller's request on a thread of its own and hands it on, or serves it there if it is one
/// for frames.
fn let_in(
    stream: TcpStream,
    shared: &Shared,
    token: &Arc<Token>,
    give: &Sender<Event>,
    line_time: Duration,
    nonce: fn() -> Option<String>,
    accepted: Accepted,
) {
    let until = Instant::now() + line_time;
    let stream = Arc::new(stream);
    #[cfg(windows)]
    super::windows::keep_from_children(&stream);
    let _ = stream.set_nodelay(true);
    let Some(place) = shared.place(&stream) else {
        close(&stream);
        return;
    };
    let (token, give) = (Arc::clone(token), give.clone());
    // Without a thread the closure is dropped, and the connection and the place with it.
    let _ = thread::Builder::new().spawn(move || {
        let ready = {
            let mut timed = Timed { stream: &stream, until };
            match read_first(&mut timed, &token, accepted) {
                Some(First::Legacy(line)) if line.asks_for_frames() => {
                    if let Some(counted) = place.into_counted() {
                        drop(give);
                        let owned = match stream.try_clone() {
                            Ok(s) => s,
                            Err(_) => return close(&stream),
                        };
                        go_on_with_frames(owned, &line, &token, counted);
                        return;
                    }
                    None
                }
                Some(First::Legacy(line)) => {
                    place.into_counted().map(|counted| (RequestKind::Legacy(line), counted))
                }
                Some(First::Sealed(host_line)) => sealed::receive(
                    &mut timed, &token, &host_line, place, nonce,
                )
                .map(|SealedRequest { token, script, answer, counted }| {
                    (RequestKind::Sealed { token, script, answer }, counted)
                }),
                None => None,
            }
        };
        match ready {
            Some((kind, counted)) => {
                if let Err(sent) = give.send(Event::Request(Request { kind, stream, counted }))
                    && let Event::Request(request) = sent.0
                {
                    close(&request.stream);
                }
            }
            None => close(&stream),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn tcp_listener_end_stops_serve_even_while_sealed_entry_lives() {
        let (give, events) = channel();
        let door = Door {
            shared: Shared::default(),
            events,
            give: give.clone(),
            token: Arc::new(Token { file: PathBuf::new(), last: Mutex::new("token".into()) }),
            line_time: LINE_TIME,
            nonce: || None,
        };
        let entry = door.sealed_entry();
        assert!(!entry.is_closed());
        drop(TcpEndGuard(give));
        assert_eq!(door.serve(|_| None, || Way::Stay, || true), End::NoListener);
        drop(entry);
    }

    #[test]
    fn latch_close_does_not_block_while_callers_mutex_is_held() {
        let shared = Shared::default();
        let latch = Latch(shared.clone());
        let (give, _events) = channel();
        let entry = SealedEntry {
            shared: shared.clone(),
            token: Arc::new(Token { file: PathBuf::new(), last: Mutex::new("token".into()) }),
            give,
            line_time: LINE_TIME,
            nonce: || None,
        };
        let _guard = shared.callers();
        let started = Instant::now();
        latch.close();
        assert!(entry.is_closed());
        assert!(started.elapsed() < Duration::from_millis(200));
    }
}
