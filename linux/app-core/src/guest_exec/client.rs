//! Runs one command in a guest over a connection of its own.
//!
//! One thread does all of it but the writing of live output, which [`live`](super::live) has one for.
//! A read waits a moment at most, and between two reads the client looks at its deadlines and at
//! whether the user pressed Ctrl+C. The guest is the one that ends a command whose time is up. The
//! client asks for it only when the guest is late, and gives up when that brings no answer either, so
//! it always comes back.

use crate::guest_exec::clock::{Time, Try, up_before_start};
use crate::guest_exec::connect::{
    AGENT_BACK_WITHIN, GuestConnector, GuestPathStyle, GuestStream, Patience, WireMode, ask_until_there,
};
use crate::guest_exec::live::{LiveOutput, LiveWriter, NotWritten};
use crate::guest_exec::promise::{
    BrokerPromiseOutcome, NO_LENS_SOCKET, NO_STDIN_SOCKET, Promises, ask_broker, knows_no_desktop,
    no_lens_socket, no_stdin_socket,
};
use crate::guest_exec::stdin::{StdinPump, StdinSource};
use crate::guest_exec::v2_client::{NOT_TAKEN, encode_open_for_mode, run_exec_v2};
use crate::random::random_bytes;
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    BoundedStream, ClientEvent, ClientSession, CreditPayload, CreditReturn, ExecError, ExecOpen, ExecResult,
    FrameDecoder, FrameType, Hello, LensMode, LensOpen, LostStream, OpenKind, ResultPayload, encode_frame,
};
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// A connection of the client's has one command on it.
const MAX_STREAMS: u32 = 1;
const READ_PIECE: usize = 64 * 1024;

/// How long the client waits for what.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// For the other end's HELLO.
    pub hello: Duration,
    /// Past the command's own time, for the guest to say that it was up.
    pub late: Duration,
    /// For the RESULT after a CANCEL.
    pub after_cancel: Duration,
    /// Between two looks at the clock and at Ctrl+C, while nothing comes.
    pub look: Duration,
    /// For the other end to take a frame.
    pub write: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            hello: Duration::from_secs(10),
            late: Duration::from_secs(5),
            after_cancel: Duration::from_secs(3),
            look: Duration::from_millis(50),
            write: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    /// Set by Ctrl+C.
    pub cancel: Arc<AtomicBool>,
    pub timing: Timing,
    /// How long to wait for the agent of a machine that is starting or on its way back, and for the desktop session
    /// if the command takes one. None of it counts as the command's time. Without it there is only the wait for an
    /// agent that makes way for another one.
    pub wait: Option<Duration>,
    /// When the command was asked for, which its time counts from. Without it that is when the client gets it.
    pub begun: Option<Instant>,
    /// Override for the remainder of a stdin `DATA` frame when cancelling over `agent.sock`.
    pub(crate) stdin_frame_wait: Option<Duration>,
}

/// Where the command's output goes.
pub enum Output {
    /// To these, byte for byte and as it comes. They have to be plain files and not `io::Stdout`: a
    /// write that nobody takes is left behind, and `io::Stdout` would wait for it as the process ends.
    Live { stdout: LiveWriter, stderr: LiveWriter },
    /// Into the result, at most this many bytes of each stream.
    Kept { limit: usize },
}

/// Runs the command and waits for its end. Every way it can go wrong is in the result. While the guest's agent
/// makes way for another one it waits for that, but not longer than the command may take. All that comes before the
/// command is part of its time, and the guest is told what is left of it. If the options say to wait for the agent,
/// that is none of it.
pub fn run_exec(
    connector: &dyn GuestConnector,
    command: ExecOpen,
    output: Output,
    options: &ExecOptions,
) -> ExecResult {
    run_exec_with_stdin(connector, command, StdinSource::None, output, options)
}

