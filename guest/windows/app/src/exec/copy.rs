//! What a copy's worker makes of the path and of what the agent says. Nothing here opens a file or a
//! pipe, so it is tested on any system. What does is in [`place`](super::place) and
//! [`worker`](super::worker). What is more to the copy of a whole folder is in [`dir_copy`](super::dir_copy).

use super::control::{Arriving, Input, lock};
use guesthouse_guest_exec::paths::{NameError, validate_file_name};
use guesthouse_guest_exec::pax::{PaxError, validate_pack_component};
use guesthouse_guest_exec::{
    CpFailureKind, CpResultPayload, CreditPayload, CreditWindow, ExecError, Frame, FrameType, MAX_PAYLOAD_LEN,
};
use std::io::{self, ErrorKind, Read};
use std::sync::{Condvar, Mutex, PoisonError};

/// Longer than any that is in use, and short enough that a RESULT has room for it.
const MOST_PATH_BYTES: usize = 16 * 1024;

/// Which side of the copy it is, for the messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Source,
    Destination,
}

impl Side {
    pub fn name(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Destination => "destination",
        }
    }

    pub fn is_folder(self) -> Refusal {
        Refusal::new(format!("{} is a directory; folder copy is not supported yet", self.name()))
    }
}

/// Why nothing was copied. The message never quotes the path, as messages end up in logs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Refusal {
    pub message: String,
    /// The path as far as the link that wasn't followed, as it was given.
    pub skipped: Vec<String>,
    pub failure_kind: Option<CpFailureKind>,
}

impl Refusal {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), skipped: Vec::new(), failure_kind: None }
    }

    pub fn with_kind(mut self, kind: CpFailureKind) -> Self {
        self.failure_kind = Some(kind);
        self
    }

    pub fn link(what: &str, path: &str) -> Self {
        let message = format!("{what} is a link or a junction, and those are not followed");
        Self { message, skipped: vec![path.to_owned()], failure_kind: None }
    }
}

const TEMPORARY_START: &str = ".gh-cp-";
const TEMPORARY_END: &str = ".tmp";

/// The name of a file that isn't whole yet, with a `nonce` in hexadecimal digits that nobody can guess.
pub fn temporary_name(nonce: &str) -> String {
    format!("{TEMPORARY_START}{nonce}{TEMPORARY_END}")
}

/// Whether this is such a name, and so of no folder, no other stream and no file of the user's.
pub fn is_temporary_name(name: &str) -> bool {
    let nonce = name.strip_prefix(TEMPORARY_START).and_then(|name| name.strip_suffix(TEMPORARY_END));
    nonce.is_some_and(|nonce| !nonce.is_empty() && nonce.bytes().all(|digit| digit.is_ascii_hexdigit()))
}

/// Gives an unfinished file its place by `rename`. `mark` says of it whether Windows is to delete it once it
/// is closed. Such a file can't be renamed, so that is taken back for this one moment, and no longer.
pub fn put_in_place(
    mut mark: impl FnMut(bool) -> io::Result<()>,
    rename: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let placed = mark(false).and_then(|()| rename());
    if placed.is_err() {
        // If it can't be, the agent has another worker remove the file.
        let _ = mark(true);
    }
    placed
}

/// How a copy failed. In every case nothing was changed in the guest.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The agent is gone or broke the rules, so nobody hears of this copy any more.
    Unheard,
    Cancelled,
    Refused(Refusal),
    /// The file was sent in part.
    Broken(String),
}

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

/// How much a copy that went well has copied. Folders aren't counted, so an empty one is no files.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CopyOutcome {
    pub files: u64,
    pub bytes: u64,
}

impl CopyOutcome {
    /// Of a copy of just one file.
    pub fn one_file(bytes: u64) -> Self {
        Self { files: 1, bytes }
    }
}

/// What the worker tells the agent of how it went, if there is anyone to tell.
pub fn result_of(done: Result<CopyOutcome, Failure>) -> Option<CpResultPayload> {
    let failed = |error, message, skipped, failure_kind| {
        Some(CpResultPayload {
            error: Some(error),
            message: Some(message),
            skipped,
            failure_kind,
            ..Default::default()
        })
    };
    match done {
        Ok(CopyOutcome { files, bytes }) => Some(CpResultPayload { files, bytes, ..Default::default() }),
        Err(Failure::Unheard) => None,
        Err(Failure::Cancelled) => failed(ExecError::Cancelled, CANCELLED.to_owned(), Vec::new(), None),
        Err(Failure::Refused(Refusal { message, skipped, failure_kind })) => {
            failed(ExecError::StartFailed, message, skipped, failure_kind)
        }
        Err(Failure::Broken(why)) => failed(ExecError::ConnectionLost, why, Vec::new(), None),
    }
}

pub const CANCELLED: &str = "the copy was cancelled";

