//! Serves one host after another on a port that outlives them, as the serial port of the host's broker does.
//!
//! While nobody is at the port's other end, a read of it fails at once. After the last byte of one host the
//! next that can be read is the next host's first, so the port stays open in between, as closing it throws
//! away what is on its way. If that goes on for long, it may be the port itself that is gone or stuck, and
//! then it is opened again. So it is after a host broke the rules in a session.
//!
//! The host's broker isn't told when this end is gone, as after a restart of Windows or of the agent. It goes
//! on with a session that nobody here knows of, and whoever waits for a command would wait for ever. So a
//! session only starts by the rule of [`start`](guesthouse_guest_exec::start), as with the Linux agent: this end
//! takes a whole HELLO and nothing else, and a host that is there and doesn't come out with one is told what
//! makes the broker begin anew, until it does.
//!
//! An agent that gives way to another with nothing running says that as its last word to a host that has a session
//! with it. Before that it refuses the commands that may just be on their way to it, so whoever sent them hears
//! that nothing was started. A host without a session is left to the next agent, which asks it.
//!
//! An agent that the service ends does the same, only that it has no time to wait for what runs. Without its last
//! word the host would go on sending commands until the next agent is there, and could tell of none of them
//! whether it was started. What ran is lost to it either way.

use super::control::{lock, try_lock_until};
use super::link::{Link, Ticket};
use super::wire::Protocol;
use super::{Transport, start_threads};
use guesthouse_guest_exec::start::{HELLO_WITHIN, SessionStart, Step};
use guesthouse_guest_exec::{MAX_PAYLOAD_LEN, OpenKind};
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Between two tries to open a port that isn't there. Most machines have none.
const OPEN_AGAIN_AFTER: Duration = Duration::from_secs(2);
/// Between two looks at whether somebody is at a port's other end, and how many of them there are before it
/// is opened again.
pub const LOOK_AGAIN_AFTER: Duration = Duration::from_millis(250);
const MOST_LOOKS: u32 = 20;
/// How long it takes at most to notice that the agent ends.
pub const STOP_WITHIN: Duration = Duration::from_millis(200);
/// Between two looks at whether an agent that is to end can.
const LOOK: Duration = Duration::from_millis(10);

/// The most that a port takes at once.
pub const MOST_WRITTEN: usize = 4096;

/// A port that is open. A write takes up to [`MOST_WRITTEN`] bytes whole.
pub trait Port: Transport + Sized {
    /// The same port for another connection, which the end of this one doesn't end.
    fn again(&self) -> io::Result<Self>;

    /// A read that is given up if nothing came by then, which is `None`.
    fn read_until(&self, piece: &mut [u8], until: Instant) -> io::Result<Option<usize>>;

    /// A write that is given up if nobody took anything by then.
    fn write_until(&self, bytes: &[u8], until: Instant) -> io::Result<Option<usize>>;
}

/// What is served on the port now, for whoever wants to end the agent.
#[derive(Default)]
pub struct Served {
    state: Mutex<ServedNow>,
    /// Set immediately when [`leave`](Self::leave) begins so concurrent and late callers—and any
    /// attached [`Link`]—observe shutdown immediately even while `state` is contended.
    leaves: Arc<AtomicBool>,
    /// Monotonic latch mirroring `ServedNow::is_over` so shutdown and listener loops never block
    /// on `state` to check whether serving has ended.
    is_over: Arc<AtomicBool>,
    /// Monotonic latch set once `listen` has finished its last word and released the port.
    is_done: AtomicBool,
    #[cfg(test)]
    delay_after_idle_end_ms: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct ServedNow {
    link: Option<Arc<Link>>,
    refuses: bool,
    /// The agent ends in any case, so it refuses from now on.
    leaves: bool,
    is_over: bool,
}

impl Served {
    fn leaves_signal(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.leaves)
    }

