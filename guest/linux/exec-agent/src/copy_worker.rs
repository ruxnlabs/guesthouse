//! A copy's own process: this program again, as the guest's user, for one file. The agent runs as root,
//! so it never opens a file of a copy itself.
//!
//! It has one socket, its standard input, and the frames of the wire format on it, all of one stream:
//!
//! - The agent sends the OPEN first, so the path is on no command line and in no log.
//! - For a copy into the guest, this process answers with an empty OPEN once it has the file's folder open,
//!   and gives the agent a descriptor of that folder with it. Only when the agent has that, and says so with
//!   an empty OPEN of its own, does it make a file there. So the agent has the folder of every unfinished
//!   file there can be, wherever that is moved to, and can hand it to another such process.
//! - For a copy out of the guest, this process sends the file as DATA. The agent only reads on as the
//!   host takes it, so the socket holds this process up. There is no empty DATA at the end.
//! - For a copy into the guest, the agent sends the DATA, with an empty one at the file's end, and this
//!   process answers each with a CREDIT once it is written.
//! - The RESULT is this process's last word.
//!
//! The socket's end before the file's is the end of the copy, whether the host cancelled it or the agent
//! is gone. The unfinished file is removed then, and what it was to replace stays as it was.
//!
//! A process that only cleans up after another has the empty OPEN with that one's folder from the agent, and
//! never hears of the path.

use crate::dir_copy;
use crate::place::{Place, Refusal, Side};
use crate::sys;
use guesthouse_guest_exec::messages::{decode_open, is_eof_data};
use guesthouse_guest_exec::{
    CpPutOpen, CpResultPayload, CreditPayload, ExecError, Frame, FrameDecoder, FrameType, MAX_PAYLOAD_LEN,
    OpenKind, ResultPayload, encode_frame,
};
use std::ffi::OsString;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;

/// The command line's first word for this. The second is one of the two below.
pub const WORD: &str = "copy-worker";
pub const COPY: &str = "copy";
/// Only removes the unfinished file of a process that was killed.
pub const CLEAR: &str = "clear";
/// The variable with the unfinished file's name.
pub const TEMPORARY: &str = "GUESTHOUSE_COPY_FILE";
/// The one stream there is.
pub const STREAM: u32 = 1;

/// Does the copy that the agent has for this process, if the command line is one it starts one with.
pub fn run(words: impl IntoIterator<Item = OsString>) -> Option<ExitCode> {
    let mut words = words.into_iter();
    words.next().filter(|word| word == WORD)?;
    let clears = match words.next()?.to_str()? {
        COPY => false,
        CLEAR => true,
        _ => return None,
    };
    sys::outlive_polite_signals();
    // The exit code is nobody's word on how the copy ended.
    Some(if serve(clears).is_some() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// `None` when the agent didn't hear how it ended.
fn serve(clears: bool) -> Option<()> {
    let socket = io::stdin().as_fd().try_clone_to_owned().ok()?;
    let mut agent = Agent::new(UnixStream::from(socket));
    let open = agent.next().filter(|first| first.kind == FrameType::Open)?;
    let folder = agent.folder.take();
    let home = std::env::var_os("HOME");
    let home = home.as_deref().map(Path::new);
    let temporary = std::env::var(TEMPORARY).unwrap_or_default();
    let done = if sys::effective_uid() == 0 {
        // The agent never starts one so.
        Err(Refusal::new("a copy never runs as root").into())
    } else if clears {
        clear(folder, &temporary)
    } else {
        match &decode_open(&open.payload).ok()? {
            OpenKind::Exec(_) => return None,
            OpenKind::CpGet(open) if open.recursive => dir_copy::get_dir(&mut agent, &open.path, home),
            OpenKind::CpGet(open) => get(&mut agent, &open.path, home),
            OpenKind::CpPut(open) if open.recursive => dir_copy::put_dir(&mut agent, open, home, &temporary),
            OpenKind::CpPut(open) => put(&mut agent, open, home, &temporary),
        }
    };
    let result = match done {
        Ok(Copied { files, bytes }) => CpResultPayload { files, bytes, ..Default::default() },
        Err(Failure { error, why: Refusal { message, skipped, failure_kind } }) => CpResultPayload {
            error: Some(error),
            message: Some(message),
            skipped,
            failure_kind,
            ..Default::default()
        },
    };
    agent.say(FrameType::Result, &ResultPayload::Cp(result).encode().ok()?)
}

/// Counts returned by a successful copy worker operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Copied {
    pub(crate) files: u64,
    pub(crate) bytes: u64,
}

/// How a copy failed. In every case nothing was changed in the guest.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) error: ExecError,
    pub(crate) why: Refusal,
}

impl From<Refusal> for Failure {
    fn from(why: Refusal) -> Self {
        Self { error: ExecError::StartFailed, why }
    }
}

impl Failure {
    /// The agent told this process to end by ending the talk.
    pub(crate) fn cancelled() -> Self {
        Self { error: ExecError::Cancelled, why: Refusal::new("the copy was cancelled") }
    }
}

