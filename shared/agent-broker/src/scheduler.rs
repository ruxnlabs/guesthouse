use guesthouse_agent_proto::{Frame, MAX_PAYLOAD};
use std::collections::{HashMap, VecDeque};

/// What a frame takes beside its payload, so empty ones are bounded too.
const FRAME_COST: usize = 128;
/// What waits here of one stream: two frames of the biggest size, so one is there while the next is read.
const MOST_HELD: usize = 2 * (MAX_PAYLOAD + FRAME_COST);

/// What the broker itself knows a stream by, from its client's OPEN on. The guest never hears of it.
pub type StreamKey = u64;

struct StreamQueue {
    frames: VecDeque<Frame>,
    /// What `frames` take, with [`FRAME_COST`] for each.
    held: usize,
    send_window: u32,
    /// What the guest may still send.
    receive_window: u32,
    /// What its client has read since the last CREDIT went out.
    credit: u32,
    queued: bool,
    /// What the guest knows it by, once its OPEN was taken out.
    number: Option<u32>,
}

impl StreamQueue {
    fn new(window: u32) -> Self {
        let (send_window, receive_window) = (window, window);
        Self {
            frames: VecDeque::new(),
            held: 0,
            send_window,
            receive_window,
            credit: 0,
            queued: false,
            number: None,
        }
    }

    fn can_send(&self) -> bool {
        let fits = |front: &Frame| front.consumes_window().is_none_or(|cost| self.send_window >= cost);
        self.credit > 0 || self.frames.front().is_some_and(fits)
    }
}

/// Per-stream FIFO queues drained in round-robin order with per-stream byte credit.
/// Control frames (`OPEN`, `CREDIT`, `CANCEL`, `RESULT`, 0-byte `DATA` EOF) bypass
/// the byte send window so they are never starved by a paused data stream.
///
/// A stream gets its number as its first frame, the OPEN, is taken out. So the guest hears of all numbers, one after
/// another, and there are none that never went out. An agent that ends counts on that, as it says of the numbers after
/// the last one it knows that nothing was started for them. None is given twice, for the same reason.
pub struct RoundRobinQueue {
    streams: HashMap<StreamKey, StreamQueue>,
    /// The streams here that have a number.
    by_number: HashMap<u32, StreamKey>,
    /// `None` once all are given.
    pub(crate) next_number: Option<u32>,
    is_out_of_numbers: bool,
    ready: VecDeque<StreamKey>,
    /// The streams that the guest is still to hear the end of.
    cancelled: VecDeque<u32>,
    initial_window: u32,
}

impl RoundRobinQueue {
    pub fn new(initial_window: u32) -> Self {
        Self {
            streams: HashMap::new(),
            by_number: HashMap::new(),
            next_number: Some(1),
            is_out_of_numbers: false,
            ready: VecDeque::new(),
            cancelled: VecDeque::new(),
            initial_window,
        }
    }

    pub fn open_stream(&mut self, key: StreamKey) {
        self.streams.entry(key).or_insert_with(|| StreamQueue::new(self.initial_window));
    }

    /// Whether there is room for a frame of any size, or `None` if the stream isn't open. Without room, the
    /// client's next frame is to stay where it is: [`push`](Self::push) takes all that it is given.
    pub fn has_room(&self, key: StreamKey) -> Option<bool> {
        self.streams.get(&key).map(|entry| entry.held + MAX_PAYLOAD + FRAME_COST <= MOST_HELD)
    }

    /// Queues a frame, which gets its stream's number on the way out, or says that the stream isn't open, or not any
    /// more.
    pub fn push(&mut self, key: StreamKey, frame: Frame) -> bool {
        let Some(entry) = self.streams.get_mut(&key) else { return false };
        entry.held += frame.payload.len() + FRAME_COST;
        entry.frames.push_back(frame);
        self.mark_ready(key);
        true
    }

    pub fn add_credit(&mut self, key: StreamKey, bytes: u32) {
        if let Some(entry) = self.streams.get_mut(&key) {
            entry.send_window = entry.send_window.saturating_add(bytes);
        }
        self.mark_ready(key);
    }

    /// Takes `bytes` that the guest sent off what it may send, or says that they are more than that. `None` if
    /// the stream isn't open any more.
    pub fn receive(&mut self, key: StreamKey, bytes: u32) -> Option<bool> {
        let entry = self.streams.get_mut(&key)?;
        let left = entry.receive_window.checked_sub(bytes);
        entry.receive_window = left.unwrap_or(0);
        Some(left.is_some())
    }