/// Same as [`run_exec`], optionally streaming standard input to the guest command over `agent.sock` v2.
pub fn run_exec_with_stdin(
    connector: &dyn GuestConnector,
    mut command: ExecOpen,
    mut stdin: StdinSource,
    output: Output,
    options: &ExecOptions,
) -> ExecResult {
    match stdin {
        StdinSource::None if command.stdin => stdin = StdinSource::Bytes(Arc::from([])),
        StdinSource::None => {}
        StdinSource::Bytes(_) | StdinSource::Fd(_) | StdinSource::Stream(_) => command.stdin = true,
    }
    if matches!(command.lens, Some(LensOpen { mode: LensMode::Off, .. })) {
        command.lens = None;
    }
    let mut stdin_pump = StdinPump::new(stdin);
    // Every command has it there, whatever the agent knows of the field.
    command.desktop &= connector.path_style() != GuestPathStyle::Windows;
    let (promises, unprivileged) = (Promises::of(&command), command.unprivileged);
    let time = Time::of(&command, options);
    let whole = OpenKind::Exec(command.clone());
    let mut sink = match Sink::new(output, options) {
        Ok(sink) => sink,
        Err(error) => return ExecResult::failed(ExecError::StartFailed, error.to_string()),
    };
    let patience =
        Patience::of(options.wait, time.left().map_or(AGENT_BACK_WITHIN, |left| left.min(AGENT_BACK_WITHIN)));
    let mut attempt = 0usize;
    let mut result = ask_until_there(connector, &options.cancel, patience, || {
        if attempt > 0 && !stdin_pump.rewind_for_retry() {
            return ExecResult::failed(
                ExecError::ConnectionLost,
                "The connection was lost after standard input began streaming, so the command cannot be retried without losing input.",
            );
        }
        attempt += 1;
        let initial_mode = connector.wire_mode();
        // Before anything is sent, so a command that is too long never bothers the guest.
        if let Err(error) = encode_open_for_mode(initial_mode, &whole) {
            return ExecResult::failed(ExecError::StartFailed, error.to_string());
        }
        let mut this_try = match Try::start(&command, initial_mode, time, &options.cancel) {
            Ok(this_try) => this_try,
            Err(result) => return result,
        };
        let connected = if unprivileged {
            connector.connect_unprivileged()
        } else if promises.stdin {
            connector.connect_v2(NO_STDIN_SOCKET)
        } else if promises.lens_on {
            connector.connect_v2(NO_LENS_SOCKET)
        } else {
            connector.connect()
        };
        let mut stream = match connected {
            Ok(stream) => stream,
            Err(error) => return this_try.end(ExecResult::failed(error.error, error.message)),
        };
        let wire_mode = connector.wire_mode();
        if wire_mode != initial_mode {
            if let Err(error) = encode_open_for_mode(wire_mode, &whole) {
                let _ = stream.shutdown_both();
                return this_try.end(ExecResult::failed(ExecError::StartFailed, error.to_string()));
            }
            this_try.set_mode(wire_mode);
        }
        let result = match wire_mode {
            WireMode::V1Direct if promises.desktop && !connector.knows_desktop() => knows_no_desktop(),
            WireMode::V1Direct if promises.stdin => no_stdin_socket(),
            WireMode::V1Direct if promises.lens_on => no_lens_socket(),
            WireMode::V1Direct => {
                if promises.lens_auto {
                    this_try.clear_lens();
                }
                Client::new(&mut *stream, &mut sink, options).run(&mut this_try)
            }
            WireMode::V2Broker => {
                // The word of an agent before this one is worth nothing.
                let promised = if promises.is_any() {
                    ask_broker(&mut *stream, promises, options)
                } else {
                    Ok(BrokerPromiseOutcome::Ready)
                };
                match promised {
                    Ok(BrokerPromiseOutcome::Ready) => match this_try.open() {
                        Ok((open, timeout)) => {
                            run_exec_v2(&mut *stream, &open, timeout, &mut stdin_pump, &mut sink, options)
                        }
                        Err(result) => result,
                    },
                    Ok(BrokerPromiseOutcome::DropLens) => {
                        this_try.clear_lens();
                        match this_try.open() {
                            Ok((open, timeout)) => {
                                run_exec_v2(&mut *stream, &open, timeout, &mut stdin_pump, &mut sink, options)
                            }
                            Err(result) => result,
                        }
                    }
                    Ok(BrokerPromiseOutcome::OldBrokerDropLens) => {
                        let _ = stream.shutdown_both();
                        this_try.clear_lens();
                        match connector.connect() {
                            // The broker ended meanwhile, and whoever answers in its place speaks another
                            // protocol. Nothing was sent, so a later try can ask it.
                            Ok(fresh) if connector.wire_mode() != WireMode::V2Broker => {
                                let _ = fresh.shutdown_both();
                                ExecResult::failed(ExecError::AgentUnreachable, NOT_TAKEN)
                            }
                            Ok(mut fresh) => {
                                let res = match this_try.open() {
                                    Ok((open, timeout)) => run_exec_v2(
                                        &mut *fresh,
                                        &open,
                                        timeout,
                                        &mut stdin_pump,
                                        &mut sink,
                                        options,
                                    ),
                                    Err(result) => result,
                                };
                                let _ = fresh.shutdown_both();
                                res
                            }
                            Err(error) => ExecResult::failed(error.error, error.message),
                        }
                    }
                    Err(result) => result,
                }
            }
        };
        // It may be gone already, and there is nothing left to say on it.
        let _ = stream.shutdown_both();
        this_try.end(result)
    });
    // If `--wait` expired while only a v1 transport ever appeared, report the documented refusal.
    if promises.stdin
        && result.error() == Some(ExecError::AgentUnreachable)
        && result.message.as_deref() == Some(NO_STDIN_SOCKET)
    {
        result = no_stdin_socket();
    }
    if promises.lens_on
        && result.error() == Some(ExecError::AgentUnreachable)
        && result.message.as_deref() == Some(NO_LENS_SOCKET)
    {
        result = no_lens_socket();
    }
    // Its last try may have ended right before the clock.
    if result.error() == Some(ExecError::AgentUnreachable) && time.left().is_some_and(|left| left.is_zero()) {
        result = up_before_start();
    }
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

    pub(crate) fn start_write(
        &mut self,
        is_stderr: bool,
        bytes: Vec<u8>,
        until: Option<Instant>,
    ) -> Result<(), NotWritten> {
        match self {
            Self::Live(output) => output.start_write(is_stderr, bytes, until),
            Self::Kept { stdout, stderr } => {
                if is_stderr { stderr } else { stdout }.push(&bytes);
                Ok(())
            }
        }
    }

    pub(crate) fn is_writing(&self) -> bool {
        match self {
            Self::Live(output) => output.is_writing(),
            Self::Kept { .. } => false,
        }
    }

    pub(crate) fn poll_written(&mut self) -> Option<Result<(), NotWritten>> {
        match self {
            Self::Live(output) => output.poll_written(),
            Self::Kept { .. } => None,
        }
    }
}