/// Sends the file, and says how long it was.
fn get(agent: &mut Agent, path: &str, home: Option<&Path>) -> Result<Copied, Failure> {
    let mut file = Place::find(path, Side::Source, home)?.open()?;
    let (mut piece, mut sent) = (vec![0; MAX_PAYLOAD_LEN], 0);
    loop {
        match file.read(&mut piece) {
            Ok(0) => return Ok(Copied { files: 1, bytes: sent }),
            Ok(read) => {
                agent.say(FrameType::Data, &piece[..read]).ok_or_else(Failure::cancelled)?;
                sent += read as u64;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => {
                let why = Refusal::new(format!("source can't be read on: {error}"));
                return Err(Failure { error: ExecError::ConnectionLost, why });
            }
        }
    }
}

/// Takes the file, and says how long it is once it is in its place.
fn put(agent: &mut Agent, open: &CpPutOpen, home: Option<&Path>, temporary: &str) -> Result<Copied, Failure> {
    let place = Place::find(&open.path, Side::Destination, home)?;
    place.check()?;
    agent.has_folder_fd(place.folder()).ok_or_else(Failure::cancelled)?;
    let mut file = place.begin(temporary)?;
    if let Some(mode) = open.mode {
        file.ask_for_mode(mode);
    }
    loop {
        let piece = agent.next().filter(|frame| frame.kind == FrameType::Data);
        let piece = piece.ok_or_else(Failure::cancelled)?.payload;
        if is_eof_data(&piece) {
            let bytes = file.finish(|| agent.goes_on())?.ok_or_else(Failure::cancelled)?;
            return Ok(Copied { files: 1, bytes });
        }
        file.write(&piece).map_err(|error| Refusal::new(format!("destination can't be written: {error}")))?;
        // A piece is no more than a frame's.
        let credit = CreditPayload(piece.len() as u32).encode();
        agent.say(FrameType::Credit, &credit).ok_or_else(Failure::cancelled)?;
    }
}

fn clear(folder: Option<OwnedFd>, temporary: &str) -> Result<Copied, Failure> {
    let folder = folder.ok_or_else(|| Refusal::new("the folder of the unfinished file didn't come"))?;
    Place::clear_in_folder(folder.as_fd(), temporary)?;
    Ok(Copied { files: 0, bytes: 0 })
}

/// The other end of the socket.
pub(crate) struct Agent {
    socket: UnixStream,
    decoder: FrameDecoder,
    piece: Vec<u8>,
    /// What of the piece wasn't looked at yet.
    left: std::ops::Range<usize>,
    /// What came with the last OPEN, if it was one of a folder.
    folder: Option<OwnedFd>,
}

impl Agent {
    pub(crate) fn new(socket: UnixStream) -> Self {
        let decoder = FrameDecoder::at_frame_start();
        Self { socket, decoder, piece: vec![0; MAX_PAYLOAD_LEN], left: 0..0, folder: None }
    }

    /// The next frame, or `None` once there won't be any.
    pub(crate) fn next(&mut self) -> Option<Frame> {
        loop {
            let mut left = &self.piece[self.left.clone()];
            let frame = self.decoder.next_frame(&mut left);
            self.left.start = self.left.end - left.len();
            if let Some(frame) = frame.ok()? {
                return Some(frame);
            }
            self.left = match sys::receive(self.socket.as_fd(), &mut self.piece) {
                Ok((0, _)) => return None,
                Ok((read, folder)) => {
                    self.folder = folder.or(self.folder.take());
                    0..read
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            };
        }
    }

    /// `None` if nobody is there to hear it.
    pub(crate) fn say(&mut self, kind: FrameType, payload: &[u8]) -> Option<()> {
        self.socket.write_all(&encode_frame(kind, STREAM, payload).ok()?).ok()
    }

    /// Gives the agent the destination's parent folder, and waits until it has it. `None` is that it
    /// doesn't, and then nothing may be created there.
    pub(crate) fn has_folder_fd(&mut self, folder: BorrowedFd<'_>) -> Option<()> {
        let frame = encode_frame(FrameType::Open, STREAM, &[]).ok()?;
        let sent = loop {
            match sys::send_with(self.socket.as_fd(), &frame, folder) {
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                sent => break sent.ok()?,
            }
        };
        self.socket.write_all(&frame[sent..]).ok()?;
        let answer = self.next()?;
        (answer.kind == FrameType::Open && answer.payload.is_empty()).then_some(())
    }

    /// Whether the agent still waits for the copy. It says nothing after the file's end, so there is only
    /// the end of the talk to be found.
    pub(crate) fn goes_on(&mut self) -> bool {
        if self.socket.set_nonblocking(true).is_err() {
            return false;
        }
        let ended =
            !matches!(self.socket.read(&mut [0]), Err(error) if error.kind() == ErrorKind::WouldBlock);
        self.socket.set_nonblocking(false).is_ok() && !ended
    }
}
