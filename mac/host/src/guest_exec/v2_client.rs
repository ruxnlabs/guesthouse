// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Client protocol loop for `agent-v2.sock` broker connections (strict v2 only).

use crate::guest_exec::connect::{GuestConnector, GuestStream};
use crate::guest_exec::live::{LiveOutput, LiveWriter, NotWritten};
use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, V2FrameDecoder, decode_exec_result_v2, encode_open_v2};
use guesthouse_guest_exec::{
    BoundedStream, ExecError, ExecOpen, ExecResult, Frame, FrameType, MAX_PAYLOAD_LEN, OpenKind, encode_frame,
};
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(crate) const READ_PIECE: usize = MAX_PAYLOAD_LEN;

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

/// Runs one command strictly over the v2 broker socket and returns its `ExecResult`.
pub fn run_exec(
    connector: &dyn GuestConnector,
    command: ExecOpen,
    output: Output,
    options: &ExecOptions,
) -> ExecResult {
    let timeout = command.timeout_ms.map(Duration::from_millis);
    let open = match encode_open_v2(&OpenKind::Exec(command)) {
        Ok(open) => open,
        Err(error) => return ExecResult::failed(ExecError::StartFailed, error.to_string()),
    };
    let mut sink = match Sink::new(output, options) {
        Ok(sink) => sink,
        Err(error) => return ExecResult::failed(ExecError::StartFailed, error.to_string()),
    };
    let mut stream = match connector.connect() {
        Ok(stream) => stream,
        Err(error) => return ExecResult::failed(error.error, error.message),
    };
    let result = V2ExecClient::new(&mut *stream, &mut sink, options).run(&open, timeout);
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

pub(crate) enum Sink {
    Live(LiveOutput),
    Kept { stdout: BoundedStream, stderr: BoundedStream },
}

impl Sink {
    fn new(output: Output, options: &ExecOptions) -> io::Result<Self> {
        Ok(match output {
            Output::Live { stdout, stderr } => {
                Self::Live(LiveOutput::start(stdout, stderr, options.cancel.clone())?)
            }
            Output::Kept { limit } => {
                Self::Kept { stdout: BoundedStream::new(limit), stderr: BoundedStream::new(limit) }
            }
        })
    }

    pub(crate) fn write(
        &mut self,
        is_stderr: bool,
        bytes: Vec<u8>,
        until: Option<Instant>,
        look: Duration,
    ) -> Result<(), NotWritten> {
        match self {
            Self::Live(output) => output.write(is_stderr, bytes, until, look),
            Self::Kept { stdout, stderr } => {
                if is_stderr { stderr } else { stdout }.push(&bytes);
                Ok(())
            }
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

struct V2ExecClient<'a> {
    stream: &'a mut dyn GuestStream,
    sink: &'a mut Sink,
    options: &'a ExecOptions,
    decoder: V2FrameDecoder,
    read_buf: Vec<u8>,
    open_sent: bool,
    started: Instant,
    give_up: Option<Instant>,
    ending: Option<Ending>,
    deaf: Option<(String, Instant)>,
    output_gone: bool,
    saw_stdout: bool,
    saw_stderr: bool,
}

impl<'a> V2ExecClient<'a> {
    fn new(stream: &'a mut dyn GuestStream, sink: &'a mut Sink, options: &'a ExecOptions) -> Self {
        Self {
            stream,
            sink,
            options,
            decoder: V2FrameDecoder::new(),
            read_buf: vec![0; READ_PIECE],
            open_sent: false,
            started: Instant::now(),
            give_up: None,
            ending: None,
            deaf: None,
            output_gone: false,
            saw_stdout: false,
            saw_stderr: false,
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

    fn follow(&mut self) -> ExecResult {
        loop {
            if let Some(ending) = self.ending.as_ref().filter(|ending| Instant::now() >= ending.until) {
                let message = format!("{} The guest didn't confirm that it ended.", ending.message);
                return ExecResult::failed(ending.error, message);
            }
            if let Some((message, _)) = self.deaf.take_if(|(_, until)| Instant::now() >= *until) {
                return self.lost(message);
            }
            if self.cancelled() {
                self.end(ExecError::Cancelled, "It was cancelled.".into());
            } else if self.give_up.is_some_and(|give_up| Instant::now() >= give_up) {
                self.end(ExecError::Timeout, "The time was up, and the guest didn't say so.".into());
            }
            if let Some(result) = self.read_once() {
                return result;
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
                self.deaf = Some((error.to_string(), Instant::now() + self.options.timing.after_cancel));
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
            self.deaf = Some((error.to_string(), Instant::now() + self.options.timing.after_cancel));
        }
    }

    fn read_once(&mut self) -> Option<ExecResult> {
        let read = match self.stream.read(&mut self.read_buf) {
            Ok(0) => return Some(self.lost("The other end closed the connection.".into())),
            Ok(read) => read,
            Err(error) => {
                return match error.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => None,
                    _ => Some(self.lost(error.to_string())),
                };
            }
        };
        let mut cursor = 0usize;
        while cursor < read {
            let mut left = &self.read_buf[cursor..read];
            let frame_result = self.decoder.next_frame(&mut left);
            cursor = read - left.len();
            let frame = match frame_result {
                Ok(None) => return None,
                Ok(Some(frame)) => frame,
                Err(error) => return Some(self.lost(error.to_string())),
            };
            if let Some(result) = self.handle_frame(frame) {
                return Some(result);
            }
        }
        None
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
                let execution_evidenced = self.saw_stdout
                    || self.saw_stderr
                    || decoded.payload.duration_ms > 0
                    || !decoded.stdout.is_empty()
                    || !decoded.stderr.is_empty();
                let explicit_connection_lost = decoded.payload.error == Some(ExecError::ConnectionLost);
                if execution_evidenced && decoded.payload.error == Some(ExecError::AgentUnreachable) {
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
                Some(result)
            }
            FrameType::Hello | FrameType::Open | FrameType::Data | FrameType::Cancel => {
                Some(self.lost(format!("Unexpected {:?} frame on v2 exec stream.", frame.kind)))
            }
        }
    }

    fn take_output(&mut self, is_stderr: bool, bytes: Vec<u8>, send_cancel: bool) {
        if !self.output_gone
            && let Err(why) = self.sink.write(is_stderr, bytes, self.give_up, self.options.timing.look)
        {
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
                self.end(error, message);
            } else {
                self.record_ending_without_cancel(error, message);
            }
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