/// What the client itself wants the command ended for, and until when it waits for that.
struct Ending {
    error: ExecError,
    message: String,
    until: Instant,
}

struct Client<'a> {
    stream: &'a mut dyn GuestStream,
    sink: &'a mut Sink,
    options: &'a ExecOptions,
    decoder: FrameDecoder,
    session: ClientSession,
    to_give_back: CreditReturn,
    /// The command's stream, once a byte of its OPEN went out.
    stream_id: Option<u32>,
    started: Instant,
    /// When the client ends the command itself, as the guest should have by then.
    give_up: Option<Instant>,
    ending: Option<Ending>,
    /// Why nothing more can be sent, and until when a RESULT that was on its way already may come.
    deaf: Option<(String, Instant)>,
    /// Nobody takes the output any more.
    output_gone: bool,
}

impl<'a> Client<'a> {
    fn new(stream: &'a mut dyn GuestStream, sink: &'a mut Sink, options: &'a ExecOptions) -> Self {
        Self {
            stream,
            sink,
            options,
            decoder: FrameDecoder::new(),
            session: ClientSession::new(new_hello()),
            to_give_back: CreditReturn::default(),
            stream_id: None,
            started: Instant::now(),
            give_up: None,
            ending: None,
            deaf: None,
            output_gone: false,
        }
    }

    fn run(mut self, this_try: &mut Try) -> ExecResult {
        let mut result = match self.start(this_try) {
            Ok(timeout) => {
                // A time no clock reaches is none.
                let allowed = timeout.and_then(|timeout| timeout.checked_add(self.options.timing.late));
                self.give_up = allowed.and_then(|allowed| self.started.checked_add(allowed));
                self.follow()
            }
            Err(result) => result,
        };
        // The guest's own measure is the better one, and there isn't always one.
        if result.duration_ms == 0 && self.stream_id.is_some() {
            result.duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        }
        result
    }

