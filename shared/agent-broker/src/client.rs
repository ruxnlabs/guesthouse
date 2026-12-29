//! One client's connection to `agent.sock`, which is good for one request.
//!
//! It has no stream before its OPEN is here, so one that connects and leaves again, or asks for nothing,
//! is nothing to the guest. A client that has to know what the guest can do says HELLO first. The answer holds
//! for its OPEN, as both the session with the guest and all connections to clients end together.
//!
//! What it sends waits in its socket while the guest has no room for more, and so would its CANCEL. That is
//! looked for there without reading the rest. A client that is stuck in the middle of a frame can only close
//! the connection, which says the same.

use crate::broker::{LOOK_FOR_CLIENT, Place, Shared};
use crate::mailbox::ClientSink;
use crate::patient::{Patient, write_all};
use crate::scheduler::StreamKey;
use guesthouse_agent_proto::{
    CLIENT_STREAM_ID, ExecError, ExecResult, Frame, FrameType, STREAM_CONTROL, read_frame, write_frame,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::ioctl_fionread;
use rustix::net::{RecvFlags, recv};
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
#[derive(PartialEq, Eq)]
enum Waiting {
    /// A valid CANCEL frame is among what waits.
    Cancel,
    /// Another frame that ends the stream is among it.
    End,
    /// The client may be stuck before the first byte of its next frame, which can be a CANCEL. Reading one of
    /// these makes room for that. In the middle of a frame there is no way to send one.
    WholeFrames,
    Other,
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
    while !left.is_empty() {
        match read_frame(&mut left) {
            Ok(frame) if ends_stream(&frame) => {
                return if is_cancel(&frame) { Waiting::Cancel } else { Waiting::End };
            }
            Ok(_) => {}
            Err(_) => return Waiting::Other,
        }
    }
    if read > 0 { Waiting::WholeFrames } else { Waiting::Other }
}

/// Whether the client closed its end, whatever it left behind to be read.
fn is_gone(stream: &UnixStream) -> bool {
    let mut client = [PollFd::new(stream, PollFlags::empty())];
    let at_once = Timespec { tv_sec: 0, tv_nsec: 0 };
    poll(&mut client, Some(&at_once)).is_ok_and(|_| {
        let ends = PollFlags::HUP | PollFlags::ERR;
        client[0].revents().intersects(ends)
    })
}