    fn is_over_signal(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.is_over)
    }

    /// Has the port served no more if nothing runs for the host now. True is for good, and false changes
    /// nothing.
    pub fn end_if_idle(&self) -> bool {
        let mut now = lock(&self.state);
        if self.is_over.load(Ordering::SeqCst) {
            now.is_over = true;
            return true;
        }
        let Some(link) = now.link.as_ref().cloned() else {
            now.is_over = true;
            self.is_over.store(true, Ordering::SeqCst);
            return true;
        };
        link.end_if_idle_with(|| {
            now.is_over = true;
            self.is_over.store(true, Ordering::SeqCst);
        })
    }

    /// Has each new command and copy refused for as long as this is so, by this host and the next. What runs
    /// goes on to its end.
    pub fn refuse_new(&self, is_so: bool) {
        let mut now = lock(&self.state);
        now.leaves |= self.leaves.load(Ordering::SeqCst);
        now.refuses = is_so || now.leaves;
        if let Some(link) = &now.link {
            link.refuse_new(now.refuses);
        }
    }

    /// For an agent that has to end, whatever runs. What is new is refused, and what runs has `quiet_within` to
    /// come to its own end and is ended then. Comes back once the host was told, or after `last_word` more.
    ///
    /// All lock acquisitions and polling share a single `total_deadline` (`quiet_within + last_word`)
    /// so contended `Served` or `Link` locks—even across multiple links—never block past the
    /// shutdown budget.
    pub fn leave(&self, quiet_within: Duration, last_word: Duration) {
        let started = Instant::now();
        let quiet_deadline = started.checked_add(quiet_within);
        let total_deadline = started.checked_add(quiet_within.saturating_add(last_word));
        self.leaves.store(true, Ordering::SeqCst);

        // Latch `leaves`/`refuses` under `self.state`, then notify the current link without
        // holding `self.state` across `link.state`.
        let initial_link = {
            let Some(mut now) = try_lock_until(&self.state, total_deadline) else {
                self.is_over.store(true, Ordering::SeqCst);
                return;
            };
            now.leaves = true;
            now.refuses = true;
            now.link.clone()
        };
        if let Some(link) = initial_link {
            link.attach_served(self.leaves_signal(), self.is_over_signal());
            let _ = link.refuse_new_until(true, quiet_deadline);
        }

        while !self.end_if_idle_until(quiet_deadline) {
            let Some(until) = quiet_deadline else {
                thread::sleep(LOOK);
                continue;
            };
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(LOOK));
        }

        let link = match try_lock_until(&self.state, total_deadline) {
            Some(mut now) => {
                now.is_over = true;
                self.is_over.store(true, Ordering::SeqCst);
                now.link.clone()
            }
            None => {
                self.is_over.store(true, Ordering::SeqCst);
                return;
            }
        };
        // One that ended by itself has nothing left to end.
        if let Some(link) = link {
            link.attach_served(self.leaves_signal(), self.is_over_signal());
            if !link.end_now_until(total_deadline) {
                return;
            }
        }

        let last_word_deadline = match (Instant::now().checked_add(last_word), total_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        while !self.is_done.load(Ordering::SeqCst) {
            let Some(until) = last_word_deadline else {
                thread::sleep(LOOK);
                continue;
            };
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(LOOK));
        }
    }

    fn end_if_idle_until(&self, quiet_deadline: Option<Instant>) -> bool {
        let link = {
            let Some(mut now) = try_lock_until(&self.state, quiet_deadline) else {
                return false;
            };
            if now.is_over || self.is_over.load(Ordering::SeqCst) {
                now.is_over = true;
                self.is_over.store(true, Ordering::SeqCst);
                return true;
            }
            let Some(link) = now.link.clone() else {
                now.is_over = true;
                self.is_over.store(true, Ordering::SeqCst);
                return true;
            };
            link
        };
        link.attach_served(self.leaves_signal(), self.is_over_signal());
        if link.is_idle_until(quiet_deadline) != Some(true) {
            return false;
        }
        // Re-acquire `self.state` and publish `is_over = true` strictly before ending the current
        // link via non-blocking `try_end_if_idle_with`, so the listener thread cannot observe the
        // ended link before `is_over` is visible while `self.state` is never held across a
        // contended `Link.state`.
        let Some(mut now) = try_lock_until(&self.state, quiet_deadline) else {
            return false;
        };
        if now.is_over || self.is_over.load(Ordering::SeqCst) {
            now.is_over = true;
            self.is_over.store(true, Ordering::SeqCst);
            return true;
        }
        let Some(current) = now.link.as_ref().cloned() else {
            now.is_over = true;
            self.is_over.store(true, Ordering::SeqCst);
            return true;
        };
        current.attach_served(self.leaves_signal(), self.is_over_signal());
        let ended = current.try_end_if_idle_with(|| {
            now.is_over = true;
            self.is_over.store(true, Ordering::SeqCst);
        }) == Some(true);
        drop(now);
        #[cfg(test)]
        if ended {
            let delay_ms = self.delay_after_idle_end_ms.load(Ordering::SeqCst);
            if delay_ms > 0 {
                thread::sleep(Duration::from_millis(delay_ms));
            }
        }
        ended
    }

    /// Whether it is served no more.
    pub fn is_over(&self) -> bool {
        self.is_over.load(Ordering::SeqCst)
    }

    /// Whether this one may be served.
    fn begin(&self, link: &Arc<Link>) -> bool {
        link.attach_served(self.leaves_signal(), self.is_over_signal());
        if self.is_over.load(Ordering::SeqCst) {
            return false;
        }
        let mut now = lock(&self.state);
        if self.is_over.load(Ordering::SeqCst) {
            now.is_over = true;
        }
        if !now.is_over {
            now.leaves |= self.leaves.load(Ordering::SeqCst);
            now.refuses |= now.leaves;
            link.refuse_new(now.refuses);
            now.link = Some(link.clone());
        }
        !now.is_over
    }

    fn end(&self) {
        lock(&self.state).link = None;
    }
}

