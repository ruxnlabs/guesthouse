//! Client protocol loop for `agent.sock` v2 broker connections (`WireMode::V2Broker`).
//!
//! Unlike wire v1 (`client.rs` and `copy.rs`), each client connection to `<run_dir>/agent.sock`
//! speaks directly on [`CLIENT_STREAM_ID`] (`1`) with no `HELLO` frame, but for a command that must not have
//! admin rights ([`super::promise`]):
//!
//! - The client sends `OPEN` (encoded via [`encode_open_v2`]) immediately on stream `1`.
//! - Any incoming `CREDIT` frame is ignored cleanly.
//! - On `CANCEL`, the broker forwards the guest's `RESULT` within its fixed cancel wait; socket EOF
//!   after sending `CANCEL` means the connection was lost or the wait expired before confirmation.
//!
//! Single-file copy (`cp_in` and `cp_out`) over v2 lives in [`super::v2_copy`].

use crate::guest_exec::client::{ExecOptions, Sink};
use crate::guest_exec::connect::{GuestStream, WireMode};
use crate::guest_exec::live::NotWritten;
use crate::guest_exec::stdin::{StdinPoll, StdinPump};
pub(crate) use crate::guest_exec::v2_copy::{
    run_cp_get_dir_v2, run_cp_get_v2, run_cp_put_dir_v2, run_cp_put_v2,
};
use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, V2FrameDecoder, decode_exec_result_v2, encode_open_v2};
use guesthouse_guest_exec::{
    ExecError, ExecResult, Frame, FrameType, MAX_PAYLOAD_LEN, MessageError, OpenKind, encode_frame,
    encode_open,
};
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const READ_PIECE: usize = MAX_PAYLOAD_LEN;
/// Between two looks at whether the broker read `OPEN` before streaming stdin.
const LOOK_FOR_BROKER: Duration = Duration::from_millis(1);
/// Short poll slice when both guest output and host stdin are idle.
const STDIN_IDLE_SLICE: Duration = Duration::from_millis(5);
/// How often we check whether the guest VM is running while waiting for the broker to read `OPEN`.
const OPEN_STALL_LOOKS: u32 = 5;
/// How long the remainder of a stdin `DATA` frame may take before `CANCEL` is sent behind it.
const STDIN_FRAME_WAIT: Duration = Duration::from_millis(500);
/// When the broker's end closed with a request in it that it never read, which Linux says with a reset and with
/// nothing else. So it is as long as nothing was sent but the OPEN: a broker that is over leaves those who just
/// connected to it like that.
pub(crate) const NOT_TAKEN: &str = "The guest's agent went away before it was asked.";

/// Encodes an `OPEN` payload for `mode` before connecting so oversized requests fail immediately.
pub(crate) fn encode_open_for_mode(mode: WireMode, open: &OpenKind) -> Result<Vec<u8>, MessageError> {
    match mode {
        WireMode::V1Direct => encode_open(open),
        WireMode::V2Broker => encode_open_v2(open),
    }
}

/// Runs one command over an already-connected `agent.sock` v2 stream.
pub(crate) fn run_exec_v2(
    stream: &mut dyn GuestStream,
    open: &[u8],
    timeout: Option<Duration>,
    stdin: &mut StdinPump,
    sink: &mut Sink,
    options: &ExecOptions,
) -> ExecResult {
    V2ExecClient::new(stream, stdin, sink, options).run(open, timeout)
}

pub(crate) struct Ending {
    pub(crate) error: ExecError,
    pub(crate) message: String,
    pub(crate) until: Instant,
}

pub(crate) enum FrameWriteError {
    Cancelled,
    Io(io::Error),
}

pub(crate) struct BoundedWrite<'a> {
    pub(crate) deadline: Instant,
    pub(crate) cancel: &'a AtomicBool,
    pub(crate) abort_on_cancel: bool,
    pub(crate) flush_after: bool,
    pub(crate) open_sent: Option<&'a mut bool>,
    pub(crate) started: Option<&'a mut Instant>,
}

