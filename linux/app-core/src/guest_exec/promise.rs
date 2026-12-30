//! For a command that must not have admin rights, or needs the desktop session: whether the guest promises that.
//!
//! A guest from before `unprivileged` leaves that field of an OPEN unread and runs the command with whatever
//! rights its user has, and one from before `desktop` runs it without the desktop. So nothing is sent to a guest
//! that isn't known to keep to them. Over `agent.sock` the client
//! says HELLO before its OPEN, and the broker answers with what the guest of this very session can do. Both the
//! answer and the OPEN are of one connection, which ends with the session, so no other guest can come between
//! them. The broker refuses the OPEN too for a guest that didn't promise it.

use crate::guest_exec::client::ExecOptions;
use crate::guest_exec::connect::{ConnectError, GuestStream};
use crate::guest_exec::copy::CpOptions;
use crate::guest_exec::copy_fs::{cp_cancelled_before_start, cp_failed};
use crate::guest_exec::v2_client::{
    BoundedWrite, FrameWriteError, NOT_TAKEN, READ_PIECE, exec_cancelled_before_start, write_all_bounded,
};
use guesthouse_guest_exec::frame::CONNECTION_STREAM;
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, FEATURE_CP_DIR, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN,
    FEATURE_EXEC_UNPRIVILEGED, FEATURE_LENS_CAPTURE, HelloV2, V2FrameDecoder, decode_cp_result_v2,
    decode_exec_result_v2,
};
use guesthouse_guest_exec::{
    CpResult, ExecError, ExecOpen, ExecResult, Frame, FrameType, LensMode, LensOpen, encode_frame,
};
use std::io::{self, ErrorKind};
use std::sync::atomic::Ordering;
use std::time::Instant;

pub(crate) const OLD_GUEST: &str = "This guest can't promise to run a command without administrator rights, so \
     update Guesthouse Tools in the guest.";
pub(crate) const NO_SOCKET: &str = "This guest isn't on agent.sock, the only way it could promise to run a command \
     without administrator rights, so update Guesthouse Tools in the guest and restart the machine.";
pub(crate) const OLD_BROKER: &str = "This machine was started by an older Guesthouse, which can't ask the guest to \
     run a command without administrator rights, so shut the machine down and start it again.";

pub(crate) const NO_DESKTOP: &str = "This guest can't run a command in its desktop session yet, so update Guesthouse \
     Tools in the guest. If it has the newest, shut the machine down and start it again.";
pub(crate) const NO_STDIN: &str = "This guest can't take standard input for a command yet, so update Guesthouse \
     Tools in the guest. If it has the newest, shut the machine down and start it again.";
pub(crate) const NO_STDIN_SOCKET: &str = "This guest isn't on agent.sock, which exec stdin requires, so update \
     Guesthouse Tools in the guest and restart the machine.";

pub(crate) const NO_CP_DIR: &str = "This guest doesn't support folder copy yet, so update Guesthouse Tools \
     in the guest. If it has the newest, shut the machine down and start it again.";
pub(crate) const NO_CP_DIR_V1: &str = "Folder copy requires agent.sock v2; update Guesthouse Tools in the \
     guest and restart the machine.";
pub(crate) const OLD_BROKER_CP_DIR: &str = "This machine was started by an older Guesthouse, which doesn't \
     support folder copy yet, so shut the machine down and start it again.";
pub(crate) const NO_LENS: &str = "This guest doesn't support Lens capture yet, so update Guesthouse Tools \
     in the guest. If it has the newest, shut the machine down and start it again.";
pub(crate) const NO_LENS_SOCKET: &str = "This guest isn't on agent.sock, which Lens capture requires, so \
     update Guesthouse Tools in the guest and restart the machine.";
pub(crate) const OLD_BROKER_LENS: &str = "This machine was started by an older Guesthouse, which doesn't \
     support Lens capture yet, so shut the machine down and start it again.";

/// Outcome of asking the broker what the connected guest promises before sending `OPEN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BrokerPromiseOutcome {
    /// Proceed on the same connection with the command as requested.
    Ready,
    /// Guest lacks `lens_capture`, and Lens was requested in `auto` mode: strip `lens` and proceed.
    DropLens,
    /// Broker predates client `HELLO`, and only `lens: auto` was probed: strip `lens` and reconnect.
    OldBrokerDropLens,
}

/// What a command needs a guest's promise for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Promises {
    unprivileged: bool,
    pub(crate) desktop: bool,
    pub(crate) stdin: bool,
    pub(crate) lens_on: bool,
    pub(crate) lens_auto: bool,
}

impl Promises {
    pub(crate) fn of(command: &ExecOpen) -> Self {
        let lens_on = matches!(command.lens, Some(LensOpen { mode: LensMode::On, .. }));
        let lens_auto = matches!(command.lens, Some(LensOpen { mode: LensMode::Auto, .. }));
        Self {
            unprivileged: command.unprivileged,
            desktop: command.desktop,
            stdin: command.stdin,
            lens_on,
            lens_auto,
        }
    }

