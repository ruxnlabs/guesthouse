// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Client protocol loop for `agent-v2.sock` broker connections (strict v2 only).

use crate::guest_exec::connect::{BackpressureEvent, GuestConnector, GuestStream, scan_backpressured_peer};
use crate::guest_exec::live::{LiveWriter, NotWritten, Sink};
use crate::guest_exec::promise::{ExecNegotiation, negotiate_exec_features};
use crate::guest_exec::stdin::{AsyncStdinReader, StdinPoll, StdinSource, StdinState};
use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, V2FrameDecoder, decode_exec_result_v2, encode_open_v2};
use guesthouse_guest_exec::{
    CreditPayload, ExecError, ExecOpen, ExecResult, Frame, FrameType, LensMode, LensOpen, MAX_PAYLOAD_LEN,
    OpenKind, encode_frame,
};
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(crate) const READ_PIECE: usize = MAX_PAYLOAD_LEN;
const STDIN_POLL_WAIT_CAP: Duration = Duration::from_millis(5);

/// Client timing budgets for v2 broker sessions.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub late: Duration,
    pub after_cancel: Duration,
    pub look: Duration,
    pub write: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            late: Duration::from_secs(5),
            after_cancel: Duration::from_secs(3),
            look: Duration::from_millis(50),
            write: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    pub cancel: Arc<AtomicBool>,
    pub timing: Timing,
}

/// Destination for guest command stdout/stderr.
pub enum Output {
    Live { stdout: LiveWriter, stderr: LiveWriter },
    Kept { limit: usize },
}

/// Runs one command strictly over the v2 broker socket without stdin.
pub fn run_exec(
    connector: &dyn GuestConnector,
    command: ExecOpen,
    output: Output,
    options: &ExecOptions,
) -> ExecResult {
    run_exec_with_stdin(connector, command, StdinSource::None, output, options)
}

