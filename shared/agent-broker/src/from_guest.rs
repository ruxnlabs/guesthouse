//! Reads what the guest says, whose agent may end at any byte and leave the rest unsaid.

use guesthouse_agent_proto::{Frame, Hello, MAX_PAYLOAD, WireError, read_frame};
use guesthouse_guest_exec::start::{HelloSearch, QUIET};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::retry_on_intr;
use std::fmt;
use std::io::{self, ErrorKind, Read};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often it is looked whether the guest runs, in the time that it has for a frame.
const LOOKS: u32 = 5;

/// Whether the guest can say anything now. One whose VM is paused can't, for however long that is.
#[derive(Clone)]
pub struct GuestRuns(Arc<dyn Fn() -> bool + Send + Sync>);

impl GuestRuns {
    /// `ask` is only called while the guest is in the middle of a frame, and says nothing or has just begun to go on
    /// after it stood still.
    pub fn new(ask: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(ask))
    }
}

impl Default for GuestRuns {
    fn default() -> Self {
        Self::new(|| true)
    }
}

impl fmt::Debug for GuestRuns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GuestRuns")
    }
}

/// The guest's frames, each of which has to be here in time once it began. Between two of them it may be quiet
/// for as long as it likes.
///
/// The time is that of the whole frame, as a new agent that asks for a session goes on saying something, and
/// all of that would count as the rest of the frame. Only time in which the guest could have sent counts:
/// none while its VM is paused, nor while this PC sleeps or this program gets no processor, as neither of
/// those is spent in a wait here.
pub(crate) struct GuestFrames {
    /// What was read of them already.
    begun: Vec<u8>,
    socket: UnixStream,
    most: Duration,
    guest_runs: GuestRuns,
    /// What the frame that began has taken so far. `None` before its first byte.
    taken: Option<Duration>,
    /// Whether the guest ran at the last look.
    ran: bool,
}

impl GuestFrames {
    pub(crate) fn new(begun: Vec<u8>, socket: UnixStream, most: Duration, guest_runs: GuestRuns) -> Self {
        Self { begun, socket, most, guest_runs, taken: None, ran: true }
    }

    pub(crate) fn next(&mut self) -> Result<Frame, WireError> {
        (self.taken, self.ran) = (None, true);
        read_frame(self)
    }

    /// Waits for more of the frame, and says whether it is here.
    fn wait_for_more(&mut self, taken: Duration) -> io::Result<bool> {
        // Between two looks at a guest that stands still nothing counts, so there needn't be many.
        let wait = if self.ran { self.most / LOOKS } else { self.most };
        let time = Timespec::try_from(wait).map_err(io::Error::other)?;
        let began = Instant::now();
        let mut guest = [PollFd::new(&self.socket, PollFlags::IN)];
        let is_here = retry_on_intr(|| poll(&mut guest, Some(&time)))? > 0;
        let waited = began.elapsed().min(wait);
        if is_here {
            if self.ran {
                self.taken = Some(taken + waited);
            } else {
                // Somebody may go on saying something from here on, with never a wait that ends without.
                self.ran = (self.guest_runs.0)();
            }
            return Ok(true);
        }
        let runs = (self.guest_runs.0)();
        if self.ran && runs {
            self.taken = Some(taken + waited);
        }
        self.ran = runs;
        Ok(false)
    }
}

impl Read for GuestFrames {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        if !self.begun.is_empty() {
            self.taken.get_or_insert_default();
            let read = into.len().min(self.begun.len());
            into[..read].copy_from_slice(&self.begun[..read]);
            self.begun.drain(..read);
            return Ok(read);
        }
        while let Some(taken) = self.taken {
            if taken >= self.most {
                return Err(ErrorKind::TimedOut.into());
            }
            if self.wait_for_more(taken)? {
                return self.socket.read(into);
            }
        }
        let read = self.socket.read(into)?;
        self.taken = Some(Duration::ZERO);
        Ok(read)
    }
}

/// Drops what the guest says before the broker has said HELLO. An older guest's HELLO in it answers another one, and
/// nothing would tell. An error once `is_wanted` says no.
pub(crate) fn drop_old_words(mut socket: &UnixStream, is_wanted: impl Fn() -> bool) -> io::Result<()> {
    let time = Timespec::try_from(QUIET).map_err(io::Error::other)?;
    let mut old = vec![0; MAX_PAYLOAD];
    while is_wanted() {
        let mut guest = [PollFd::new(socket, PollFlags::IN)];
        if retry_on_intr(|| poll(&mut guest, Some(&time)))? == 0 {
            return Ok(());
        }
        if socket.read(&mut old)? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
    }
    Err(ErrorKind::TimedOut.into())
}

/// The guest's HELLOs, whatever is before each. On a port that outlives its agents that may be the rest of a frame
/// that an earlier one began, and whole ones behind it.
pub(crate) struct GuestHellos<R> {
    guest: R,
    search: HelloSearch,
    /// What was read and not looked through yet.
    came: Vec<u8>,
    /// Something came behind the last one that isn't another one so far.
    said_more: bool,
}

impl<R: Read> GuestHellos<R> {
    pub(crate) fn new(guest: R) -> Self {
        Self { guest, search: HelloSearch::default(), came: Vec::new(), said_more: false }
    }

    pub(crate) fn next(&mut self) -> io::Result<Hello> {
        loop {
            let mut left = &self.came[..];
            let hello = self.search.next(&mut left);
            self.said_more = hello.is_none() && (self.said_more || !self.came.is_empty());
            self.came = left.to_vec();
            if let Some(hello) = hello {
                return Ok(hello);
            }
            let mut piece = [0; 4096];
            match self.guest.read(&mut piece) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(read) => self.came.extend_from_slice(&piece[..read]),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) fn said_more(&self) -> bool {
        self.said_more
    }

    /// What came right behind the last one.
    pub(crate) fn rest(self) -> Vec<u8> {
        self.came
    }
}