    pub(crate) fn is_any(self) -> bool {
        self.unprivileged || self.desktop || self.stdin || self.lens_on || self.lens_auto
    }

    fn only_lens_auto(self) -> bool {
        self.lens_auto && !(self.unprivileged || self.desktop || self.stdin || self.lens_on)
    }

    /// What the command ends with if the other end can't promise all of it. `old` is what to say of the rights.
    fn check(
        self,
        can: impl Fn(&str) -> bool,
        old: &str,
        no_lens_msg: &str,
    ) -> Result<BrokerPromiseOutcome, ExecResult> {
        if self.unprivileged && !can(FEATURE_EXEC_UNPRIVILEGED) {
            return Err(denied(old));
        }
        if self.desktop && !can(FEATURE_EXEC_DESKTOP) {
            return Err(knows_no_desktop());
        }
        if self.stdin && !can(FEATURE_EXEC_STDIN) {
            return Err(knows_no_stdin());
        }
        if self.lens_on && !can(FEATURE_LENS_CAPTURE) {
            return Err(ExecResult::failed(ExecError::StartFailed, no_lens_msg));
        }
        if self.lens_auto && !can(FEATURE_LENS_CAPTURE) {
            return Ok(BrokerPromiseOutcome::DropLens);
        }
        Ok(BrokerPromiseOutcome::Ready)
    }
}

/// For a command with `--lens on` on a non-`agent.sock` v1 transport.
pub(crate) fn no_lens_socket() -> ExecResult {
    ExecResult::failed(ExecError::StartFailed, NO_LENS_SOCKET)
}

/// For a command of the desktop session at an agent from before there were any.
pub(crate) fn knows_no_desktop() -> ExecResult {
    ExecResult::failed(ExecError::StartFailed, NO_DESKTOP)
}

/// For a command with stdin at an agent or broker from before `exec_stdin`.
pub(crate) fn knows_no_stdin() -> ExecResult {
    ExecResult::failed(ExecError::StartFailed, NO_STDIN)
}

/// For a command with stdin on a non-`agent.sock` v1 transport.
pub(crate) fn no_stdin_socket() -> ExecResult {
    ExecResult::failed(ExecError::StartFailed, NO_STDIN_SOCKET)
}

/// The answer of a way to the guest on which nothing is promised.
pub(crate) fn not_promised(why: &str) -> ConnectError {
    ConnectError { error: ExecError::PermissionDenied, message: why.into() }
}

/// Asks the broker, before anything of the command is sent. The error is what the command ends with.
pub(crate) fn ask_broker(
    stream: &mut dyn GuestStream,
    promises: Promises,
    options: &ExecOptions,
) -> Result<BrokerPromiseOutcome, ExecResult> {
    let is_cancelled = || options.cancel.load(Ordering::Acquire);
    let unreachable = |error: io::Error| ExecResult::failed(ExecError::AgentUnreachable, error.to_string());
    let deadline = Instant::now() + options.timing.hello;
    let hello = HelloV2::new(1, DEFAULT_INITIAL_WINDOW).encode().map_err(io::Error::other);
    let hello = hello.and_then(|hello| {
        encode_frame(FrameType::Hello, CONNECTION_STREAM, &hello).map_err(io::Error::other)
    });
    let hello = hello.map_err(unreachable)?;
    stream.set_timeouts(options.timing.look, options.timing.look).map_err(unreachable)?;
    let asked = BoundedWrite {
        deadline,
        cancel: &options.cancel,
        abort_on_cancel: true,
        flush_after: true,
        open_sent: None,
        started: None,
    };
    write_all_bounded(stream, &hello, asked).map_err(|error| match error {
        FrameWriteError::Cancelled => exec_cancelled_before_start(),
        FrameWriteError::Io(error) => unreachable(error),
    })?;
    let (mut decoder, mut piece) = (V2FrameDecoder::new(), vec![0; READ_PIECE]);
    loop {
        if is_cancelled() {
            return Err(exec_cancelled_before_start());
        }
        if Instant::now() >= deadline {
            let message = "The guest's agent didn't say what it can do.";
            return Err(ExecResult::failed(ExecError::AgentUnreachable, message));
        }
        let mut left = match stream.read(&mut piece) {
            Ok(read @ 1..) => &piece[..read],
            // One from before this hangs up on whatever isn't an OPEN.
            Ok(0) => {
                if promises.only_lens_auto() {
                    return Ok(BrokerPromiseOutcome::OldBrokerDropLens);
                }
                return promises.check(|_| false, OLD_BROKER, OLD_BROKER_LENS);
            }
            Err(error) => match error.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => continue,
                // One that ended before it read the question, whichever it is.
                ErrorKind::ConnectionReset => {
                    return Err(ExecResult::failed(ExecError::AgentUnreachable, NOT_TAKEN));
                }
                _ => return Err(unreachable(error)),
            },
        };
        match decoder.next_frame(&mut left) {
            Ok(None) => {}
            // There is nothing more to come before the OPEN.
            Ok(Some(frame)) if left.is_empty() => return read_answer(&frame, promises),
            _ => return Err(unreachable(ErrorKind::InvalidData.into())),
        }
    }
}

