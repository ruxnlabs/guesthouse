//! What is said on the private pipe between the agent and a command's or a copy's worker.
//!
//! It is in frames of the wire format, all of one stream, so each has its length before it and none is
//! longer than 65,536 bytes. The pipe is new for each command and nothing else was ever on it, so its
//! first byte is a frame's.
//!
//! - The worker starts with a HELLO, as Windows only says who a client is once it was read from.
//! - If the host's streams start with another window than version 1's, the agent says so first, in a CREDIT
//!   that is the whole window and not added to one. The worker's end starts with that too, as it would send
//!   more than the host takes otherwise, or wait for credit that isn't coming.
//! - The agent sends the OPEN, then CREDIT as the host gives it, and a CANCEL at most once.
//! - The worker sends STDOUT and STDERR for which there is credit, an empty DATA once the program and all
//!   it started are gone and only output may still wait for credit, and the RESULT at the end.
//! - If the OPEN says that the command has an input, the agent sends that as DATA, with an empty one at its
//!   end, and nothing of it after a CANCEL. The worker answers with CREDIT for what the program's pipe took,
//!   which needs no credit itself. What the program never takes gets none, as nobody is to send more of it
//!   then. Without an input, neither has a place here.
//!
//! With a copy it is a little different:
//!
//! - Out of the guest, the worker sends the file as DATA for which there is credit. There is no empty one
//!   at the end, as the agent says the file's end to the host once the RESULT is that it went well.
//! - Into the guest, the agent sends the DATA that comes from the host, with an empty one at the file's
//!   end, and the worker answers with CREDIT for what it wrote. The name for the file as long as it isn't
//!   whole is the agent's to give, in a DATA before the OPEN, so that the agent knows it if the worker is
//!   ended.
//! - The worker answers that with an OPEN of its own, which holds the number of its handle for the file's
//!   folder. The agent makes itself a handle of that, and only then says so with an empty OPEN. No DATA
//!   comes before that, and the worker makes no file. So the agent has the folder of every unfinished file
//!   there can be, wherever that is moved to.
//! - Another worker, which is to remove the file of one that is over, gets its name in the DATA too, then a
//!   CANCEL, and an OPEN with the number of a handle for the folder that the agent made in that worker. It
//!   never hears of a path.
//! - A whole folder is copied in just the same way. What comes in place of the file is an archive of the
//!   folder, and what isn't whole yet is a folder.
//!
//! So the pipe never holds output that the host has no credit for, and what has no output in it is never
//! held up behind some.

use super::copy::is_temporary_name;
use guesthouse_guest_exec::messages::decode_open;
use guesthouse_guest_exec::{
    CpPutOpen, CreditPayload, Frame, FrameDecoder, FrameType, INITIAL_CREDIT, MAX_OUTSTANDING_CREDIT,
    MAX_PAYLOAD_LEN, OpenKind, encode_open,
};
use std::io::{self, ErrorKind};

/// The one stream there is.
pub const STREAM: u32 = 1;

pub struct Frames {
    decoder: FrameDecoder,
    piece: Vec<u8>,
    /// What of the piece wasn't looked at yet.
    left: std::ops::Range<usize>,
}

impl Frames {
    pub fn new() -> Self {
        Self { decoder: FrameDecoder::at_frame_start(), piece: vec![0; MAX_PAYLOAD_LEN], left: 0..0 }
    }

    /// The next frame, made of what `read` brings. `None` is the end of the pipe between two frames or in
    /// one, which are the same to a reader: the last frame is a RESULT.
    pub fn next(
        &mut self,
        mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
    ) -> io::Result<Option<Frame>> {
        loop {
            let mut left = &self.piece[self.left.clone()];
            let frame = self.decoder.next_frame(&mut left);
            self.left.start = self.left.end - left.len();
            if let Some(frame) = frame.map_err(io::Error::other)? {
                return Ok(Some(frame));
            }
            self.left = match read(&mut self.piece) {
                Ok(0) => return Ok(None),
                Ok(read) => 0..read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
        }
    }
}

/// What says to a worker, before anything else, with which window its stream starts. Nothing does if it is
/// the usual one.
pub fn window_frame(window: u32) -> Option<(FrameType, Vec<u8>)> {
    (window != INITIAL_CREDIT).then(|| (FrameType::Credit, CreditPayload(window).encode().to_vec()))
}

/// Reads that. `None` if no stream can start with such a window: a frame of the biggest size has to fit in
/// it, and there is never more credit than [`MAX_OUTSTANDING_CREDIT`].
fn first_window(frame: &Frame) -> Option<u32> {
    let CreditPayload(window) = CreditPayload::decode(&frame.payload).ok()?;
    let possible = MAX_PAYLOAD_LEN as u32..=MAX_OUTSTANDING_CREDIT;
    (frame.stream_id == STREAM && possible.contains(&window)).then_some(window)
}

/// The number of a handle for a folder, as it is said on the pipe.
pub fn folder_payload(number: u64) -> [u8; 8] {
    number.to_le_bytes()
}

/// Reads one. `None` if no process can have a handle of that number: they are multiples of four and not
/// longer than 32 bits. So it is none of the numbers that stand for something else in each process that
/// uses them, as -2 does for the thread that asks.
pub fn folder_number(payload: &[u8]) -> Option<u64> {
    let number = u64::from_le_bytes(payload.try_into().ok()?);
    (number != 0 && number.is_multiple_of(4) && i32::try_from(number).is_ok()).then_some(number)
}

/// What a worker is asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    /// A command, or a copy out of the guest.
    Open(OpenKind),
    /// A copy into the guest, with the name of its file as long as that isn't whole.
    Put { open: CpPutOpen, temporary: String },
    /// Only to remove the unfinished file of a copy that is over. `folder` is the number of the worker's own
    /// handle for the folder that it is in.
    Clear { temporary: String, folder: u64 },
}

