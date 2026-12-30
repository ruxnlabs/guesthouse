//! The way to a guest's agent, as the client sees it.

use crate::guest_exec::copy_fs::cp_cancelled_before_start;
use crate::guest_exec::promise::{NO_SOCKET, not_promised};
use crate::guest_exec::v2_client::exec_cancelled_before_start;
use guesthouse_guest_exec::{CpResult, ExecError, ExecResult};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::ioctl::{Getter, Opcode, ioctl};
use std::ffi::c_int;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// How long the guest's agent has to make way for another one, for whoever asks for something meanwhile. One that
/// died is followed by the next within a second. An update of the guest's tools takes about ten for it, after up to
/// 15 in which the agent takes nothing new, and a restart of Windows not much longer.
pub(crate) const AGENT_BACK_WITHIN: Duration = Duration::from_secs(40);
/// For whoever asked to wait and gave no time. A desktop that signs its user in by itself is there within a minute.
pub(crate) const WAIT_FOR: Duration = Duration::from_secs(120);
const ASK_AGAIN_AFTER: Duration = Duration::from_millis(250);
/// While it is waited for a machine that starts, which takes longer, and each try is one more thing for it to do.
const LOOK_AGAIN_AFTER: Duration = Duration::from_millis(500);
const LOOK_FOR_CANCEL: Duration = Duration::from_millis(10);

/// Linux' number for how much of what was written to a socket nobody read yet.
const TIOCOUTQ: Opcode = 0x5411;

/// Framing protocol spoken on the stream returned by a [`GuestConnector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireMode {
    V1Direct,
    V2Broker,
}

/// A connection whose other end speaks the frames of `guesthouse-guest-exec`.
pub trait GuestStream: Read + Write + Send {
    /// How long a read and a write may wait. One that waited this long ends with `WouldBlock` or
    /// `TimedOut`, so the client can look at its deadlines and at the user's Ctrl+C with no second
    /// thread. Neither may be zero.
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()>;

    /// Ends both directions, for the other end too and for a read that is waiting.
    fn shutdown_both(&self) -> io::Result<()>;

    /// Non-blocking probe for whether incoming bytes or EOF are immediately readable without
    /// waiting for the read timeout. Streams without zero-wait probing return `false`.
    fn has_readable(&self) -> bool {
        false
    }

    /// Non-blocking probe for whether the stream can accept outgoing bytes without waiting for the
    /// write timeout. Streams without zero-wait probing return `true`.
    fn is_writable(&self) -> bool {
        true
    }

    /// Waits up to `timeout` until the stream is readable (when `want_read` is true) or writable
    /// (when `want_write` is true). Returns `true` if a poll was performed; streams without poll
    /// support return `false` so callers fall back to a timed read or short sleep.
    fn wait_ready(&self, _want_read: bool, _want_write: bool, _timeout: Duration) -> bool {
        false
    }

    /// Whether the other end has read all that was written, as far as that can be known.
    fn is_all_taken(&self) -> bool {
        true
    }

    /// Whether the guest can take anything now, as far as that can be known. One whose VM is paused can't, for
    /// however long that is.
    fn guest_runs(&self) -> bool {
        true
    }
}

/// The broker's socket is one, and a test's pair of sockets.
impl GuestStream for UnixStream {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.set_read_timeout(Some(read))?;
        self.set_write_timeout(Some(write))
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.shutdown(Shutdown::Both)
    }

    fn has_readable(&self) -> bool {
        let mut fds = [PollFd::new(self, PollFlags::IN)];
        let immediate = Timespec { tv_sec: 0, tv_nsec: 0 };
        match poll(&mut fds, Some(&immediate)) {
            Ok(n) if n > 0 => fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR),
            _ => false,
        }
    }

    fn is_writable(&self) -> bool {
        let mut fds = [PollFd::new(self, PollFlags::OUT)];
        let immediate = Timespec { tv_sec: 0, tv_nsec: 0 };
        match poll(&mut fds, Some(&immediate)) {
            Ok(n) if n > 0 => fds[0].revents().intersects(PollFlags::OUT | PollFlags::HUP | PollFlags::ERR),
            _ => false,
        }
    }

    fn wait_ready(&self, want_read: bool, want_write: bool, timeout: Duration) -> bool {
        let mut flags = PollFlags::empty();
        if want_read {
            flags |= PollFlags::IN;
        }
        if want_write {
            flags |= PollFlags::OUT;
        }
        let mut fds = [PollFd::new(self, flags)];
        let clamped = timeout.min(Duration::from_secs(60));
        let ts = Timespec { tv_sec: clamped.as_secs() as i64, tv_nsec: i64::from(clamped.subsec_nanos()) };
        let _ = poll(&mut fds, Some(&ts));
        true
    }

    fn is_all_taken(&self) -> bool {
        // SAFETY: the kernel writes one int for this number, which is all it does.
        let left = unsafe { ioctl(self, Getter::<TIOCOUTQ, c_int>::new()) };
        left.map_or(true, |left| left == 0)
    }
}

/// Why there is no connection. Nothing was started, whatever the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError {
    /// [`ExecError::VmNotRunning`] if that is known, [`ExecError::Cancelled`] if cancelled before
    /// connecting, [`ExecError::PermissionDenied`] if the guest can't promise to keep admin rights from the
    /// command, and [`ExecError::AgentUnreachable`] otherwise.
    pub error: ExecError,
    pub message: String,
}

impl From<io::Error> for ConnectError {
    fn from(error: io::Error) -> Self {
        Self { error: ExecError::AgentUnreachable, message: error.to_string() }
    }
}