    /// Up to the whole OPEN. Gives the time that it has in it.
    fn start(&mut self, this_try: &mut Try) -> Result<Option<Duration>, ExecResult> {
        if self.cancelled() {
            return Err(cancelled_before_start());
        }
        let Timing { hello, look, write, .. } = self.options.timing;
        self.stream.set_timeouts(look, write).map_err(|error| self.before_open_error(error))?;
        self.say_hello()?;
        let give_up = Instant::now() + hello;
        while self.session.peer().is_none() {
            if self.cancelled() {
                return Err(cancelled_before_start());
            }
            if Instant::now() >= give_up {
                let message = "The guest's agent didn't answer.";
                return Err(ExecResult::failed(ExecError::AgentUnreachable, message));
            }
            if let Some(result) = self.read_once() {
                if self.stream_id.is_none() && self.cancelled() {
                    return Err(cancelled_before_start());
                }
                return Err(result);
            }
            if self.cancelled() {
                return Err(cancelled_before_start());
            }
        }
        if self.cancelled() {
            return Err(cancelled_before_start());
        }
        let stream_id = self.session.open().map_err(|error| ExecResult::failed(error, error.to_string()))?;
        let (open, timeout) = this_try.open()?;
        self.send_open(stream_id, &open).map_err(|error| self.lost(error.to_string()))?;
        Ok(timeout)
    }

    fn say_hello(&mut self) -> Result<(), ExecResult> {
        self.stream
            .write_all(&encode_hello(self.session.hello()))
            .map_err(|error| self.before_open_error(error))
    }

    fn before_open_error(&self, error: io::Error) -> ExecResult {
        if self.stream_id.is_none() && self.cancelled() {
            cancelled_before_start()
        } else {
            unreachable(error)
        }
    }