fn denied(why: &str) -> ExecResult {
    ExecResult::failed(ExecError::PermissionDenied, why)
}

fn read_answer(frame: &Frame, promises: Promises) -> Result<BrokerPromiseOutcome, ExecResult> {
    let wrong = |error: String| ExecResult::failed(ExecError::AgentUnreachable, error);
    match (frame.kind, frame.stream_id) {
        (FrameType::Hello, CONNECTION_STREAM) => {
            let hello = HelloV2::decode(&frame.payload).map_err(|error| wrong(error.to_string()))?;
            promises.check(|feature| hello.has(feature), OLD_GUEST, NO_LENS)
        }
        // The broker has no place for this client, or its session just ended.
        (FrameType::Result, CLIENT_STREAM_ID) => {
            let said = decode_exec_result_v2(&frame.payload).map_err(|error| wrong(error.to_string()))?;
            match said.payload.error {
                Some(_) => Err(ExecResult::from_guest(said.payload)),
                None => Err(wrong("The broker answered a question as if it were a command.".into())),
            }
        }
        _ => Err(wrong("The broker's answer has no place here.".into())),
    }
}

/// Verifies with the broker that the current guest session negotiated [`FEATURE_CP_DIR`] before any
/// recursive `OPEN` is sent.
pub(crate) fn ask_broker_cp_dir(stream: &mut dyn GuestStream, options: &CpOptions) -> Result<(), CpResult> {
    let is_cancelled = || options.cancel.load(Ordering::Acquire);
    let unreachable = |error: io::Error| cp_failed(ExecError::AgentUnreachable, error.to_string());
    let deadline = Instant::now() + options.timing.hello;
    let hello = HelloV2::new(1, DEFAULT_INITIAL_WINDOW).encode().map_err(io::Error::other);
    let hello = hello.and_then(|hello| {
        encode_frame(FrameType::Hello, CONNECTION_STREAM, &hello).map_err(io::Error::other)
    });
    let hello = hello.map_err(unreachable)?;
    stream.set_timeouts(options.timing.look, options.timing.look).map_err(unreachable)?;
    let asked = BoundedWrite {
        deadline,
        cancel: &options.cancel,
        abort_on_cancel: true,
        flush_after: true,
        open_sent: None,
        started: None,
    };
    write_all_bounded(stream, &hello, asked).map_err(|error| match error {
        FrameWriteError::Cancelled => cp_cancelled_before_start(),
        FrameWriteError::Io(error) => unreachable(error),
    })?;
    let (mut decoder, mut piece) = (V2FrameDecoder::new(), vec![0; READ_PIECE]);
    loop {
        if is_cancelled() {
            return Err(cp_cancelled_before_start());
        }
        if Instant::now() >= deadline {
            return Err(cp_failed(
                ExecError::AgentUnreachable,
                "The guest's agent didn't say what it can do.",
            ));
        }
        let mut left = match stream.read(&mut piece) {
            Ok(read @ 1..) => &piece[..read],
            Ok(0) => return Err(cp_failed(ExecError::StartFailed, OLD_BROKER_CP_DIR)),
            Err(error) => match error.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => continue,
                ErrorKind::ConnectionReset => return Err(cp_failed(ExecError::AgentUnreachable, NOT_TAKEN)),
                _ => return Err(unreachable(error)),
            },
        };
        match decoder.next_frame(&mut left) {
            Ok(None) => {}
            Ok(Some(frame)) if left.is_empty() => return read_cp_dir_answer(&frame),
            _ => return Err(unreachable(ErrorKind::InvalidData.into())),
        }
    }
}

fn read_cp_dir_answer(frame: &Frame) -> Result<(), CpResult> {
    let wrong = |error: String| cp_failed(ExecError::AgentUnreachable, error);
    match (frame.kind, frame.stream_id) {
        (FrameType::Hello, CONNECTION_STREAM) => {
            let hello = HelloV2::decode(&frame.payload).map_err(|error| wrong(error.to_string()))?;
            if hello.has(FEATURE_CP_DIR) { Ok(()) } else { Err(cp_failed(ExecError::StartFailed, NO_CP_DIR)) }
        }
        (FrameType::Result, CLIENT_STREAM_ID) => {
            let said = decode_cp_result_v2(&frame.payload).map_err(|error| wrong(error.to_string()))?;
            match said.error {
                Some(_) => Err(CpResult::from(said)),
                None => Err(wrong("The broker answered a question as if it were a copy.".into())),
            }
        }
        _ => Err(wrong("The broker's answer has no place here.".into())),
    }
}