    /// Lets the guest send that many bytes more. All that waits goes out in one CREDIT, and a stream that is
    /// over gets none, however late its client reads the last of it.
    pub fn grant(&mut self, key: StreamKey, bytes: u32) {
        let Some(entry) = self.streams.get_mut(&key) else { return };
        entry.credit = entry.credit.saturating_add(bytes);
        self.mark_ready(key);
    }

    /// Drops any unsent frames for the stream and removes its queue. Gives the number that it had.
    pub fn remove_stream(&mut self, key: StreamKey) -> Option<u32> {
        self.ready.retain(|&ready| ready != key);
        let number = self.streams.remove(&key)?.number?;
        self.by_number.remove(&number);
        Some(number)
    }

    /// Whether the guest may have heard of the stream, as its OPEN was taken out to be written.
    pub fn is_known(&self, key: StreamKey) -> bool {
        self.streams.get(&key).is_some_and(|stream| stream.number.is_some())
    }

    /// The stream that is here by the guest's number for it.
    pub fn find(&self, number: u32) -> Option<StreamKey> {
        self.by_number.get(&number).copied()
    }

    /// Whether a stream waits for a number and all are given. Nothing goes out any more then.
    pub fn is_out_of_numbers(&self) -> bool {
        self.is_out_of_numbers
    }

    /// Drops the stream with all that is unsent. If its OPEN went out, a CANCEL does too, and this is its number.
    pub fn cancel_stream(&mut self, key: StreamKey) -> Option<u32> {
        let number = self.remove_stream(key)?;
        self.cancelled.push_back(number);
        Some(number)
    }

    /// Drops all streams and all that waits.
    pub fn clear(&mut self) {
        *self = Self::new(self.initial_window);
    }

    pub fn pop_next(&mut self) -> Option<Frame> {
        if let Some(number) = self.cancelled.pop_front() {
            return Some(Frame::cancel(number));
        }
        let count = self.ready.len();
        for _ in 0..count {
            let key = self.ready.pop_front()?;
            let Some(entry) = self.streams.get_mut(&key) else { continue };
            entry.queued = false;
            if !entry.can_send() {
                continue;
            }
            let number = match entry.number.or(self.next_number) {
                Some(number) => number,
                None => {
                    self.is_out_of_numbers = true;
                    return None;
                }
            };
            if entry.number.is_none() {
                entry.number = Some(number);
                self.by_number.insert(number, key);
                self.next_number = number.checked_add(1);
            }
            let frame = if entry.credit > 0 {
                entry.receive_window = entry.receive_window.saturating_add(entry.credit);
                Frame::credit(number, std::mem::take(&mut entry.credit))
            } else {
                let frame = entry.frames.pop_front()?;
                entry.send_window -= frame.consumes_window().unwrap_or(0);
                entry.held -= frame.payload.len() + FRAME_COST;
                frame.with_stream_id(number)
            };
            self.mark_ready(key);
            return Some(frame);
        }
        None
    }

    pub fn is_empty(&self) -> bool {
        self.cancelled.is_empty() && self.streams.values().all(|s| s.frames.is_empty() && s.credit == 0)
    }