/// A path taken apart.
#[derive(Debug, PartialEq, Eq)]
pub struct Names<'a> {
    /// The letter of the drive whose root it starts at. Without one, it starts at the user's folder.
    pub drive: Option<char>,
    /// The names below that, each with how far into the path it ends.
    pub names: Vec<(&'a str, usize)>,
}

/// Names with how far into the path each ends, as they are written, so there can be empty ones and dots.
type Parts<'a> = Vec<(&'a str, usize)>;

/// Parts a path at slashes of both kinds, below the drive that it may start with. `bare_drive` is what is
/// said of a drive alone.
fn parts(path: &str, bare_drive: Refusal) -> Result<(Option<char>, Parts<'_>), Refusal> {
    const SLASHES: [char; 2] = ['/', '\\'];
    if path.is_empty() {
        return Err(Refusal::new("the path is empty"));
    }
    if path.len() > MOST_PATH_BYTES {
        return Err(Refusal::new("the path is too long"));
    }
    let (drive, start) = match path.as_bytes() {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => (Some(char::from(*letter)), 2),
        _ => (None, 0),
    };
    let rest = &path[start..];
    let starts_with_slash = rest.starts_with(SLASHES);
    match drive {
        Some(_) if rest.is_empty() => return Err(bare_drive),
        Some(_) if !starts_with_slash => return Err(no_slash_after_drive()),
        None if starts_with_slash => {
            return Err(Refusal::new("the path starts with a slash and has no drive, as in C:\\file"));
        }
        _ => {}
    }
    let mut end = start;
    let parts = rest.split(SLASHES).map(|name| {
        let at = end + name.len();
        end = at + 1;
        (name, at)
    });
    Ok((drive, parts.collect()))
}

fn no_slash_after_drive() -> Refusal {
    Refusal::new("the path has a drive and no slash after it, as in C:\\file")
}

/// Leaves out what names nothing. Every name that is left has to be a plain one, so that it is a file's or
/// a folder's and the one it says: none with a colon, which is another stream of a file, no device's, and
/// none that Windows would shorten.
fn plain_names(parts: Parts<'_>) -> Result<Parts<'_>, Refusal> {
    let names: Vec<_> = parts.into_iter().filter(|(name, _)| !matches!(*name, "" | ".")).collect();
    for (name, _) in &names {
        validate_file_name(name).map_err(|error| match error {
            NameError::Dots => Refusal::new("the path has a .. in it, which is not followed"),
            error => Refusal::new(format!("the path can't be used: {error}")),
        })?;
    }
    Ok(names)
}

/// Takes a path apart that is to be of a file. Both kinds of slash part names.
pub fn names(path: &str, side: Side) -> Result<Names<'_>, Refusal> {
    let (drive, parts) = parts(path, side.is_folder())?;
    if parts.last().is_none_or(|(name, _)| matches!(*name, "" | "." | "..")) {
        return Err(side.is_folder());
    }
    Ok(Names { drive, names: plain_names(parts)? })
}

/// Takes a path apart that is to be of a folder, so it may end with a slash. Its names keep to the same
/// rules as those in the folder.
///
/// A source can be the root of a drive or the user's folder, which have no name here. A destination can't,
/// as it isn't to be there yet.
pub fn dir_names(path: &str, side: Side) -> Result<Names<'_>, Refusal> {
    let (drive, parts) = parts(path, no_slash_after_drive())?;
    let names = plain_names(parts).map_err(|refusal| refusal.with_kind(CpFailureKind::PolicyDenied))?;
    for (name, _) in &names {
        validate_pack_component(name, true).map_err(|error| {
            let refusal = match error {
                PaxError::UnsafePath(why) => Refusal::new(format!("the path can't be used: {why}")),
                error => Refusal::new(format!("the path can't be used: {error}")),
            };
            refusal.with_kind(CpFailureKind::PolicyDenied)
        })?;
    }
    if side == Side::Destination && names.is_empty() {
        return Err(Refusal::new("the destination needs a name of its own, as in C:\\folder"));
    }
    Ok(Names { drive, names })
}

#[derive(Default)]
struct State {
    /// What the agent takes of a file that is read.
    sending: CreditWindow,
    /// What the agent may send of a file that is written.
    receiving: CreditWindow,
    arriving: Arriving,
    /// The agent said that it has the folder of a file that is written.
    has_folder: bool,
    cancelled: bool,
    unheard: bool,
}

impl State {
    fn over(&self) -> Result<(), Failure> {
        match (self.unheard, self.cancelled) {
            (true, _) => Err(Failure::Unheard),
            (false, true) => Err(Failure::Cancelled),
            (false, false) => Ok(()),
        }
    }
}