/// Path separator convention used by the guest operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestPathStyle {
    /// Linux / POSIX paths: `'/'` is the only separator; `'\\'` is an ordinary filename character.
    Posix,
    /// Windows paths: both `'/'` and `'\\'` separate directory components.
    Windows,
}

/// Whether what a running machine lacks by this `error` may be there in a while. All who wait for one agent ask it at
/// the same moment, and it may not have a place for each.
pub(crate) fn is_worth_the_wait(error: ExecError) -> bool {
    matches!(error, ExecError::AgentUnreachable | ExecError::NoDesktopSession | ExecError::Busy)
}

/// Makes a connection to one machine's agent.
pub trait GuestConnector {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError>;

    /// The same for a command that must not have admin rights. A way on which no guest can promise that
    /// refuses, before anything is sent. With [`WireMode::V2Broker`] it depends on the guest, and the client
    /// asks once it is connected.
    fn connect_unprivileged(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        Err(not_promised(NO_SOCKET))
    }

    /// Connects only over a v2 broker stream (`agent.sock`), refusing non-v2 transports before
    /// opening them with `refusal`. Waiting connectors may translate a not-yet-ready v1 fallback
    /// into [`ExecError::AgentUnreachable`] while a machine is starting.
    fn connect_v2(&self, refusal: &'static str) -> Result<Box<dyn GuestStream>, ConnectError> {
        if self.wire_mode() != WireMode::V2Broker {
            return Err(ConnectError { error: ExecError::StartFailed, message: refusal.into() });
        }
        self.connect()
    }

    /// Path separator convention used by the target guest.
    fn path_style(&self) -> GuestPathStyle {
        GuestPathStyle::Posix
    }

    /// Framing protocol spoken on the stream returned by [`connect`](Self::connect).
    fn wire_mode(&self) -> WireMode {
        WireMode::V1Direct
    }

    /// Whether the agent on this way knows an exec's `desktop`, once [`connect`](Self::connect) came to it. With
    /// [`WireMode::V2Broker`] it depends on the guest, and the client asks once it is connected.
    fn knows_desktop(&self) -> bool {
        false
    }

    /// Called before each try, for a way that is found anew each time.
    fn before_try(&self) {}

    /// Whether a try that ended with this `error`, and so with nothing started, may go better in a while, for
    /// whoever waits for that.
    fn may_come(&self, error: ExecError) -> bool {
        is_worth_the_wait(error)
    }

    /// Whether the guest's agent may be there again in a moment, `since` the first try. It is asked after a try
    /// that ended with [`ExecError::AgentUnreachable`], and so with nothing started.
    fn may_ask_again(&self, _since: Duration) -> bool {
        false
    }
}

/// What a command or a copy came to.
pub(crate) trait Ended {
    fn error(&self) -> Option<ExecError>;
    fn cancelled_before_start() -> Self;
}

impl Ended for ExecResult {
    fn error(&self) -> Option<ExecError> {
        ExecResult::error(self)
    }

    fn cancelled_before_start() -> Self {
        exec_cancelled_before_start()
    }
}

impl Ended for CpResult {
    fn error(&self) -> Option<ExecError> {
        self.error
    }

    fn cancelled_before_start() -> Self {
        cp_cancelled_before_start()
    }
}

/// For how long to ask, and what for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Patience {
    /// While the agent is only making way for another one. Whoever asked needn't know of that.
    ForTheNext(Duration),
    /// While the machine is starting or on its way back, as whoever asked wants to wait for its agent, and for
    /// the desktop session if it takes one.
    ForTheFirst(Duration),
}

impl Patience {
    /// `wait` is what whoever asked said, and `otherwise` the most if that is nothing.
    pub(crate) fn of(wait: Option<Duration>, otherwise: Duration) -> Self {
        wait.map_or(Self::ForTheNext(otherwise), Self::ForTheFirst)
    }
}

/// Asks again for as long as `patience` says. Only an error that says that nothing was started and that another try
/// may do better is no reason to stop: [`ExecError::AgentUnreachable`], and for whoever waits also a session, a
/// machine or a place in the guest that isn't there yet. All else that `ask` comes to is final. Each try is a
/// whole one, on a connection of its own.
pub(crate) fn ask_until_there<R: Ended>(
    connector: &dyn GuestConnector,
    cancel: &AtomicBool,
    patience: Patience,
    mut ask: impl FnMut() -> R,
) -> R {
    let begun = Instant::now();
    loop {
        connector.before_try();
        let said = ask();
        let since = begun.elapsed();
        let (within, pause, goes_on) = match (patience, said.error()) {
            (_, None) => return said,
            (Patience::ForTheFirst(within), Some(error)) => {
                (within, LOOK_AGAIN_AFTER, connector.may_come(error))
            }
            (Patience::ForTheNext(within), Some(error)) => {
                let goes_on = error == ExecError::AgentUnreachable && connector.may_ask_again(since);
                (within, ASK_AGAIN_AFTER, goes_on)
            }
        };
        if since >= within || !goes_on {
            return said;
        }
        let deadline = begun.checked_add(within);
        let again = begun
            .checked_add(since.saturating_add(pause))
            .map_or(deadline, |next| deadline.map_or(Some(next), |end| Some(next.min(end))));
        if let Some(again) = again {
            while let Some(left) = again.checked_duration_since(Instant::now())
                && !left.is_zero()
            {
                if cancel.load(Ordering::Acquire) {
                    return R::cancelled_before_start();
                }
                thread::sleep(left.min(LOOK_FOR_CANCEL));
            }
        }
        if cancel.load(Ordering::Acquire) {
            return R::cancelled_before_start();
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return said;
        }
    }
}