    fn mark_ready(&mut self, key: StreamKey) {
        let Some(entry) = self.streams.get_mut(&key) else { return };
        if !entry.queued && entry.can_send() {
            entry.queued = true;
            self.ready.push_back(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_agent_proto::FrameType;

    #[test]
    fn round_robin_prevents_large_stream_starving_small_stream() {
        let mut q = RoundRobinQueue::new(1024);
        q.open_stream(1);
        q.open_stream(2);
        q.push(1, Frame::new(FrameType::Data, 1, vec![1; 10]));
        q.push(1, Frame::new(FrameType::Data, 1, vec![2; 10]));
        q.push(1, Frame::new(FrameType::Data, 1, vec![3; 10]));
        q.push(2, Frame::new(FrameType::Open, 2, b"{}".to_vec()));
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert_eq!(q.pop_next().unwrap().stream_id, 2);
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert!(q.pop_next().is_none());
    }

    #[test]
    fn credit_stall_only_blocks_its_own_stream() {
        let mut q = RoundRobinQueue::new(8);
        q.open_stream(1);
        q.open_stream(2);
        q.push(1, Frame::new(FrameType::Data, 1, vec![1; 8]));
        q.push(1, Frame::new(FrameType::Data, 1, vec![2; 8]));
        q.push(2, Frame::new(FrameType::Data, 2, vec![9; 4]));
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert_eq!(q.pop_next().unwrap().stream_id, 2);
        assert!(q.pop_next().is_none());
        q.push(1, Frame::cancel(1));
        q.add_credit(1, 0);
        assert!(q.pop_next().is_none());
        q.add_credit(1, 8);
        assert_eq!(q.pop_next().unwrap().frame_type, FrameType::Data);
        assert_eq!(q.pop_next().unwrap().frame_type, FrameType::Cancel);
    }

    #[test]
    fn only_a_stream_whose_open_went_out_has_its_end_told() {
        let mut q = RoundRobinQueue::new(1024);
        for id in [1, 2] {
            q.open_stream(id);
            q.push(id, Frame::new(FrameType::Open, 1, b"{}".to_vec()));
            q.push(id, Frame::new(FrameType::Data, 1, vec![1; 10]));
        }
        assert_eq!(q.pop_next().unwrap().stream_id, 1);
        assert_eq!(q.cancel_stream(2), None);
        assert_eq!(q.cancel_stream(1), Some(1));
        assert!(!q.is_empty());
        assert_eq!(q.pop_next(), Some(Frame::cancel(1)));
        assert_eq!(q.pop_next(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn numbers_are_given_in_the_order_that_the_streams_go_out_and_each_once() {
        let mut q = RoundRobinQueue::new(1024);
        let open = |q: &mut RoundRobinQueue, key| {
            q.open_stream(key);
            q.push(key, Frame::new(FrameType::Open, 1, b"{}".to_vec()));
        };
        (10..15).for_each(|key| open(&mut q, key));
        assert_eq!((q.cancel_stream(10), q.cancel_stream(12)), (None, None));
        for (key, number) in [(11, 1), (13, 2), (14, 3)] {
            assert_eq!((q.is_known(key), q.find(number)), (false, None));
            assert_eq!(q.pop_next().unwrap().stream_id, number);
            assert_eq!((q.is_known(key), q.find(number)), (true, Some(key)));
        }
        assert_eq!(q.remove_stream(13), Some(2));
        assert_eq!(q.find(2), None);

        q.next_number = Some(u32::MAX);
        open(&mut q, 15);
        open(&mut q, 16);
        assert_eq!(q.pop_next().unwrap().stream_id, u32::MAX);
        assert!(!q.is_out_of_numbers());
        assert_eq!(q.pop_next(), None);
        assert!(q.is_out_of_numbers() && !q.is_known(16));
    }

    #[test]
    fn credit_waits_as_one_frame_and_for_nothing_else_of_its_stream() {
        let mut q = RoundRobinQueue::new(8);
        q.open_stream(1);
        q.push(1, Frame::new(FrameType::Data, 1, vec![1; 9]));
        assert_eq!(q.pop_next(), None);
        q.grant(1, 5);
        q.grant(1, 7);
        assert_eq!(q.pop_next(), Some(Frame::credit(1, 12)));
        assert_eq!(q.pop_next(), None);
        q.grant(1, 3);
        q.remove_stream(1);
        q.grant(1, 3);
        assert_eq!(q.pop_next(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn a_stream_that_was_never_opened_or_is_over_takes_nothing() {
        let mut q = RoundRobinQueue::new(1024);
        assert!(!q.push(1, Frame::data_eof(1)));
        q.open_stream(1);
        assert!(q.push(1, Frame::data_eof(1)));
        q.remove_stream(1);
        assert!(!q.push(1, Frame::data_eof(1)));
        assert_eq!(q.pop_next(), None);
    }

    #[test]
    fn a_stream_without_credit_has_room_for_two_frames_or_some_empty_ones() {
        let full = |stream_id| Frame::new(FrameType::Data, stream_id, vec![1; MAX_PAYLOAD]);
        let mut q = RoundRobinQueue::new(MAX_PAYLOAD as u32);
        assert_eq!(q.has_room(1), None);
        q.open_stream(1);
        q.open_stream(2);
        for has_room in [true, false] {
            assert!(q.push(1, full(1)));
            assert_eq!(q.has_room(1), Some(has_room));
        }
        assert_eq!(q.pop_next(), Some(full(1)));
        assert_eq!(q.has_room(1), Some(true));
        let empty = std::iter::from_fn(|| (q.has_room(2)?).then(|| q.push(2, Frame::data_eof(2)))).count();
        assert_eq!(empty, MAX_PAYLOAD / FRAME_COST + 2);
    }

    #[test]
    fn a_guest_may_send_its_window_and_what_went_out_as_credit() {
        let mut q = RoundRobinQueue::new(10);
        assert_eq!(q.receive(1, 1), None);
        q.open_stream(1);
        assert_eq!(q.receive(1, 10), Some(true));
        q.grant(1, 4);
        assert_eq!(q.pop_next(), Some(Frame::credit(1, 4)));
        assert_eq!(q.receive(1, 4), Some(true));
        q.grant(1, 4);
        assert_eq!(q.receive(1, 1), Some(false), "it can't know of that credit yet");
    }
}