/// Where the thread that listens to the agent and the one that has the file meet. The one that listens
/// never waits for the other, so a CANCEL is heard at once, and what it gathers is no more than what
/// there was credit for.
#[derive(Default)]
pub struct Talk {
    state: Mutex<State>,
    changed: Condvar,
}

impl Talk {
    /// One whose agent takes so much at first, and sends no more than that.
    pub fn with_window(window: u32) -> Self {
        let sending = CreditWindow::with_initial(window);
        let state = State { receiving: sending.clone(), sending, ..State::default() };
        Self { state: Mutex::new(state), changed: Condvar::new() }
    }

    /// Takes what the agent says, and answers whether it is to be listened to further.
    pub fn hear(&self, frame: &Frame) -> bool {
        let mut state = lock(&self.state);
        let has_place = match frame.kind {
            FrameType::Cancel => {
                state.cancelled = true;
                true
            }
            FrameType::Credit => CreditPayload::decode(&frame.payload)
                .is_ok_and(|CreditPayload(bytes)| state.sending.grant(bytes).is_ok()),
            FrameType::Data => {
                let is_fine = state.receiving.consume(frame.payload.len()).is_ok();
                if is_fine {
                    state.arriving.add(&frame.payload);
                }
                is_fine
            }
            FrameType::Open if frame.payload.is_empty() && !state.has_folder => {
                state.has_folder = true;
                true
            }
            _ => false,
        };
        state.unheard |= !has_place;
        drop(state);
        self.changed.notify_all();
        has_place
    }

    /// The agent is gone.
    pub fn unheard(&self) {
        lock(&self.state).unheard = true;
        self.changed.notify_all();
    }

    /// An error if the copy is over.
    pub fn goes_on(&self) -> Result<(), Failure> {
        lock(&self.state).over()
    }

    /// Why a copy that didn't go on is over.
    pub fn why_over(&self) -> Failure {
        self.goes_on().err().unwrap_or(Failure::Cancelled)
    }

    /// Waits until the agent has the folder that it was given. No file may be made there before that, nor
    /// after an error.
    pub fn wait_for_folder(&self) -> Result<(), Failure> {
        let mut state = lock(&self.state);
        loop {
            state.over()?;
            if state.has_folder {
                return Ok(());
            }
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Takes as much of the credit as there is, up to `most`, and waits for some if there is none.
    pub fn take_credit(&self, most: usize) -> Result<usize, Failure> {
        let mut state = lock(&self.state);
        loop {
            state.over()?;
            let room = most.min(state.sending.left() as usize);
            if room > 0 && state.sending.consume(room).is_ok() {
                return Ok(room);
            }
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// What came of the file, after waiting for some.
    fn take_input(&self) -> Result<Input, Failure> {
        let mut state = lock(&self.state);
        loop {
            state.over()?;
            let input = state.arriving.take();
            if input != Input::default() {
                return Ok(input);
            }
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// So many bytes are written, so as many more may come. Whether that is within what may be.
    fn dealt_with(&self, bytes: u32) -> bool {
        lock(&self.state).receiving.grant(bytes).is_ok()
    }
}

/// Sends the whole file by `say`, as the credit for it comes, and gives its length.
pub fn send_file(
    talk: &Talk,
    mut file: impl Read,
    mut say: impl FnMut(FrameType, &[u8]) -> bool,
) -> Result<u64, Failure> {
    let (mut piece, mut sent) = (vec![0; MAX_PAYLOAD_LEN], 0);
    loop {
        talk.goes_on()?;
        let mut left = match file.read(&mut piece) {
            Ok(0) => return Ok(sent),
            Ok(read) => &piece[..read],
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(Failure::Broken(format!("source can't be read on: {error}"))),
        };
        while !left.is_empty() {
            let (now, later) = left.split_at(talk.take_credit(left.len())?);
            if !say(FrameType::Data, now) {
                return Err(Failure::Unheard);
            }
            sent += now.len() as u64;
            left = later;
        }
    }
}

/// Takes the whole file and has `write` write it, and gives the agent credit by `say` for each piece that
/// was written. It comes back once the file's end was said.
pub fn take_file(
    talk: &Talk,
    mut write: impl FnMut(&[u8]) -> io::Result<()>,
    mut say: impl FnMut(FrameType, &[u8]) -> bool,
) -> Result<(), Failure> {
    loop {
        let Input { bytes, is_whole } = talk.take_input()?;
        for piece in bytes.chunks(MAX_PAYLOAD_LEN) {
            talk.goes_on()?;
            write(piece).map_err(|error| Refusal::new(format!("destination can't be written: {error}")))?;
            let bytes = piece.len() as u32;
            if !talk.dealt_with(bytes) || !say(FrameType::Credit, &CreditPayload(bytes).encode()) {
                return Err(Failure::Unheard);
            }
        }
        if is_whole {
            return Ok(());
        }
    }
}

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;