/// Goes on until `stop` is set and nothing runs for the host any more, or until `served` is over. The calls of a port have to end then
/// too, by [`STOP_WITHIN`], and no new one may begin, however much there is to read or write.
pub fn listen<P: Port>(
    stop: &Arc<AtomicBool>,
    served: &Served,
    open: impl Fn() -> io::Result<P>,
    max_streams: u32,
    run: impl Fn(Ticket, OpenKind) + Send + Sync + 'static,
) {
    let server = Server { stop, served, max_streams, run: Arc::new(run) };
    while server.goes_on() {
        // Why it can't be opened is for nobody: there is no log, and it may just not be there.
        let pause_for = open().map_or(OPEN_AGAIN_AFTER, |port| {
            server.serve_hosts(&port);
            LOOK_AGAIN_AFTER
        });
        if server.goes_on() {
            pause(stop, pause_for);
        }
    }
    served.is_done.store(true, Ordering::SeqCst);
}

fn pause(stop: &AtomicBool, time: Duration) {
    let mut left = time;
    while !left.is_zero() && !stop.load(Ordering::SeqCst) {
        let now = left.min(STOP_WITHIN);
        thread::sleep(now);
        left -= now;
    }
}

/// What is the same for every host.
struct Server<'a, F> {
    stop: &'a Arc<AtomicBool>,
    served: &'a Served,
    max_streams: u32,
    run: Arc<F>,
}