/// Runs one command strictly over the v2 broker socket with optional binary stdin streaming.
pub fn run_exec_with_stdin(
    connector: &dyn GuestConnector,
    command: ExecOpen,
    stdin: StdinSource,
    output: Output,
    options: &ExecOptions,
) -> ExecResult {
    let timeout = command.timeout_ms.map(Duration::from_millis);
    let mut command = command;
    command.stdin = stdin.is_enabled();
    if matches!(command.lens, Some(LensOpen { mode: LensMode::Off, .. })) {
        command.lens = None;
    }
    if let Err(error) = encode_open_v2(&OpenKind::Exec(command.clone())) {
        return ExecResult::failed(ExecError::StartFailed, error.to_string());
    }
    let mut sink = match output {
        Output::Live { stdout, stderr } => match Sink::live(stdout, stderr, options.cancel.clone()) {
            Ok(sink) => sink,
            Err(error) => return ExecResult::failed(ExecError::StartFailed, error.to_string()),
        },
        Output::Kept { limit } => Sink::kept(limit),
    };
    let mut stream = match connector.connect() {
        Ok(stream) => stream,
        Err(error) => return ExecResult::failed(error.error, error.message),
    };
    if let Err(error) = stream.set_timeouts(options.timing.look, options.timing.look) {
        let _ = stream.shutdown_both();
        return ExecResult::failed(ExecError::AgentUnreachable, error.to_string());
    }
    let negotiated = negotiate_exec_features(&mut *stream, &mut command, &options.cancel, options.timing);
    let result = match negotiated {
        Ok(ExecNegotiation::Proceed) => match encode_open_v2(&OpenKind::Exec(command)) {
            Ok(open) => V2ExecClient::new(&mut *stream, &mut sink, options).run(&open, timeout, stdin),
            Err(error) => ExecResult::failed(ExecError::StartFailed, error.to_string()),
        },
        Ok(ExecNegotiation::OldBrokerDropLens) => {
            let _ = stream.shutdown_both();
            match connector.connect() {
                Ok(mut fresh) => {
                    let res = match encode_open_v2(&OpenKind::Exec(command)) {
                        Ok(open) => {
                            V2ExecClient::new(&mut *fresh, &mut sink, options).run(&open, timeout, stdin)
                        }
                        Err(error) => ExecResult::failed(ExecError::StartFailed, error.to_string()),
                    };
                    let _ = fresh.shutdown_both();
                    res
                }
                Err(error) => ExecResult::failed(error.error, error.message),
            }
        }
        Err(result) => result,
    };
    let _ = stream.shutdown_both();
    match sink {
        Sink::Live(output) => {
            output.close();
            result
        }
        Sink::Kept { stdout, stderr } => {
            let truncated = result.truncated;
            let mut result = result.with_output(stdout, stderr);
            result.truncated |= truncated;
            result
        }
    }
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
    let cancelled = || opts.abort_on_cancel && opts.cancel.load(Ordering::Acquire);
    let mut left = bytes;
    while !left.is_empty() {
        if cancelled() {
            return Err(FrameWriteError::Cancelled);
        }
        match stream.write(left) {
            Ok(0) => {
                return Err(if cancelled() {
                    FrameWriteError::Cancelled
                } else {
                    FrameWriteError::Io(ErrorKind::WriteZero.into())
                });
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
                if !left.is_empty() && cancelled() {
                    return Err(FrameWriteError::Cancelled);
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if cancelled() {
                    return Err(FrameWriteError::Cancelled);
                }
                if Instant::now() >= opts.deadline {
                    return Err(FrameWriteError::Io(error));
                }
            }
            Err(error) => {
                return Err(if cancelled() {
                    FrameWriteError::Cancelled
                } else {
                    FrameWriteError::Io(error)
                });
            }
        }
    }
    if opts.flush_after {
        loop {
            match stream.flush() {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::Interrupted => {
                    if cancelled() {
                        return Err(FrameWriteError::Cancelled);
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if cancelled() {
                        return Err(FrameWriteError::Cancelled);
                    }
                    if Instant::now() >= opts.deadline {
                        return Err(FrameWriteError::Io(e));
                    }
                }
                Err(e) => {
                    return Err(if cancelled() {
                        FrameWriteError::Cancelled
                    } else {
                        FrameWriteError::Io(e)
                    });
                }
            }
        }
    }
    Ok(())
}

enum ReadOutcome {
    Result(ExecResult),
    Read,
    Idle,
}

struct V2ExecClient<'a> {
    stream: &'a mut dyn GuestStream,
    sink: &'a mut Sink,
    options: &'a ExecOptions,
    decoder: V2FrameDecoder,
    read_buf: Vec<u8>,
    read_pos: usize,
    read_len: usize,
    open_sent: bool,
    started: Instant,
    give_up: Option<Instant>,
    ending: Option<Ending>,
    deaf: Option<(String, Option<Instant>)>,
    error_drain_deadline: Option<Instant>,
    output_gone: bool,
    pending_output: Option<(bool, Vec<u8>)>,
    saw_stdout: bool,
    saw_stderr: bool,
    saw_credit: bool,
    stdin: Option<StdinState>,
}

impl<'a> V2ExecClient<'a> {
    fn new(stream: &'a mut dyn GuestStream, sink: &'a mut Sink, options: &'a ExecOptions) -> Self {
        Self {
            stream,
            sink,
            options,
            decoder: V2FrameDecoder::new(),
            read_buf: vec![0; READ_PIECE],
            read_pos: 0,
            read_len: 0,
            open_sent: false,
            started: Instant::now(),
            give_up: None,
            ending: None,
            deaf: None,
            error_drain_deadline: None,
            output_gone: false,
            pending_output: None,
            saw_stdout: false,
            saw_stderr: false,
            saw_credit: false,
            stdin: None,
        }
    }

    fn run(mut self, open: &[u8], timeout: Option<Duration>, stdin: StdinSource) -> ExecResult {
        let mut result = match self.start(open, stdin) {
            Ok(()) => {
                let allowed = timeout.and_then(|t| t.checked_add(self.options.timing.late));
                self.give_up = allowed.and_then(|a| self.started.checked_add(a));
                self.follow()
            }
            Err(result) => result,
        };
        self.abandon_stdin();
        if result.duration_ms == 0 && self.open_sent {
            result.duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        }
        result
    }

    fn start(&mut self, open: &[u8], stdin: StdinSource) -> Result<(), ExecResult> {
        if self.cancelled() {
            return Err(exec_cancelled_before_start());
        }
        let look = self.options.timing.look;
        self.stream.set_timeouts(look, look).map_err(|error| self.before_open_error(error))?;
        let use_stdin = stdin.is_enabled();
        self.send_open(open)?;
        if use_stdin {
            if self.cancelled() {
                self.end(ExecError::Cancelled, "It was cancelled.".into());
            } else {
                match AsyncStdinReader::start(stdin) {
                    Ok(Some(reader)) => self.stdin = Some(StdinState::new(reader)),
                    Ok(None) => {}
                    Err(error) => {
                        self.end(ExecError::StartFailed, format!("Could not start stdin reader: {error}."));
                    }
                }
            }
        }
        Ok(())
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

    fn follow(&mut self) -> ExecResult {
        loop {
            self.pump_output();
            if let Some(result) = self.check_deadlines() {
                self.abandon_stdin();
                return result;
            }
            if self.ending.is_none()
                && let Some(err) = self.take_stdin_error()
            {
                self.end(ExecError::StartFailed, format!("Could not read standard input: {err}."));
            }
            if self.cancelled() {
                self.end(ExecError::Cancelled, "It was cancelled.".into());
            } else if self.give_up.is_some_and(|give_up| Instant::now() >= give_up) {
                self.end(ExecError::Timeout, "The time was up, and the guest didn't say so.".into());
            }
            if self.output_backpressured() {
                if let Some(result) = self.check_backpressured_peer() {
                    self.abandon_stdin();
                    return result;
                }
                let wait = self.options.timing.look.min(STDIN_POLL_WAIT_CAP);
                if !self.stdin_needs_work() || !self.step_stdin(wait) {
                    std::thread::sleep(wait);
                }
                continue;
            }
            self.error_drain_deadline = None;
            if !self.stdin_needs_work() {
                if let ReadOutcome::Result(result) = self.read_once() {
                    self.abandon_stdin();
                    return result;
                }
                continue;
            }

            let mut did_read = false;
            if self.has_buffered_read() || self.stream.has_readable() {
                match self.read_once() {
                    ReadOutcome::Result(result) => {
                        self.abandon_stdin();
                        return result;
                    }
                    ReadOutcome::Read => did_read = true,
                    ReadOutcome::Idle => {}
                }
                if self.output_backpressured()
                    || !self.stdin_needs_work()
                    || self.cancelled()
                    || self.give_up.is_some_and(|give_up| Instant::now() >= give_up)
                {
                    continue;
                }
            }

            let poll_wait =
                if did_read { Duration::ZERO } else { self.options.timing.look.min(STDIN_POLL_WAIT_CAP) };
            if self.step_stdin(poll_wait) || did_read {
                continue;
            }

            if self.cancelled() || self.give_up.is_some_and(|give_up| Instant::now() >= give_up) {
                continue;
            }
            if let ReadOutcome::Result(result) = self.read_once() {
                self.abandon_stdin();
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
            if self.ending.is_some() && until.is_some_and(|u| now >= u) {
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
        None
    }

    fn take_stdin_error(&self) -> Option<String> {
        self.stdin.as_ref().filter(|s| !s.write_closed).and_then(StdinState::take_error)
    }

    fn stdin_needs_work(&self) -> bool {
        self.ending.is_none()
            && self.deaf.is_none()
            && self.stdin.as_ref().is_some_and(|stdin| !stdin.eof_sent && !stdin.write_closed)
    }

    fn abandon_stdin(&mut self) -> bool {
        self.stdin.as_mut().is_some_and(StdinState::abandon)
    }

    fn mark_stdin_deaf(&mut self, message: String) {
        self.abandon_stdin();
        if self.deaf.is_none() {
            let until = (!self.sink.is_writing()).then(|| Instant::now() + self.options.timing.after_cancel);
            self.deaf = Some((message, until));
        }
    }

    fn step_stdin(&mut self, poll_wait: Duration) -> bool {
        let Some(stdin) = self.stdin.as_mut() else {
            return false;
        };
        if stdin.eof_sent || stdin.write_closed {
            return false;
        }
        if stdin.out_pos < stdin.out_buf.len() {
            return self.try_write_stdin_frame();
        }
        if stdin.pending_pos < stdin.pending.len() {
            if !self.queue_pending_stdin_chunk() {
                return true;
            }
            return self.try_write_stdin_frame();
        }
        if stdin.reader_eof {
            if !self.queue_stdin_eof() {
                return true;
            }
            return self.try_write_stdin_frame();
        }
        match stdin.reader.poll_chunk(poll_wait) {
            StdinPoll::Data(bytes) => {
                if bytes.is_empty() {
                    return true;
                }
                stdin.pending = bytes;
                stdin.pending_pos = 0;
                if !self.queue_pending_stdin_chunk() {
                    return true;
                }
                self.try_write_stdin_frame()
            }
            StdinPoll::Eof => {
                stdin.reader_eof = true;
                stdin.reader.abandon();
                if !self.queue_stdin_eof() {
                    return true;
                }
                self.try_write_stdin_frame()
            }
            StdinPoll::Err(error) => {
                self.end(ExecError::StartFailed, format!("Could not read standard input: {error}."));
                true
            }
            StdinPoll::Pending => false,
        }
    }

    fn queue_pending_stdin_chunk(&mut self) -> bool {
        let Some(stdin) = self.stdin.as_mut() else {
            return false;
        };
        let remaining = stdin.pending.len() - stdin.pending_pos;
        let take = remaining.min(MAX_PAYLOAD_LEN);
        let payload = &stdin.pending[stdin.pending_pos..stdin.pending_pos + take];
        let encoded = match encode_frame(FrameType::Data, CLIENT_STREAM_ID, payload) {
            Ok(encoded) => encoded,
            Err(error) => {
                self.mark_stdin_deaf(error.to_string());
                return false;
            }
        };
        stdin.pending_pos += take;
        if stdin.pending_pos == stdin.pending.len() {
            stdin.pending.clear();
            stdin.pending_pos = 0;
        }
        stdin.out_buf = encoded;
        stdin.out_pos = 0;
        true
    }

    fn queue_stdin_eof(&mut self) -> bool {
        let encoded = match encode_frame(FrameType::Data, CLIENT_STREAM_ID, &[]) {
            Ok(encoded) => encoded,
            Err(error) => {
                self.mark_stdin_deaf(error.to_string());
                return false;
            }
        };
        if let Some(stdin) = self.stdin.as_mut() {
            stdin.out_buf = encoded;
            stdin.out_pos = 0;
            stdin.eof_queued = true;
        }
        true
    }

    fn complete_stdin_frame(&mut self) {
        let eof_queued = {
            let Some(stdin) = self.stdin.as_mut() else {
                return;
            };
            stdin.out_buf.clear();
            stdin.out_pos = 0;
            if stdin.eof_queued {
                stdin.eof_sent = true;
                true
            } else {
                false
            }
        };
        if eof_queued {
            let flush_err = match self.stream.flush() {
                Ok(()) => None,
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) =>
                {
                    None
                }
                Err(error) => Some(error.to_string()),
            };
            if let Some(msg) = flush_err {
                self.mark_stdin_deaf(msg);
            }
        }
    }

    fn try_write_stdin_frame(&mut self) -> bool {
        let mut made_progress = false;
        loop {
            let frame_done = match self.stdin.as_ref() {
                Some(stdin) => stdin.out_pos >= stdin.out_buf.len(),
                None => return made_progress,
            };
            if frame_done {
                self.complete_stdin_frame();
                return true;
            }
            if self.cancelled() || self.give_up.is_some_and(|give_up| Instant::now() >= give_up) {
                return true;
            }
            if !self.stream.is_writable() {
                return made_progress;
            }
            let write_result = {
                let Some(stdin) = self.stdin.as_ref() else {
                    return made_progress;
                };
                self.stream.write(&stdin.out_buf[stdin.out_pos..])
            };
            match write_result {
                Ok(0) => {
                    self.mark_stdin_deaf(io::Error::from(ErrorKind::WriteZero).to_string());
                    return true;
                }
                Ok(written) => {
                    made_progress = true;
                    let completed = if let Some(stdin) = self.stdin.as_mut() {
                        stdin.out_pos += written;
                        stdin.out_pos >= stdin.out_buf.len()
                    } else {
                        return true;
                    };
                    if completed {
                        self.complete_stdin_frame();
                        return true;
                    }
                    if self.stream.has_readable() {
                        return true;
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return made_progress;
                }
                Err(error) => {
                    self.mark_stdin_deaf(error.to_string());
                    return true;
                }
            }
        }
    }

    fn cancelled(&self) -> bool {
        self.options.cancel.load(Ordering::Acquire)
    }

    fn end(&mut self, error: ExecError, message: String) {
        if self.ending.is_some() {
            return;
        }
        let mid_frame = self.abandon_stdin();
        let until = Instant::now() + self.options.timing.after_cancel;
        self.ending = Some(Ending { error, message, until });
        if self.open_sent {
            if mid_frame {
                if self.deaf.is_none() {
                    self.deaf = Some(("Write stalled during cancellation.".into(), Some(until)));
                }
                let _ = self.stream.shutdown_both();
            } else {
                self.tell_cancel();
            }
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

    fn output_backpressured(&self) -> bool {
        self.sink.is_writing() && self.pending_output.is_some()
    }

    fn check_backpressured_peer(&mut self) -> Option<ExecResult> {
        if self.decoder.held_len() > 0 {
            return None;
        }
        match scan_backpressured_peer(self.stream, &self.read_buf[self.read_pos..self.read_len]) {
            BackpressureEvent::None => None,
            BackpressureEvent::Credit => {
                self.saw_credit = true;
                None
            }
            BackpressureEvent::ErrorResult(frame) => {
                let deadline = *self
                    .error_drain_deadline
                    .get_or_insert_with(|| Instant::now() + self.options.timing.after_cancel);
                if Instant::now() < deadline {
                    return None;
                }
                self.output_gone = true;
                self.pending_output = None;
                self.error_drain_deadline = None;
                self.handle_frame(frame)
            }
            BackpressureEvent::Lost(msg) => Some(self.lost(msg)),
        }
    }

    fn has_buffered_read(&self) -> bool {
        self.read_pos < self.read_len
    }

    fn read_once(&mut self) -> ReadOutcome {
        if !self.has_buffered_read() {
            let read = match self.stream.read(&mut self.read_buf) {
                Ok(0) => {
                    return ReadOutcome::Result(self.lost("The other end closed the connection.".into()));
                }
                Ok(read) => read,
                Err(error) => {
                    return match error.kind() {
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => {
                            ReadOutcome::Idle
                        }
                        _ => ReadOutcome::Result(self.lost(error.to_string())),
                    };
                }
            };
            self.read_pos = 0;
            self.read_len = read;
        }
        while self.read_pos < self.read_len {
            if self.output_backpressured() {
                return ReadOutcome::Read;
            }
            let mut left = &self.read_buf[self.read_pos..self.read_len];
            let frame_result = self.decoder.next_frame(&mut left);
            self.read_pos = self.read_len - left.len();
            let frame = match frame_result {
                Ok(None) => return ReadOutcome::Read,
                Ok(Some(frame)) => frame,
                Err(error) => return ReadOutcome::Result(self.lost(error.to_string())),
            };
            if let Some(result) = self.handle_frame(frame) {
                return ReadOutcome::Result(result);
            }
        }
        ReadOutcome::Read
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
                    self.start_output_async(false, frame.payload);
                }
                None
            }
            FrameType::Stderr => {
                if !frame.payload.is_empty() {
                    self.saw_stderr = true;
                    self.start_output_async(true, frame.payload);
                }
                None
            }
            FrameType::Credit => {
                let credit = match CreditPayload::decode(&frame.payload) {
                    Ok(credit) => credit,
                    Err(error) => return Some(self.lost(error.to_string())),
                };
                if credit.0 == 0 {
                    return Some(self.lost("Invalid zero credit grant from broker.".into()));
                }
                self.saw_credit = true;
                None
            }
            FrameType::Result => {
                let mut decoded = match decode_exec_result_v2(&frame.payload) {
                    Ok(decoded) => decoded,
                    Err(error) => return Some(self.lost(error.to_string())),
                };
                let execution_evidenced = self.saw_stdout
                    || self.saw_stderr
                    || self.saw_credit
                    || decoded.payload.duration_ms > 0
                    || !decoded.stdout.is_empty()
                    || !decoded.stderr.is_empty();
                if execution_evidenced && decoded.payload.error == Some(ExecError::AgentUnreachable) {
                    decoded.payload.error = Some(ExecError::ConnectionLost);
                    decoded.payload.exit_code = None;
                }
                let had_ending = self.ending.is_some();
                let payload_errored = decoded.payload.error.is_some();
                let explicit_connection_lost = decoded.payload.error == Some(ExecError::ConnectionLost);
                let flush_until = if payload_errored || had_ending {
                    let cap = Instant::now() + self.options.timing.after_cancel;
                    Some(self.give_up.map_or(cap, |until| until.min(cap)))
                } else {
                    self.give_up
                };
                self.flush_live_output(flush_until);
                if !decoded.stdout.is_empty() && !self.saw_stdout {
                    self.saw_stdout = true;
                    self.take_output(false, decoded.stdout.into_bytes(), false, flush_until);
                }
                if !decoded.stderr.is_empty() && !self.saw_stderr {
                    self.saw_stderr = true;
                    self.take_output(true, decoded.stderr.into_bytes(), false, flush_until);
                }
                let mut said = ExecResult::from_guest(decoded.payload);
                said.truncated |= decoded.truncated;
                if payload_errored && !had_ending {
                    self.ending = None;
                    return Some(said);
                }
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

    fn note_output_failure(&mut self, why: NotWritten, send_cancel: bool) {
        self.output_gone = true;
        self.pending_output = None;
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
            self.end(error, message);
        } else {
            self.record_ending_without_cancel(error, message);
        }
    }

    fn pump_output(&mut self) {
        match self.sink.poll_written() {
            Some(Ok(())) => {
                if let Some((is_stderr, bytes)) = self.pending_output.take() {
                    self.start_output_async(is_stderr, bytes);
                }
            }
            Some(Err(why)) if !self.output_gone => self.note_output_failure(why, true),
            Some(Err(_)) | None => {}
        }
    }

    fn start_output_async(&mut self, is_stderr: bool, bytes: Vec<u8>) {
        if self.output_gone {
            return;
        }
        if self.sink.is_writing() {
            debug_assert!(self.pending_output.is_none());
            self.pending_output = Some((is_stderr, bytes));
            return;
        }
        if let Err(why) = self.sink.start_write(is_stderr, bytes, self.give_up) {
            self.note_output_failure(why, true);
        }
    }

    fn flush_live_output(&mut self, until: Option<Instant>) {
        if self.output_gone {
            self.pending_output = None;
            return;
        }
        if let Err(why) = self.sink.flush_pending(until, self.options.timing.look) {
            self.note_output_failure(why, false);
            return;
        }
        if let Some((is_stderr, bytes)) = self.pending_output.take() {
            self.take_output(is_stderr, bytes, false, until);
        }
    }

    fn take_output(&mut self, is_stderr: bool, bytes: Vec<u8>, send_cancel: bool, until: Option<Instant>) {
        if !self.output_gone
            && let Err(why) = self.sink.write(is_stderr, bytes, until, self.options.timing.look)
        {
            self.note_output_failure(why, send_cancel);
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

fn exec_cancelled_before_start() -> ExecResult {
    ExecResult::failed(ExecError::Cancelled, "Nothing was started.")
}
