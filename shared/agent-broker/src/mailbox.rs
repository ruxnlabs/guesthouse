use guesthouse_agent_proto::{Frame, FrameType, HEADER_LEN, MAX_PAYLOAD, write_frame};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

/// No piece is longer, which is a frame of the biggest size.
const MOST_IN_PIECE: usize = HEADER_LEN + MAX_PAYLOAD;

/// Whole frames as they go to the client, in one write. Small ones share a piece, as a frame of its own would
/// take many times the room of the byte that may be all there is in it.
#[derive(Default)]
pub(crate) struct Piece {
    pub(crate) bytes: Vec<u8>,
    /// How much of the stream's window the frames took, which the guest gets back once they are written.
    pub(crate) credit: u32,
}

#[derive(Default)]
struct ClientMailbox {
    pieces: VecDeque<Piece>,
    /// The end of the file was here.
    is_whole: bool,
    closed: bool,
}

/// What waits for one client, so a slow reader never stalls other streams. The stream's window bounds it: the
/// guest only gets credit back for what is written.
#[derive(Default)]
pub(crate) struct ClientSink {
    mailbox: Mutex<ClientMailbox>,
    wake: Condvar,
    /// By when the client has to have read all of it. Without it, it may take its time.
    read_by: OnceLock<Instant>,
}

impl ClientSink {
    pub(crate) fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Queues a frame, unless the mailbox is closed.
    ///
    /// A frame without a payload costs its guest no credit, so nothing would bound how many wait here. Only
    /// the first empty DATA says something, which is that the file ends, and the others are left out.
    pub(crate) fn push(&self, frame: &Frame) {
        let mut mailbox = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        if mailbox.closed {
            return;
        }
        let credit = frame.consumes_window().unwrap_or(0);
        if credit == 0 && frame.frame_type.is_flow_controlled() {
            let ends_file = frame.frame_type == FrameType::Data;
            if !ends_file || std::mem::replace(&mut mailbox.is_whole, true) {
                return;
            }
        }
        let length = HEADER_LEN + frame.payload.len();
        if mailbox.pieces.back().is_none_or(|last| last.bytes.len() + length > MOST_IN_PIECE) {
            mailbox.pieces.push_back(Piece::default());
        }
        // Only a payload longer than one can be fails here, and such a frame was never read.
        if let Some(piece) = mailbox.pieces.back_mut()
            && write_frame(&mut piece.bytes, frame).is_ok()
        {
            piece.credit += credit;
        }
        self.wake.notify_one();
    }

    pub(crate) fn close(&self) {
        let mut guard = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        self.wake.notify_one();
    }

    /// Gives the client until then to read what is left and what still comes.
    pub(crate) fn has_to_be_read_by(&self, until: Instant) {
        let _ = self.read_by.set(until);
    }

    pub(crate) fn is_overdue(&self) -> bool {
        self.read_by.get().is_some_and(|until| Instant::now() >= *until)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.mailbox.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    pub(crate) fn pop_wait(&self) -> Option<Piece> {
        let mut guard = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(piece) = guard.pieces.pop_front() {
                return Some(piece);
            }
            if guard.closed {
                return None;
            }
            guard = self.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_agent_proto::read_frame;

    fn output(length: usize) -> Frame {
        Frame::new(FrameType::Stdout, 1, vec![b'x'; length])
    }

    #[test]
    fn small_frames_share_a_piece_and_come_out_as_they_were() {
        let sink = ClientSink::new();
        let frames = [output(1), output(2), output(MAX_PAYLOAD), output(3), Frame::data_eof(1)];
        frames.iter().for_each(|frame| sink.push(frame));
        sink.close();
        let pieces: Vec<_> = std::iter::from_fn(|| sink.pop_wait()).collect();
        assert_eq!(pieces.iter().map(|piece| piece.credit as usize).collect::<Vec<_>>(), [3, MAX_PAYLOAD, 3]);
        assert!(pieces.iter().all(|piece| piece.bytes.len() <= MOST_IN_PIECE));
        let bytes: Vec<u8> = pieces.into_iter().flat_map(|piece| piece.bytes).collect();
        let mut left = &bytes[..];
        assert!(frames.iter().all(|frame| read_frame(&mut left).unwrap() == *frame));
        assert!(left.is_empty());
    }

    #[test]
    fn what_says_nothing_is_left_out() {
        let sink = ClientSink::new();
        sink.push(&output(8));
        for _ in 0..1000 {
            sink.push(&output(0));
            sink.push(&Frame::data_eof(1));
        }
        sink.push(&Frame::new(FrameType::Result, 1, b"{}".to_vec()));
        let mailbox = sink.mailbox.lock().unwrap();
        let held: usize = mailbox.pieces.iter().map(|piece| piece.bytes.len()).sum();
        assert_eq!(held, 3 * HEADER_LEN + 8 + 2);
    }
}
