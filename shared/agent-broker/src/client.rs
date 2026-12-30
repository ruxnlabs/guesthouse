//! One client's connection to `agent.sock`, which is good for one request.
//!
//! It has no stream before its OPEN is here, so one that connects and leaves again, or asks for nothing,
//! is nothing to the guest. A client that has to know what the guest can do says HELLO first. The answer holds
//! for its OPEN, as both the session with the guest and all connections to clients end together.
//!
//! What it sends waits in its socket while the guest has no room for more, and so would its CANCEL. That is
//! looked for there without reading the rest, reading at most one complete leading frame when needed so room
//! opens up for a waiting or partial trailing frame.

use crate::broker::{LOOK_FOR_CLIENT, Place, Shared};
use crate::mailbox::ClientSink;
use crate::patient::{Patient, write_all};
use crate::scheduler::StreamKey;
use guesthouse_agent_proto::{
    CLIENT_STREAM_ID, ExecError, ExecResult, Frame, FrameType, STREAM_CONTROL, WireError, read_frame,
    write_frame,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::ioctl_fionread;
use rustix::net::{RecvFlags, recv};
use std::io::ErrorKind;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

/// Far more than the socket of a client holds by itself, which is about 200 KiB on Linux.
const MOST_AHEAD: usize = 4 * 1024 * 1024;

/// Goes on with the client on threads of its own. Without one to be had, the connection just closes.
pub(crate) fn handle_client(shared: &Arc<Shared>, mut stream: UnixStream) {
    let _ = stream.set_nonblocking(false);
    // A socket that is new takes the few bytes at once, so the next client isn't kept waiting.
    let Some(place) = Place::take(shared) else { return refuse(&mut stream, &ExecResult::busy()) };
    let shared = Arc::clone(shared);
    let _ = thread::Builder::new().spawn(move || serve(&shared, stream, place));
}

fn serve(shared: &Arc<Shared>, mut stream: UnixStream, place: Place) {
    let unreachable = ExecResult::failed(ExecError::AgentUnreachable, 0);
    let Some(open) = wait_for_open(shared, &stream) else {
        if shared.is_stopping() {
            refuse(&mut stream, &unreachable);
        }
        return;
    };
    let Ok(writer) = stream.try_clone() else { return refuse(&mut stream, &unreachable) };
    let (key, sink) = match shared.open_stream(open) {
        Ok(opened) => opened,
        Err(result) => return refuse(&mut stream, &result),
    };
    let (writer_shared, writer_sink) = (Arc::clone(shared), Arc::clone(&sink));
    let writing = thread::Builder::new().spawn(move || {
        pass_to_client(&writer_shared, key, &writer_sink, writer);
        // The connection is closed now, with which the other thread ends as well.
        drop(place);
    });
    let end = if writing.is_ok() { pass_to_guest(shared, key, &stream) } else { ClientEnd::Dropped };
    if end == ClientEnd::Cancelled {
        // Also for a RESULT that is here already: one that doesn't read it would keep its place for ever.
        let until = Instant::now() + shared.cancel_wait;
        sink.has_to_be_read_by(until);
        if let Some(number) = shared.cancel_stream_waiting(key) {
            wait_for_cancel_end(shared, number, &sink, &stream, until);
        }
    } else {
        shared.cancel_stream(key);
    }
}

/// Why [`pass_to_guest`] stopped forwarding frames from the client.
#[derive(PartialEq, Eq)]
enum ClientEnd {
    /// The client sent a valid CANCEL and may still be waiting for the guest's RESULT.
    Cancelled,
    /// The client left, broke the protocol, or the stream/session ended.
    Dropped,
}

pub(crate) fn wait_for_cancel_end(
    shared: &Shared,
    number: u32,
    sink: &ClientSink,
    stream: &UnixStream,
    until: Instant,
) {
    while !sink.is_closed() {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || shared.is_stopping() || is_gone(stream) {
            if shared.stop_waiting(number) {
                let _ = stream.shutdown(Shutdown::Both);
            }
            return;
        }
        let mut client = [PollFd::new(stream, PollFlags::empty())];
        if let Ok(time) = Timespec::try_from(left.min(LOOK_FOR_CLIENT)) {
            let _ = poll(&mut client, Some(&time));
        }
    }
    // Without a RESULT its writer closed it, as the client is gone. All that still waits for that one goes too, and
    // not only once the guest says something.
    shared.stop_waiting(number);
}

/// `None` if the client has something else to say, takes too long or left, or the broker ends. It may say HELLO
/// once: with more of them, and their answers left unread, it could hold its thread here for ever.
fn wait_for_open(shared: &Shared, stream: &UnixStream) -> Option<Frame> {
    let until = Instant::now() + shared.open_wait;
    let mut patient = Patient::new(stream, || Instant::now() < until && !shared.is_stopping()).ok()?;
    let mut frame = read_frame(&mut patient).ok()?;
    if frame.frame_type == FrameType::Hello && frame.stream_id == STREAM_CONTROL {
        let answer = Frame::json(FrameType::Hello, STREAM_CONTROL, &shared.agreed).ok()?;
        write_frame(&mut &*stream, &answer).ok()?;
        frame = read_frame(&mut patient).ok()?;
    }
    (frame.frame_type == FrameType::Open && frame.stream_id == CLIENT_STREAM_ID).then_some(frame)
}

pub(crate) fn refuse(stream: &mut UnixStream, result: &ExecResult) {
    if let Ok(frame) = Frame::json(FrameType::Result, CLIENT_STREAM_ID, result) {
        let _ = write_frame(stream, &frame);
    }
}

/// Closes the connection once the stream is over and all of it is with the client. A client that would still
/// send something finds that out by itself then, and nobody goes on reading what it has to say. One that doesn't
/// read has no hold on any of this once the session is over, or its time to do so after a CANCEL.
fn pass_to_client(shared: &Shared, key: StreamKey, sink: &ClientSink, stream: UnixStream) {
    while let Some(piece) = sink.pop_wait() {
        if write_all(&stream, &piece.bytes, || shared.may_read_on() && !sink.is_overdue()).is_err() {
            shared.cancel_stream(key);
            // It may wait for the RESULT of a stream that was cancelled before.
            sink.close();
            break;
        }
        if piece.credit > 0 {
            shared.grant(key, piece.credit);
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

/// Comes back when the stream is over, or its client left, asked for the end or broke the rules.
fn pass_to_guest(shared: &Shared, key: StreamKey, stream: &UnixStream) -> ClientEnd {
    let mut early = None;
    let mut saw_cancel = false;
    while let Some(frame) = early.take().or_else(|| read_frame(&mut &*stream).ok()) {
        if ends_stream(&frame) {
            return if is_cancel(&frame) { ClientEnd::Cancelled } else { ClientEnd::Dropped };
        }
        let is_over = || {
            let waiting = look_ahead(stream);
            if waiting == Waiting::Cancel {
                saw_cancel = true;
            }
            if early.is_none() && waiting == Waiting::WholeFrames {
                early = read_frame(&mut &*stream).ok();
            }
            matches!(waiting, Waiting::Cancel | Waiting::End) || is_gone(stream)
        };
        if frame.frame_type == FrameType::Data && !shared.enqueue_upstream(key, frame, is_over) {
            return if saw_cancel { ClientEnd::Cancelled } else { ClientEnd::Dropped };
        }
    }
    ClientEnd::Dropped
}

fn is_cancel(frame: &Frame) -> bool {
    frame.stream_id == CLIENT_STREAM_ID && frame.frame_type == FrameType::Cancel
}

/// Whether nothing goes on after this frame of a client's: a CANCEL, or one that breaks the rules. A second
/// OPEN does: the guest would end all streams for one whose number is in use.
fn ends_stream(frame: &Frame) -> bool {
    frame.stream_id != CLIENT_STREAM_ID || !matches!(frame.frame_type, FrameType::Data | FrameType::Credit)
}

/// What a client's socket holds that nobody has read yet.
#[derive(Debug, PartialEq, Eq)]
enum Waiting {
    /// A valid CANCEL frame is among what waits.
    Cancel,
    /// Another frame that ends the stream is among it.
    End,
    /// At least one complete frame is waiting ahead, optionally followed by a partial trailing frame. Reading
    /// one leading frame is safe and makes room for the rest of a blocked write or a following CANCEL.
    WholeFrames,
    Other,
}

fn is_incomplete_frame(err: &WireError) -> bool {
    matches!(err, WireError::Eof)
        || matches!(err, WireError::Io(io_err) if io_err.kind() == ErrorKind::UnexpectedEof)
}

/// Looks at that and leaves all of it there.
fn look_ahead(stream: &UnixStream) -> Waiting {
    /// What this takes is there once, however many clients wait.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(waiting) = ioctl_fionread(stream) else { return Waiting::Other };
    let mut ahead = vec![0; usize::try_from(waiting).unwrap_or(MOST_AHEAD).min(MOST_AHEAD)];
    let Ok((_, read)) = recv(stream, &mut ahead[..], RecvFlags::PEEK | RecvFlags::DONTWAIT) else {
        return Waiting::Other;
    };
    let mut left = &ahead[..read];
    let mut saw_whole_frame = false;
    while !left.is_empty() {
        match read_frame(&mut left) {
            Ok(frame) if ends_stream(&frame) => {
                return if is_cancel(&frame) { Waiting::Cancel } else { Waiting::End };
            }
            Ok(_) => saw_whole_frame = true,
            Err(ref err) if is_incomplete_frame(err) => {
                return if saw_whole_frame { Waiting::WholeFrames } else { Waiting::Other };
            }
            Err(_) => return Waiting::Other,
        }
    }
    if saw_whole_frame { Waiting::WholeFrames } else { Waiting::Other }
}

/// Whether the client closed its end, whatever it left behind to be read.
fn is_gone(stream: &UnixStream) -> bool {
    // On macOS, poll() only reports POLLHUP on Unix stream sockets when POLLIN is requested.
    let events = if cfg!(target_os = "macos") { PollFlags::IN } else { PollFlags::empty() };
    let mut client = [PollFd::new(stream, events)];
    let at_once = Timespec { tv_sec: 0, tv_nsec: 0 };
    poll(&mut client, Some(&at_once)).is_ok_and(|_| {
        let ends = PollFlags::HUP | PollFlags::ERR;
        client[0].revents().intersects(ends)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_agent_proto::HEADER_LEN;
    use std::io::Write;

    #[test]
    fn look_ahead_allows_read_ahead_with_partial_trailing_header_for_all_lengths() {
        let mut cancel_raw = Vec::new();
        write_frame(&mut cancel_raw, &Frame::cancel(CLIENT_STREAM_ID)).unwrap();
        assert_eq!(cancel_raw.len(), HEADER_LEN);

        // Complete DATA frame followed by 1..=8 bytes of a partial trailing CANCEL header:
        // reading one leading frame is safe and makes room for the rest of CANCEL.
        for partial_len in 1..HEADER_LEN {
            let (mut writer, reader) = UnixStream::pair().unwrap();
            write_frame(&mut writer, &Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![b'a'; 64])).unwrap();
            writer.write_all(&cancel_raw[..partial_len]).unwrap();
            assert_eq!(
                look_ahead(&reader),
                Waiting::WholeFrames,
                "expected WholeFrames for partial_len={partial_len}"
            );
        }

        // Complete DATA frame followed by a truncated DATA payload (header complete, body partial):
        // also incomplete, still has a whole leading frame.
        {
            let (mut writer, reader) = UnixStream::pair().unwrap();
            write_frame(&mut writer, &Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![b'a'; 64])).unwrap();
            let mut partial_data = Vec::new();
            write_frame(&mut partial_data, &Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![b'b'; 64]))
                .unwrap();
            writer.write_all(&partial_data[..HEADER_LEN + 10]).unwrap();
            assert_eq!(look_ahead(&reader), Waiting::WholeFrames);
        }

        // Only a partial header with no complete leading frame must NOT trigger read-ahead.
        for partial_len in 1..HEADER_LEN {
            let (mut writer, reader) = UnixStream::pair().unwrap();
            writer.write_all(&cancel_raw[..partial_len]).unwrap();
            assert_eq!(
                look_ahead(&reader),
                Waiting::Other,
                "no whole frame ahead for partial_len={partial_len}"
            );
        }

        // Complete DATA followed by a malformed frame header (unknown type 0xFF) stays Other.
        {
            let (mut writer, reader) = UnixStream::pair().unwrap();
            write_frame(&mut writer, &Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![b'a'; 32])).unwrap();
            writer.write_all(&[0, 0, 0, 0, 0xFF, 1, 0, 0, 0]).unwrap();
            assert_eq!(look_ahead(&reader), Waiting::Other);
        }

        // Complete DATA followed by a complete CANCEL still reports Cancel immediately.
        {
            let (mut writer, reader) = UnixStream::pair().unwrap();
            write_frame(&mut writer, &Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![b'a'; 32])).unwrap();
            writer.write_all(&cancel_raw).unwrap();
            assert_eq!(look_ahead(&reader), Waiting::Cancel);
        }
    }
}