impl Asked {
    /// The frames that say so, in order.
    pub fn frames(&self) -> Result<Vec<(FrameType, Vec<u8>)>, String> {
        let opened = |open| encode_open(open).map_err(|error| error.to_string());
        let named = |name: &str| (FrameType::Data, name.as_bytes().to_vec());
        Ok(match self {
            Self::Open(open) => vec![(FrameType::Open, opened(open)?)],
            Self::Put { open, temporary } => {
                vec![named(temporary), (FrameType::Open, opened(&OpenKind::CpPut(open.clone()))?)]
            }
            Self::Clear { temporary, folder } => vec![
                named(temporary),
                (FrameType::Cancel, Vec::new()),
                (FrameType::Open, folder_payload(*folder).to_vec()),
            ],
        })
    }

    /// Reads them, and before them the window that the stream starts with. `None` if the agent is gone or
    /// says anything else.
    pub fn read(
        frames: &mut Frames,
        mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
    ) -> Option<(Self, u32)> {
        let mut next = || frames.next(&mut read).ok().flatten();
        let first = next()?;
        if first.kind != FrameType::Credit {
            return Some((Self::read_on(first, next)?, INITIAL_CREDIT));
        }
        let window = first_window(&first)?;
        Some((Self::read_on(next()?, next)?, window))
    }