impl<F> Server<'_, F>
where
    F: Fn(Ticket, OpenKind) + Send + Sync + 'static,
{
    fn goes_on(&self) -> bool {
        !self.stop.load(Ordering::SeqCst) && !self.served.is_over()
    }

    /// Comes back when the port is to be opened again.
    fn serve_hosts(&self, port: &impl Port) {
        let mut looks = 0;
        while looks < MOST_LOOKS && self.goes_on() {
            let Ok(connection) = port.again().map(Arc::new) else { return };
            let Some(hello) = self.wait_for_hello(&*connection) else {
                looks += 1;
                pause(self.stop, LOOK_AGAIN_AFTER);
                continue;
            };
            looks = 0;
            let link = Link::new(Protocol::V2, self.max_streams);
            link.attach_stop(Arc::clone(self.stop));
            link.attach_served(self.served.leaves_signal(), self.served.is_over_signal());
            let ended = self.serve_host(&link, &connection, hello);
            let was_connected = link.was_connected();
            let Err(why) = ended else { return };
            if self.served.is_over() {
                if was_connected {
                    self.part(port, &link);
                }
            } else if why.kind() == ErrorKind::InvalidData && !was_connected {
                self.ask_for_a_session(port);
            }
            if why.kind() != ErrorKind::UnexpectedEof {
                return;
            }
        }
    }

    /// Waits for a host to say HELLO, and gives that. One that is there and doesn't is asked. `None` if nobody
    /// is, for which the port's read fails at once, or if the agent is to end.
    fn wait_for_hello(&self, port: &impl Port) -> Option<Vec<u8>> {
        let (mut piece, mut start) = (vec![0; MAX_PAYLOAD_LEN], SessionStart::new(Instant::now()));
        while self.goes_on() {
            match start.step(Instant::now()) {
                Step::Begin(hello) => return Some(hello),
                Step::Ask => self.ask_for_a_session(port),
                Step::WaitUntil(until) => {
                    if let Some(read) = port.read_until(&mut piece, until).ok()? {
                        start.take(&piece[..read], Instant::now());
                    }
                }
            }
        }
        None
    }

    /// Has a broker without a session with this agent begin one, whatever it takes this for. The second HELLO is
    /// for an older broker that waits for the answer to a HELLO that was lost: it takes the first for that, and
    /// closes its connection at the second.
    fn ask_for_a_session(&self, port: &impl Port) {
        let Some(no_session) = Protocol::V2.no_session(self.max_streams) else { return };
        // If nobody takes it, nobody is there to be told.
        let _ = port.write_until(&no_session.repeat(2), Instant::now() + HELLO_WITHIN);
    }

    /// The last word to a broker whose session ends as this agent gives way with nothing running. It is in one
    /// piece: whatever the broker gets of it after the end of its connection goes with that, and none of it is
    /// left for its next one. One HELLO is enough, as the first ends a session for every broker, and one that
    /// just connected and waits for an answer finds none here.
    fn part(&self, port: &impl Port, link: &Link) {
        let no_session = Protocol::V2.no_session(self.max_streams).unwrap_or_default();
        let mut words = link.parting_refusals(MOST_WRITTEN - no_session.len());
        words.extend(no_session);
        let _ = port.write_until(&words, Instant::now() + HELLO_WITHIN);
    }

    /// Serves one host, and says why that is over. Nothing of the connection is under way any more then, and
    /// nothing that ran for the host is left. If Windows can't end some of that, the next host has to wait.
    fn serve_host(&self, link: &Arc<Link>, connection: &Arc<impl Port>, begun: Vec<u8>) -> io::Result<()> {
        if !self.goes_on() || !self.served.begin(link) {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        if !self.goes_on() {
            self.served.end();
            return Err(ErrorKind::ConnectionAborted.into());
        }
        // A thread that wasn't started ended the connection.
        let threads = start_threads(connection, begun, link, self.run.clone());
        link.wait_for_end();
        let ended = link.wind_up();
        connection.shutdown();
        for thread in threads.into_iter().flatten() {
            // One that failed said so to the link.
            let _ = thread.join();
        }
        while !link.wait_for_rest() && !self.stop.load(Ordering::SeqCst) {}
        self.served.end();
        ended
    }
}

#[cfg(test)]
#[path = "listen_tests.rs"]
mod tests;