pub(crate) fn write_all_bounded(
    stream: &mut dyn GuestStream,
    bytes: &[u8],
    mut opts: BoundedWrite<'_>,
) -> Result<(), FrameWriteError> {
    let is_cancelled = || opts.cancel.load(Ordering::Acquire);
    let mut left = bytes;
    while !left.is_empty() {
        if opts.abort_on_cancel && is_cancelled() {
            return Err(FrameWriteError::Cancelled);
        }
        match stream.write(left) {
            Ok(0) => {
                if opts.abort_on_cancel && is_cancelled() {
                    return Err(FrameWriteError::Cancelled);
                }
                return Err(FrameWriteError::Io(ErrorKind::WriteZero.into()));
            }
            Ok(written) => {
                if let Some(sent) = opts.open_sent.as_deref_mut()
                    && !*sent
                {
                    *sent = true;
                    if let Some(started_at) = opts.started.as_deref_mut() {
                        *started_at = Instant::now();
                    }
                }
                left = &left[written..];
                if opts.abort_on_cancel && !left.is_empty() && is_cancelled() {
                    return Err(FrameWriteError::Cancelled);
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if opts.abort_on_cancel && is_cancelled() {
                    return Err(FrameWriteError::Cancelled);
                }
                if Instant::now() >= opts.deadline {
                    return Err(FrameWriteError::Io(error));
                }
            }
            Err(error) => {
                if opts.abort_on_cancel && is_cancelled() {
                    return Err(FrameWriteError::Cancelled);
                }
                return Err(FrameWriteError::Io(error));
            }
        }
    }
    if opts.flush_after {
        loop {
            match stream.flush() {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => {
                    if opts.abort_on_cancel && is_cancelled() {
                        return Err(FrameWriteError::Cancelled);
                    }
                }
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if opts.abort_on_cancel && is_cancelled() {
                        return Err(FrameWriteError::Cancelled);
                    }
                    if Instant::now() >= opts.deadline {
                        return Err(FrameWriteError::Io(error));
                    }
                }
                Err(error) => {
                    if opts.abort_on_cancel && is_cancelled() {
                        return Err(FrameWriteError::Cancelled);
                    }
                    return Err(FrameWriteError::Io(error));
                }
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct OpenStall(Option<OpenLook>);

struct OpenLook {
    at: Instant,
    ran: bool,
    lasted: Duration,
}

impl OpenStall {
    fn is_over(&mut self, most: Duration, guest_runs: impl FnOnce() -> bool) -> bool {
        let look =
            self.0.get_or_insert_with(|| OpenLook { at: Instant::now(), ran: true, lasted: Duration::ZERO });
        let between = most / OPEN_STALL_LOOKS;
        if look.at.elapsed() >= between {
            let runs = guest_runs();
            if look.ran && runs {
                look.lasted += between;
            }
            (look.at, look.ran) = (Instant::now(), runs);
        }
        look.lasted >= most
    }
}

enum WriteStep {
    Drained,
    Blocked,
    Failed,
}

struct V2ExecClient<'a> {
    stream: &'a mut dyn GuestStream,
    stdin: &'a mut StdinPump,
    sink: &'a mut Sink,
    options: &'a ExecOptions,
    decoder: V2FrameDecoder,
    read_buf: Vec<u8>,
    read_pos: usize,
    read_len: usize,
    open_sent: bool,
    open_taken: bool,
    open_stall: OpenStall,
    started: Instant,
    give_up: Option<Instant>,
    ending: Option<Ending>,
    /// Cancelled or timed out in the middle of a stdin `DATA` frame; `CANCEL` goes out behind it.
    cancels_after_frame: bool,
    /// Why nothing more can be written, and when to give up waiting for RESULT. The deadline stays
    /// `None` while local live output is actively backpressured so a buffered RESULT is never lost
    /// behind a slow stdout writer (unless `ending` already requires immediate socket shutdown).
    deaf: Option<(String, Option<Instant>)>,
    output_gone: bool,
    saw_stdout: bool,
    saw_stderr: bool,
    out_buf: Vec<u8>,
    out_pos: usize,
    stdin_data_sent: bool,
    stdin_eof_queued: bool,
    stdin_eof_sent: bool,
    stdin_stopped: bool,
}

impl<'a> V2ExecClient<'a> {
    fn new(
        stream: &'a mut dyn GuestStream,
        stdin: &'a mut StdinPump,
        sink: &'a mut Sink,
        options: &'a ExecOptions,
    ) -> Self {
        let stdin_enabled = stdin.is_enabled();
        Self {
            stream,
            stdin,
            sink,
            options,
            decoder: V2FrameDecoder::new(),
            read_buf: vec![0; READ_PIECE],
            read_pos: 0,
            read_len: 0,
            open_sent: false,
            open_taken: false,
            open_stall: OpenStall::default(),
            started: Instant::now(),
            give_up: None,
            ending: None,
            cancels_after_frame: false,
            deaf: None,
            output_gone: false,
            saw_stdout: false,
            saw_stderr: false,
            out_buf: Vec::new(),
            out_pos: 0,
            stdin_data_sent: false,
            stdin_eof_queued: false,
            stdin_eof_sent: false,
            stdin_stopped: !stdin_enabled,
        }
    }

    fn run(mut self, open: &[u8], timeout: Option<Duration>) -> ExecResult {
        let mut result = match self.start(open) {
            Ok(()) => {
                let allowed = timeout.and_then(|t| t.checked_add(self.options.timing.late));
                self.give_up = allowed.and_then(|a| self.started.checked_add(a));
                self.follow()
            }
            Err(result) => result,
        };
        if result.duration_ms == 0 && self.open_sent {
            result.duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        }
        result
    }

    fn start(&mut self, open: &[u8]) -> Result<(), ExecResult> {
        if self.cancelled() {
            return Err(exec_cancelled_before_start());
        }
        let look = self.options.timing.look;
        self.stream.set_timeouts(look, look).map_err(|error| self.before_open_error(error))?;
        self.send_open(open)
    }

    fn send_open(&mut self, open: &[u8]) -> Result<(), ExecResult> {
        if self.cancelled() {
            return Err(exec_cancelled_before_start());
        }
        let bytes = encode_frame(FrameType::Open, CLIENT_STREAM_ID, open)
            .map_err(|error| ExecResult::failed(ExecError::StartFailed, error.to_string()))?;
        let deadline = Instant::now() + self.options.timing.write;
        match write_all_bounded(
            self.stream,
            &bytes,
            BoundedWrite {
                deadline,
                cancel: &self.options.cancel,
                abort_on_cancel: true,
                flush_after: true,
                open_sent: Some(&mut self.open_sent),
                started: Some(&mut self.started),
            },
        ) {
            Ok(()) => Ok(()),
            Err(FrameWriteError::Cancelled) => {
                if !self.open_sent {
                    Err(exec_cancelled_before_start())
                } else {
                    Err(ExecResult::failed(ExecError::Cancelled, "It was cancelled."))
                }
            }
            Err(FrameWriteError::Io(error)) => {
                if !self.open_sent {
                    Err(self.before_open_error(error))
                } else {
                    Err(ExecResult::failed(ExecError::ConnectionLost, error.to_string()))
                }
            }
        }
    }

    fn before_open_error(&self, error: io::Error) -> ExecResult {
        if !self.open_sent && self.cancelled() {
            exec_cancelled_before_start()
        } else {
            ExecResult::failed(ExecError::AgentUnreachable, error.to_string())
        }
    }

    fn has_buffered_read(&self) -> bool {
        self.read_pos < self.read_len
    }

    fn drain_live_output(&mut self) {
        if let Some(Err(why)) = self.sink.poll_written() {
            self.on_output_error(why, true);
        }
    }

    fn check_stdin_error(&mut self) -> bool {
        if !self.stdin_stopped
            && self.ending.is_none()
            && let Some(error) = self.stdin.take_error()
        {
            self.end_stream(ExecError::StartFailed, format!("Could not read standard input: {error}."));
            return true;
        }
        false
    }

    fn follow(&mut self) -> ExecResult {
        if !self.stdin.is_enabled() {
            return self.follow_output_only();
        }
        loop {
            self.drain_live_output();
            if let Some(result) = self.check_deadlines() {
                return result;
            }
            if self.check_stdin_error()
                && let Some(result) = self.check_deadlines()
            {
                return result;
            }
            let mut did_read = false;
            if !self.sink.is_writing() && (self.has_buffered_read() || self.stream.has_readable()) {
                did_read = true;
                if let Some(result) = self.read_step(!self.has_buffered_read()) {
                    return result;
                }
                self.drain_live_output();
                if let Some(result) = self.check_deadlines() {
                    return result;
                }
            }
            let finishing_frame = self.cancels_after_frame && self.deaf.is_none();
            if (self.stdin_stopped || self.ending.is_some() || self.deaf.is_some()) && !finishing_frame {
                if did_read {
                    continue;
                }
                if self.sink.is_writing() {
                    let slice = self.wait_budget().min(STDIN_IDLE_SLICE);
                    if !slice.is_zero() {
                        thread::sleep(slice);
                    }
                    continue;
                }
                if let Some(result) = self.read_step(true) {
                    return result;
                }
                continue;
            }
            // Wait until the broker has read OPEN before consuming host stdin so an untaken
            // connection reset retries cleanly without reading any bytes.
            if !finishing_frame && !self.is_open_taken() {
                if !did_read {
                    thread::sleep(LOOK_FOR_BROKER);
                }
                continue;
            }
            // 1. Flush any already-queued outgoing DATA frame (one step so reads and writes interleave).
            if self.out_pos < self.out_buf.len() {
                match self.try_write_outgoing() {
                    WriteStep::Drained => {
                        if self.stdin_stopped || self.ending.is_some() {
                            continue;
                        }
                    }
                    WriteStep::Failed => continue,
                    WriteStep::Blocked => {
                        self.drain_live_output();
                        if let Some(result) = self.check_deadlines() {
                            return result;
                        }
                        if self.check_stdin_error() {
                            continue;
                        }
                        if !self.sink.is_writing() && (self.has_buffered_read() || self.stream.has_readable())
                        {
                            if let Some(result) = self.read_step(!self.has_buffered_read()) {
                                return result;
                            }
                            continue;
                        }
                        if !did_read {
                            let want_read = !self.sink.is_writing();
                            let budget = self.wait_budget().min(STDIN_IDLE_SLICE);
                            if !self.stream.wait_ready(want_read, true, budget) {
                                if want_read {
                                    if let Some(result) = self.read_step(true) {
                                        return result;
                                    }
                                } else if !budget.is_zero() {
                                    thread::sleep(budget);
                                }
                            }
                        }
                        continue;
                    }
                }
            }
            if self.stdin_stopped || self.ending.is_some() {
                continue;
            }
            // 2. Pull the next stdin chunk (bounded to 1 frame in flight in `out_buf`).
            match self.stdin.poll_chunk(Duration::ZERO) {
                StdinPoll::Data(chunk) => {
                    if let Err(error) = self.queue_frame(FrameType::Data, &chunk) {
                        return self.lost(error.to_string());
                    }
                    let _ = self.try_write_outgoing();
                    continue;
                }
                StdinPoll::Eof => {
                    if let Err(error) = self.queue_frame(FrameType::Data, &[]) {
                        return self.lost(error.to_string());
                    }
                    self.stdin_eof_queued = true;
                    let _ = self.try_write_outgoing();
                    continue;
                }
                StdinPoll::Err(error) => {
                    self.end_stream(
                        ExecError::StartFailed,
                        format!("Could not read standard input: {error}."),
                    );
                    continue;
                }
                StdinPoll::Pending => {}
            }
            if did_read {
                continue;
            }
            // 3. Both sides idle: alternate brief waits on host stdin and guest socket.
            let slice = self.wait_budget().min(STDIN_IDLE_SLICE);
            match self.stdin.poll_chunk(slice) {
                StdinPoll::Data(chunk) => {
                    if let Err(error) = self.queue_frame(FrameType::Data, &chunk) {
                        return self.lost(error.to_string());
                    }
                    let _ = self.try_write_outgoing();
                    continue;
                }
                StdinPoll::Eof => {
                    if let Err(error) = self.queue_frame(FrameType::Data, &[]) {
                        return self.lost(error.to_string());
                    }
                    self.stdin_eof_queued = true;
                    let _ = self.try_write_outgoing();
                    continue;
                }
                StdinPoll::Err(error) => {
                    self.end_stream(
                        ExecError::StartFailed,
                        format!("Could not read standard input: {error}."),
                    );
                    continue;
                }
                StdinPoll::Pending => {}
            }
            self.drain_live_output();
            if let Some(result) = self.check_deadlines() {
                return result;
            }
            if self.sink.is_writing() {
                continue;
            }
            let slice = self.wait_budget().min(STDIN_IDLE_SLICE);
            if !self.stream.wait_ready(true, false, slice)
                && let Some(result) = self.read_step(true)
            {
                return result;
            }
        }
    }

    fn follow_output_only(&mut self) -> ExecResult {
        loop {
            if let Some(result) = self.check_deadlines() {
                return result;
            }
            if let Some(result) = self.read_once() {
                return result;
            }
        }
    }

    fn check_deadlines(&mut self) -> Option<ExecResult> {
        let now = Instant::now();
        if let Some(ending) = self.ending.as_ref().filter(|ending| now >= ending.until) {
            let message = format!("{} The guest didn't confirm that it ended.", ending.message);
            return Some(ExecResult::failed(ending.error, message));
        }
        if let Some((_, until)) = self.deaf.as_mut() {
            let immediate_abort = self.ending.is_some() && until.is_some_and(|u| now >= u);
            if immediate_abort {
                let (message, _) = self.deaf.take().unwrap();
                return Some(self.lost(message));
            }
            if !self.sink.is_writing() {
                let deadline = *until.get_or_insert_with(|| now + self.options.timing.after_cancel);
                if now >= deadline && !self.has_buffered_read() && !self.stream.has_readable() {
                    let (message, _) = self.deaf.take().unwrap();
                    return Some(self.lost(message));
                }
            }
        }
        if self.cancelled() {
            self.end_stream(ExecError::Cancelled, "It was cancelled.".into());
        } else if self.give_up.is_some_and(|give_up| now >= give_up) {
            self.end_stream(ExecError::Timeout, "The time was up, and the guest didn't say so.".into());
        }
        None
    }

    fn wait_budget(&self) -> Duration {
        let now = Instant::now();
        let mut budget = self.options.timing.look;
        let deaf_until = if !self.sink.is_writing() || self.ending.is_some() {
            self.deaf.as_ref().and_then(|(_, u)| *u)
        } else {
            None
        };
        for deadline in
            [self.ending.as_ref().map(|e| e.until), deaf_until, self.give_up].into_iter().flatten()
        {
            budget = budget.min(deadline.saturating_duration_since(now));
        }
        budget
    }

    fn is_open_taken(&mut self) -> bool {
        if self.open_taken {
            return true;
        }
        self.open_taken = self.stream.is_all_taken();
        if self.open_taken {
            self.open_stall = OpenStall::default();
        } else if self.deaf.is_none()
            && self.open_stall.is_over(self.options.timing.write, || self.stream.guest_runs())
        {
            self.stdin_stopped = true;
            self.mark_deaf("The guest's agent didn't take the request in time.".into());
        }
        self.open_taken
    }

    fn queue_frame(&mut self, kind: FrameType, payload: &[u8]) -> io::Result<()> {
        self.out_buf = encode_frame(kind, CLIENT_STREAM_ID, payload).map_err(io::Error::other)?;
        self.out_pos = 0;
        Ok(())
    }

    fn is_ending_over(&self) -> bool {
        self.ending.as_ref().is_some_and(|ending| Instant::now() >= ending.until)
    }

    fn try_write_outgoing(&mut self) -> WriteStep {
        let mut wrote_any = false;
        while self.out_pos < self.out_buf.len() {
            if self.is_ending_over()
                || (self.ending.is_none()
                    && (self.cancelled() || self.give_up.is_some_and(|give_up| Instant::now() >= give_up)))
            {
                return WriteStep::Blocked;
            }
            if wrote_any && !self.sink.is_writing() && self.stream.has_readable() {
                return WriteStep::Blocked;
            }
            if !self.stream.is_writable() {
                return WriteStep::Blocked;
            }
            match self.stream.write(&self.out_buf[self.out_pos..]) {
                Ok(0) => {
                    if self.cancelled() && self.ending.is_none() {
                        return WriteStep::Blocked;
                    }
                    self.cancels_after_frame = false;
                    self.stdin_stopped = true;
                    self.mark_deaf(io::Error::from(ErrorKind::WriteZero).to_string());
                    return WriteStep::Failed;
                }
                Ok(written) => {
                    self.out_pos += written;
                    self.stdin_data_sent = true;
                    wrote_any = true;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return WriteStep::Blocked;
                }
                Err(error) => {
                    if self.cancelled() && self.ending.is_none() {
                        return WriteStep::Blocked;
                    }
                    self.cancels_after_frame = false;
                    self.stdin_stopped = true;
                    self.mark_deaf(error.to_string());
                    return WriteStep::Failed;
                }
            }
        }
        self.out_buf.clear();
        self.out_pos = 0;
        if self.stdin_eof_queued {
            self.stdin_eof_sent = true;
            self.stdin_stopped = true;
            let _ = self.stream.flush();
        }
        if std::mem::take(&mut self.cancels_after_frame) && !self.is_ending_over() {
            let until = Instant::now() + self.options.timing.after_cancel;
            self.ending.iter_mut().for_each(|ending| ending.until = until);
            self.tell_cancel();
        }
        WriteStep::Drained
    }

    fn mark_deaf(&mut self, message: String) {
        self.out_buf.clear();
        self.out_pos = 0;
        self.stdin_eof_queued = false;
        self.open_stall = OpenStall::default();
        if self.deaf.is_none() {
            let until = (!self.sink.is_writing()).then(|| Instant::now() + self.options.timing.after_cancel);
            self.deaf = Some((message, until));
        }
    }

    fn end_stream(&mut self, error: ExecError, message: String) {
        self.stdin_stopped = true;
        self.stdin_eof_queued = false;
        if self.ending.is_some() {
            return;
        }
        if self.out_pos == 0 {
            self.out_buf.clear();
            self.end(error, message);
        } else {
            // Nothing can be said in the middle of a frame. If its rest doesn't go out in time,
            // the connection is closed here, and nobody confirms the end.
            let until = Instant::now() + self.options.stdin_frame_wait.unwrap_or(STDIN_FRAME_WAIT);
            self.ending = Some(Ending { error, message, until });
            self.cancels_after_frame = true;
        }
    }

    fn has_output(&self) -> bool {
        self.saw_stdout || self.saw_stderr
    }

    fn cancelled(&self) -> bool {
        self.options.cancel.load(Ordering::Acquire)
    }

    fn end(&mut self, error: ExecError, message: String) {
        if self.ending.is_some() {
            return;
        }
        let until = Instant::now() + self.options.timing.after_cancel;
        self.ending = Some(Ending { error, message, until });
        if self.open_sent {
            self.tell_cancel();
        }
    }

    fn record_ending_without_cancel(&mut self, error: ExecError, message: String) {
        if self.ending.is_none() {
            let until = Instant::now() + self.options.timing.after_cancel;
            self.ending = Some(Ending { error, message, until });
        }
    }

    fn tell_cancel(&mut self) {
        if self.deaf.is_some() {
            return;
        }
        let bytes = match encode_frame(FrameType::Cancel, CLIENT_STREAM_ID, &[]) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.deaf =
                    Some((error.to_string(), Some(Instant::now() + self.options.timing.after_cancel)));
                return;
            }
        };
        let budget = self.options.timing.write.min(self.options.timing.after_cancel);
        let deadline = Instant::now() + budget;
        if let Err(FrameWriteError::Io(error)) = write_all_bounded(
            self.stream,
            &bytes,
            BoundedWrite {
                deadline,
                cancel: &self.options.cancel,
                abort_on_cancel: false,
                flush_after: true,
                open_sent: None,
                started: None,
            },
        ) {
            self.deaf = Some((error.to_string(), Some(Instant::now() + self.options.timing.after_cancel)));
        }
    }

    fn read_once(&mut self) -> Option<ExecResult> {
        self.read_step(true)
    }

    /// Decodes buffered incoming frames (stopping as soon as an async live write starts) and
    /// optionally performs at most one `stream.read()` when the buffer needs more bytes.
    fn read_step(&mut self, mut allow_io: bool) -> Option<ExecResult> {
        loop {
            if self.sink.is_writing() {
                return None;
            }
            while self.read_pos < self.read_len {
                let mut left = &self.read_buf[self.read_pos..self.read_len];
                let frame_result = self.decoder.next_frame(&mut left);
                self.read_pos = self.read_len - left.len();
                if self.read_pos == self.read_len {
                    self.read_pos = 0;
                    self.read_len = 0;
                }
                let frame = match frame_result {
                    Ok(None) => break,
                    Ok(Some(frame)) => frame,
                    Err(error) => return Some(self.lost(error.to_string())),
                };
                if let Some(result) = self.handle_frame(frame) {
                    return Some(result);
                }
                if self.sink.is_writing() {
                    return None;
                }
            }
            if !allow_io {
                return None;
            }
            allow_io = false;
            match self.stream.read(&mut self.read_buf) {
                Ok(0) => return Some(self.lost("The other end closed the connection.".into())),
                Ok(read) => {
                    self.read_pos = 0;
                    self.read_len = read;
                }
                Err(error) => {
                    return match error.kind() {
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => None,
                        ErrorKind::ConnectionReset
                            if self.ending.is_none() && !self.has_output() && !self.stdin_data_sent =>
                        {
                            Some(ExecResult::failed(ExecError::AgentUnreachable, NOT_TAKEN))
                        }
                        _ => Some(self.lost(error.to_string())),
                    };
                }
            }
        }
    }

    fn handle_frame(&mut self, frame: Frame) -> Option<ExecResult> {
        if frame.stream_id != CLIENT_STREAM_ID {
            let message =
                format!("Unexpected frame for stream {} (expected {}).", frame.stream_id, CLIENT_STREAM_ID);
            return Some(self.lost(message));
        }
        match frame.kind {
            FrameType::Stdout => {
                if !frame.payload.is_empty() {
                    self.saw_stdout = true;
                    self.take_output(false, frame.payload, true);
                }
                None
            }
            FrameType::Stderr => {
                if !frame.payload.is_empty() {
                    self.saw_stderr = true;
                    self.take_output(true, frame.payload, true);
                }
                None
            }
            FrameType::Credit => None,
            FrameType::Result => {
                let mut decoded = match decode_exec_result_v2(&frame.payload) {
                    Ok(decoded) => decoded,
                    Err(error) => return Some(self.lost(error.to_string())),
                };
                let output_or_stream_evidenced = self.saw_stdout
                    || self.saw_stderr
                    || !decoded.stdout.is_empty()
                    || !decoded.stderr.is_empty()
                    || !self.stdin.can_rewind();
                let explicit_connection_lost = decoded.payload.error == Some(ExecError::ConnectionLost);
                // Guest pre-start refusals (such as NoDesktopSession) may carry a non-zero
                // duration_ms from session discovery, so only AgentUnreachable uses duration_ms as
                // execution evidence while other retryable errors check output / streamed input.
                let unreachable_after_run = decoded.payload.error == Some(ExecError::AgentUnreachable)
                    && (output_or_stream_evidenced || decoded.payload.duration_ms > 0);
                let retryable_after_output = output_or_stream_evidenced
                    && matches!(
                        decoded.payload.error,
                        Some(ExecError::NoDesktopSession | ExecError::VmNotRunning | ExecError::Busy)
                    );
                if unreachable_after_run || retryable_after_output {
                    decoded.payload.error = Some(ExecError::ConnectionLost);
                    decoded.payload.exit_code = None;
                }
                if !decoded.stdout.is_empty() && !self.saw_stdout {
                    self.saw_stdout = true;
                    self.take_output(false, decoded.stdout.into_bytes(), false);
                }
                if !decoded.stderr.is_empty() && !self.saw_stderr {
                    self.saw_stderr = true;
                    self.take_output(true, decoded.stderr.into_bytes(), false);
                }
                let mut said = ExecResult::from_guest(decoded.payload);
                said.truncated |= decoded.truncated;
                let Some(ending) = self.ending.take() else { return Some(said) };
                if explicit_connection_lost {
                    return Some(said);
                }
                let mut result = ExecResult::failed(ending.error, ending.message);
                result.duration_ms = said.duration_ms;
                result.killed_children = said.killed_children;
                result.truncated |= said.truncated;
                result.take_lens_from(&mut said);
                Some(result)
            }
            FrameType::Hello | FrameType::Open | FrameType::Data | FrameType::Cancel => {
                Some(self.lost(format!("Unexpected {:?} frame on v2 exec stream.", frame.kind)))
            }
        }
    }

    fn take_output(&mut self, is_stderr: bool, bytes: Vec<u8>, send_cancel: bool) {
        if self.output_gone {
            return;
        }
        let outcome = if send_cancel && self.stdin.is_enabled() {
            self.sink.start_write(is_stderr, bytes, self.give_up)
        } else {
            self.sink.write(is_stderr, bytes, self.give_up, self.options.timing.look)
        };
        if let Err(why) = outcome {
            self.on_output_error(why, send_cancel);
        }
    }

    fn on_output_error(&mut self, why: NotWritten, send_cancel: bool) {
        if self.output_gone {
            return;
        }
        self.output_gone = true;
        let (error, message) = match why {
            NotWritten::Cancelled => (ExecError::Cancelled, "It was cancelled.".into()),
            NotWritten::TimeUp => {
                (ExecError::Timeout, "The time was up, and its output couldn't be written.".into())
            }
            NotWritten::Failed(error) => {
                (ExecError::Cancelled, format!("It was ended, as its output can't be written: {error}."))
            }
        };
        if send_cancel {
            self.end_stream(error, message);
        } else {
            self.record_ending_without_cancel(error, message);
        }
    }

    fn lost(&mut self, message: String) -> ExecResult {
        if let Some(ending) = self.ending.take() {
            let message =
                format!("{} The connection was lost before the guest confirmed it.", ending.message);
            return ExecResult::failed(ending.error, message);
        }
        if self.cancelled() {
            if !self.open_sent {
                return exec_cancelled_before_start();
            }
            return ExecResult::failed(
                ExecError::Cancelled,
                "It was cancelled. The connection was lost before the guest confirmed it.",
            );
        }
        let error = if self.open_sent { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
        ExecResult::failed(error, message)
    }
}

pub(crate) fn exec_cancelled_before_start() -> ExecResult {
    ExecResult::failed(ExecError::Cancelled, "Nothing was started.")
}