    /// From its first byte on, the OPEN counts as sent. How much of it got there can't be known when a
    /// later write or the flush fails, and a command that may have run must not be run again.
    fn send_open(&mut self, stream_id: u32, open: &[u8]) -> io::Result<()> {
        let bytes = encode_frame(FrameType::Open, stream_id, open).map_err(io::Error::other)?;
        let mut left = &bytes[..];
        while !left.is_empty() {
            match self.stream.write(left) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(written) => {
                    if self.stream_id.is_none() {
                        self.session.open_sent(stream_id);
                        self.stream_id = Some(stream_id);
                        self.started = Instant::now();
                    }
                    left = &left[written..];
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        loop {
            match self.stream.flush() {
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                flushed => return flushed,
            }
        }
    }

    /// From the OPEN to the RESULT, or to the point where none is expected any more.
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

    /// Asks the guest to end the command. Only the first reason counts.
    fn end(&mut self, error: ExecError, message: String) {
        if self.ending.is_some() {
            return;
        }
        let until = Instant::now() + self.options.timing.after_cancel;
        self.ending = Some(Ending { error, message, until });
        if let Some(stream_id) = self.stream_id
            && self.session.cancel(stream_id)
        {
            self.tell(FrameType::Cancel, stream_id, &[]);
        }
    }

    fn send(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) -> io::Result<()> {
        let bytes = encode_frame(kind, stream_id, payload).map_err(io::Error::other)?;
        self.stream.write_all(&bytes)?;
        self.stream.flush()
    }

    /// Sends a frame once the command runs. If that fails, a part of the frame may be out, so nothing
    /// can follow it. What was on its way to here still counts, as the RESULT may be in it.
    fn tell(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        if self.deaf.is_some() {
            return;
        }
        if let Err(error) = self.send(kind, stream_id, payload) {
            self.deaf = Some((error.to_string(), Instant::now() + self.options.timing.after_cancel));
        }
    }

    /// Reads what there is, if any comes in time, and answers with the result once it is known.
    fn read_once(&mut self) -> Option<ExecResult> {
        let mut piece = [0; READ_PIECE];
        let read = match self.stream.read(&mut piece) {
            Ok(0) => return Some(self.lost("The other end closed the connection.".into())),
            Ok(read) => read,
            Err(error) => {
                return match error.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => None,
                    _ => Some(self.lost(error.to_string())),
                };
            }
        };
        let mut left = &piece[..read];
        loop {
            let event = match self.decoder.next_frame(&mut left) {
                Ok(None) => return None,
                Ok(Some(frame)) => self.session.receive(frame).map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let result = match event {
                Ok(event) => self.handle(event),
                // Nothing of a command can be lost yet, so what is wrong here is of an earlier session.
                Err(_) if self.stream_id.is_none() => self.start_over(),
                Err(message) => Some(self.lost(message)),
            };
            if result.is_some() {
                return result;
            }
        }
    }

    /// Looks for a HELLO again, in what is already here too, and proposes another session.
    fn start_over(&mut self) -> Option<ExecResult> {
        self.decoder.reset();
        self.session.propose(new_hello());
        self.say_hello().err()
    }

    fn handle(&mut self, event: ClientEvent) -> Option<ExecResult> {
        match event {
            ClientEvent::NotAnEcho => {
                self.decoder.reset();
                // Said again, as the other end may have come after the first.
                self.say_hello().err()
            }
            ClientEvent::Restarted { .. } if self.stream_id.is_none() => self.start_over(),
            ClientEvent::Restarted { lost } => {
                Some(self.lost_stream(lost.first(), "The other end started over.".into()))
            }
            ClientEvent::Stdout { stream_id, bytes } => {
                self.take_output(stream_id, false, bytes);
                None
            }
            ClientEvent::Stderr { stream_id, bytes } => {
                self.take_output(stream_id, true, bytes);
                None
            }
            ClientEvent::Result { result: ResultPayload::Exec(said), .. } => {
                let said = ExecResult::from_guest(said);
                let Some(ending) = self.ending.take() else { return Some(said) };
                // Preserve an explicit guest `connection_lost` cleanup warning (for example when
                // the guest could not confirm that every process in the tree exited).
                if said.error() == Some(ExecError::ConnectionLost) {
                    return Some(said);
                }
                // Asked to end, however it did, which may have been just before.
                let mut said = said;
                let mut result = ExecResult::failed(ending.error, ending.message);
                (result.duration_ms, result.killed_children) = (said.duration_ms, said.killed_children);
                result.take_lens_from(&mut said);
                Some(result)
            }
            ClientEvent::Result { result: ResultPayload::Cp(_), .. } => {
                let message = "The guest answered a command as if it were a copy.";
                Some(ExecResult::failed(ExecError::ConnectionLost, message))
            }
            // A command has no file to it, and the client sends nothing that takes credit.
            ClientEvent::Connected { .. }
            | ClientEvent::Data { .. }
            | ClientEvent::Credit { .. }
            | ClientEvent::Dropped => None,
        }
    }

    /// Credit goes back only once the bytes are written, so a slow reader of this program's output
    /// slows the command down and nothing piles up here.
    fn take_output(&mut self, stream_id: u32, is_stderr: bool, bytes: Vec<u8>) {
        let length = bytes.len();
        if !self.output_gone
            && let Err(why) = self.write_output(is_stderr, bytes)
        {
            self.output_gone = true;
            match why {
                NotWritten::Cancelled => self.end(ExecError::Cancelled, "It was cancelled.".into()),
                NotWritten::TimeUp => {
                    let message = "The time was up, and its output couldn't be written.";
                    self.end(ExecError::Timeout, message.into());
                }
                // Whoever read the output is gone, which ends a command here as it does in a pipe.
                NotWritten::Failed(error) => {
                    let message = format!("It was ended, as its output can't be written: {error}.");
                    self.end(ExecError::Cancelled, message);
                }
            }
        }
        if let Some(back) = self.to_give_back.dealt_with(length)
            && self.session.grant(stream_id, back).is_ok_and(|open| open)
        {
            self.tell(FrameType::Credit, stream_id, &CreditPayload(back).encode());
        }
    }

    fn write_output(&mut self, is_stderr: bool, bytes: Vec<u8>) -> Result<(), NotWritten> {
        self.sink.write(is_stderr, bytes, self.give_up, self.options.timing.look)
    }

    fn lost(&mut self, message: String) -> ExecResult {
        let lost = self.session.disconnect();
        self.lost_stream(lost.first(), message)
    }

    /// The connection ended before the RESULT. A command that was to end anyway still ends as that.
    fn lost_stream(&mut self, stream: Option<&LostStream>, message: String) -> ExecResult {
        if let Some(ending) = self.ending.take() {
            let message =
                format!("{} The connection was lost before the guest confirmed it.", ending.message);
            return ExecResult::failed(ending.error, message);
        }
        if self.stream_id.is_none() && self.cancelled() {
            return cancelled_before_start();
        }
        ExecResult::failed(stream.map_or(ExecError::AgentUnreachable, |stream| stream.error), message)
    }
}

fn new_hello() -> Hello {
    Hello::new(u64::from_le_bytes(random_bytes()), MAX_STREAMS)
}

fn cancelled_before_start() -> ExecResult {
    ExecResult::failed(ExecError::Cancelled, "Nothing was started.")
}

/// For what goes wrong before a byte of the OPEN went out.
fn unreachable(error: io::Error) -> ExecResult {
    ExecResult::failed(ExecError::AgentUnreachable, error.to_string())
}