    fn read_on(first: Frame, mut next: impl FnMut() -> Option<Frame>) -> Option<Self> {
        let is_open = |frame: &Frame| frame.kind == FrameType::Open;
        if first.kind != FrameType::Data {
            let open = decode_open(&Some(first).filter(is_open)?.payload).ok()?;
            return (!matches!(open, OpenKind::CpPut(_))).then_some(Self::Open(open));
        }
        let temporary = String::from_utf8(first.payload).ok().filter(|name| is_temporary_name(name))?;
        let second = next()?;
        if second.kind == FrameType::Cancel {
            let folder = folder_number(&next().filter(is_open)?.payload)?;
            return Some(Self::Clear { temporary, folder });
        }
        match decode_open(&Some(second).filter(is_open)?.payload).ok()? {
            OpenKind::CpPut(open) => Some(Self::Put { open, temporary }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_guest_exec::frame::encode_hello;
    use guesthouse_guest_exec::{CpOpen, CpPutOpen, Hello, encode_frame};

    #[test]
    fn frames_are_read_however_they_come() {
        let mut bytes = encode_hello(&Hello::new(0, 1)).to_vec();
        bytes.extend(encode_frame(FrameType::Stdout, STREAM, &vec![b'x'; MAX_PAYLOAD_LEN]).unwrap());
        bytes.extend(encode_frame(FrameType::Data, STREAM, b"").unwrap());
        for most in [1, 7, MAX_PAYLOAD_LEN] {
            let (mut frames, mut rest) = (Frames::new(), &bytes[..]);
            let mut next = || {
                let next = frames.next(|buffer| {
                    let length = most.min(buffer.len()).min(rest.len());
                    buffer[..length].copy_from_slice(&rest[..length]);
                    rest = &rest[length..];
                    Ok(length)
                });
                next.unwrap().map(|frame| (frame.kind, frame.payload.len()))
            };
            assert_eq!(next().map(|(kind, _)| kind), Some(FrameType::Hello));
            assert_eq!(next(), Some((FrameType::Stdout, MAX_PAYLOAD_LEN)));
            assert_eq!(next(), Some((FrameType::Data, 0)));
            assert_eq!(next(), None);
        }
    }

    fn asked(frames: &[(FrameType, Vec<u8>)]) -> Option<Asked> {
        asked_with_window(frames).map(|(asked, window)| {
            assert_eq!(window, INITIAL_CREDIT);
            asked
        })
    }

    fn asked_with_window(frames: &[(FrameType, Vec<u8>)]) -> Option<(Asked, u32)> {
        let bytes = frames.iter().flat_map(|(kind, payload)| encode_frame(*kind, STREAM, payload).unwrap());
        let bytes: Vec<u8> = bytes.collect();
        let mut rest = &bytes[..];
        Asked::read(&mut Frames::new(), |buffer| io::Read::read(&mut rest, buffer))
    }

    #[test]
    fn a_worker_is_asked_for_one_thing_and_knows_the_unfinished_files_name() {
        let get = OpenKind::CpGet(CpOpen { path: "a".to_owned(), recursive: false });
        let open = CpPutOpen { path: "a".to_owned(), size_hint: None, mode: None, recursive: false };
        let put = |name: &str| Asked::Put { open: open.clone(), temporary: name.to_owned() };
        let clear = |name: &str, folder| Asked::Clear { temporary: name.to_owned(), folder };
        let name = ".gh-cp-01.tmp";
        let get_folder = OpenKind::CpGet(CpOpen { path: "a".to_owned(), recursive: true });
        let put_folder =
            Asked::Put { open: CpPutOpen { recursive: true, ..open.clone() }, temporary: name.to_owned() };
        let folders = [Asked::Open(get_folder), put_folder];
        for whole in [Asked::Open(get.clone()), put(name), clear(name, 0x1A4)].into_iter().chain(folders) {
            let frames = whole.frames().unwrap();
            assert_eq!(asked(&frames), Some(whole));
            assert_eq!(asked(&frames[..frames.len() - 1]), None);
        }
        // Each without what the other has.
        assert_eq!(asked(&Asked::Open(OpenKind::CpPut(open.clone())).frames().unwrap()), None);
        let named = put(name).frames().unwrap()[0].clone();
        assert_eq!(asked(&[named, Asked::Open(get).frames().unwrap()[0].clone()]), None);
        for name in ["file", r"..\file", ".gh-cp-01.tmp:x"] {
            assert_eq!(asked(&put(name).frames().unwrap()), None, "{name}");
            assert_eq!(asked(&clear(name, 4).frames().unwrap()), None, "{name}");
        }
    }

    #[test]
    fn a_worker_hears_of_a_window_first_and_only_if_it_isnt_the_usual_one() {
        assert_eq!(window_frame(INITIAL_CREDIT), None);
        let get = Asked::Open(OpenKind::CpGet(CpOpen { path: "a".to_owned(), recursive: false }));
        let window = window_frame(65_536).unwrap();
        let frames = [vec![window.clone()], get.frames().unwrap()].concat();
        assert_eq!(asked_with_window(&frames), Some((get, 65_536)));
        // It is said once, whole, and for something.
        assert_eq!(asked_with_window(&[vec![window.clone()], frames.clone()].concat()), None);
        assert_eq!(asked_with_window(&frames[..1]), None);
        assert_eq!(asked_with_window(&[(FrameType::Credit, vec![1; 3]), frames[1].clone()]), None);
    }

    #[test]
    fn a_window_that_no_stream_can_start_with_is_refused() {
        let get = Asked::Open(OpenKind::CpGet(CpOpen { path: "a".to_owned(), recursive: false }));
        let (kind, open) = get.frames().unwrap().remove(0);
        let read = |stream_id, window: u32| {
            let mut bytes =
                encode_frame(FrameType::Credit, stream_id, &CreditPayload(window).encode()).unwrap();
            bytes.extend(encode_frame(kind, STREAM, &open).unwrap());
            let mut rest = &bytes[..];
            Asked::read(&mut Frames::new(), |buffer| io::Read::read(&mut rest, buffer))
        };
        const LEAST: u32 = MAX_PAYLOAD_LEN as u32;
        for window in [LEAST, INITIAL_CREDIT, MAX_OUTSTANDING_CREDIT] {
            assert_eq!(read(STREAM, window), Some((get.clone(), window)));
            assert_eq!(read(STREAM + 1, window), None, "{window} of another stream");
        }
        for window in [0, 1, LEAST - 1, MAX_OUTSTANDING_CREDIT + 1, u32::MAX] {
            assert_eq!(read(STREAM, window), None, "{window}");
        }
    }

    #[test]
    fn a_folders_number_is_one_that_a_handle_can_have() {
        for number in [4, 0x1A4, 0x7FFF_FFFC] {
            assert_eq!(folder_number(&folder_payload(number)), Some(number));
        }
        // The last four stand for the process or the thread that asks, or for its token.
        for number in [0, 5, 0x8000_0000, 0x1_0000_0004, u64::MAX, u64::MAX - 1, u64::MAX - 3, u64::MAX - 5] {
            assert_eq!(folder_number(&folder_payload(number)), None, "{number:x}");
        }
        for payload in [&[][..], &[4], &[4, 0, 0, 0], &[4, 0, 0, 0, 0, 0, 0, 0, 0]] {
            assert_eq!(folder_number(payload), None);
        }
    }

    #[test]
    fn what_is_no_frame_is_an_error() {
        let read = |buffer: &mut [u8]| {
            buffer.fill(0xFF);
            Ok(buffer.len())
        };
        assert!(Frames::new().next(read).is_err());
    }
}
