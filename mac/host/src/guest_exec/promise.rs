// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Client `HELLO` feature negotiation against `agent-v2.sock` before sending `OPEN`.
//!
//! Used by opt-in features (`exec_stdin`, `cp_dir`) so an older guest is refused cleanly with the
//! upgrade message before any command starts or any data is transmitted.

use crate::guest_exec::connect::GuestStream;
use crate::guest_exec::v2_client::{BoundedWrite, FrameWriteError, READ_PIECE, Timing, write_all_bounded};
use guesthouse_guest_exec::frame::CONNECTION_STREAM;
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN, FEATURE_LENS_CAPTURE,
    HelloV2, V2FrameDecoder, decode_exec_result_v2,
};
use guesthouse_guest_exec::{
    CpResult, ExecError, ExecOpen, ExecResult, FrameType, LensMode, LensOpen, encode_frame,
};

pub(crate) const NO_STDIN_MESSAGE: &str =
    "This guest can't take standard input for a command yet, so update Guesthouse Tools in the guest.";
pub(crate) const NO_DESKTOP_MESSAGE: &str =
    "This guest can't run a command in its desktop session yet, so update Guesthouse Tools in the guest.";
pub(crate) const NO_CP_DIR_MESSAGE: &str =
    "This guest doesn't support folder copy yet, so update Guesthouse Tools in the guest.";
pub(crate) const NO_LENS_MESSAGE: &str =
    "This guest doesn't support Lens capture yet, so update Guesthouse Tools in the guest.";
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub(crate) const OLD_BROKER_CP_DIR_MESSAGE: &str = "This machine was started by an older Guesthouse, which doesn't support folder copy yet, so shut the machine down and start it again.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BrokerFeatureError {
    Cancelled,
    Unsupported,
    OldBroker,
    BrokerResult(ExecResult),
    Unreachable(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecNegotiation {
    Proceed,
    OldBrokerDropLens,
}

/// Sends one client `HELLO` on stream 0 and returns the broker's cached agreed features.
pub(crate) fn probe_broker_hello(
    stream: &mut dyn GuestStream,
    cancel: &AtomicBool,
    timing: Timing,
) -> Result<HelloV2, BrokerFeatureError> {
    if cancel.load(Ordering::Acquire) {
        return Err(BrokerFeatureError::Cancelled);
    }
    let hello = HelloV2::new(1, DEFAULT_INITIAL_WINDOW);
    let payload = hello.encode().map_err(|err| BrokerFeatureError::Unreachable(err.to_string()))?;
    let bytes = encode_frame(FrameType::Hello, CONNECTION_STREAM, &payload)
        .map_err(|err| BrokerFeatureError::Unreachable(err.to_string()))?;
    let deadline = Instant::now() + timing.write;
    match write_all_bounded(
        stream,
        &bytes,
        BoundedWrite {
            deadline,
            cancel,
            abort_on_cancel: true,
            flush_after: true,
            open_sent: None,
            started: None,
        },
    ) {
        Ok(()) => {}
        Err(FrameWriteError::Cancelled) => return Err(BrokerFeatureError::Cancelled),
        Err(FrameWriteError::Io(err)) => return Err(BrokerFeatureError::Unreachable(err.to_string())),
    }

    let mut decoder = V2FrameDecoder::new();
    let mut read_buf = vec![0u8; READ_PIECE];
    let mut received_any = false;
    let frame = loop {
        if cancel.load(Ordering::Acquire) {
            return Err(BrokerFeatureError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(BrokerFeatureError::Unreachable(
                "Timed out waiting for the guest broker HELLO reply.".into(),
            ));
        }
        match stream.read(&mut read_buf) {
            Ok(0) => {
                // Older brokers from before client HELLO hang up cleanly before sending any bytes.
                if !received_any {
                    return Err(BrokerFeatureError::OldBroker);
                }
                return Err(BrokerFeatureError::Unreachable(
                    "The broker closed the connection mid-frame while replying to HELLO.".into(),
                ));
            }
            Ok(read) => {
                received_any = true;
                let mut left = &read_buf[..read];
                match decoder.next_frame(&mut left) {
                    Ok(Some(frame)) => {
                        if !left.is_empty() {
                            return Err(BrokerFeatureError::Unreachable(
                                "Unexpected trailing bytes after broker HELLO reply.".into(),
                            ));
                        }
                        break frame;
                    }
                    Ok(None) => {}
                    Err(err) => return Err(BrokerFeatureError::Unreachable(err.to_string())),
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(BrokerFeatureError::Unreachable(err.to_string())),
        }
    };

    if frame.kind == FrameType::Result && frame.stream_id == CLIENT_STREAM_ID {
        let said = decode_exec_result_v2(&frame.payload)
            .map_err(|err| BrokerFeatureError::Unreachable(err.to_string()))?;
        return match said.payload.error {
            Some(_) => Err(BrokerFeatureError::BrokerResult(ExecResult::from_guest(said.payload))),
            None => Err(BrokerFeatureError::Unreachable(
                "The broker answered HELLO as if it were a command.".into(),
            )),
        };
    }
    if frame.kind != FrameType::Hello || frame.stream_id != CONNECTION_STREAM {
        return Err(BrokerFeatureError::Unreachable(format!(
            "Expected HELLO reply on stream 0, got {:?} on stream {}.",
            frame.kind, frame.stream_id
        )));
    }
    HelloV2::decode(&frame.payload).map_err(|err| BrokerFeatureError::Unreachable(err.to_string()))
}

/// Sends one client `HELLO` on stream 0 to read the broker's cached agreed features and verifies
/// that `feature` is supported by the connected guest.
pub(crate) fn negotiate_feature(
    stream: &mut dyn GuestStream,
    feature: &str,
    cancel: &AtomicBool,
    timing: Timing,
) -> Result<HelloV2, BrokerFeatureError> {
    let agreed = probe_broker_hello(stream, cancel, timing)?;
    if !agreed.has(feature) {
        return Err(BrokerFeatureError::Unsupported);
    }
    Ok(agreed)
}

/// Negotiates `exec_desktop`, `exec_stdin`, and `lens_capture` in a single client `HELLO` roundtrip.
pub(crate) fn negotiate_exec_features(
    stream: &mut dyn GuestStream,
    command: &mut ExecOpen,
    cancel: &AtomicBool,
    timing: Timing,
) -> Result<ExecNegotiation, ExecResult> {
    if matches!(command.lens, Some(LensOpen { mode: LensMode::Off, .. })) {
        command.lens = None;
    }
    let lens_on = matches!(command.lens, Some(LensOpen { mode: LensMode::On, .. }));
    let lens_auto = matches!(command.lens, Some(LensOpen { mode: LensMode::Auto, .. }));
    if !command.desktop && !command.stdin && !lens_on && !lens_auto {
        return Ok(ExecNegotiation::Proceed);
    }
    let agreed = match probe_broker_hello(stream, cancel, timing) {
        Ok(agreed) => agreed,
        Err(BrokerFeatureError::Cancelled) => {
            return Err(ExecResult::failed(ExecError::Cancelled, "Nothing was started."));
        }
        Err(BrokerFeatureError::OldBroker) if lens_auto && !command.desktop && !command.stdin && !lens_on => {
            command.lens = None;
            return Ok(ExecNegotiation::OldBrokerDropLens);
        }
        Err(BrokerFeatureError::OldBroker | BrokerFeatureError::Unsupported) => {
            if command.desktop {
                return Err(exec_no_desktop_result());
            }
            if command.stdin {
                return Err(exec_no_stdin_result());
            }
            return Err(exec_no_lens_result());
        }
        Err(BrokerFeatureError::BrokerResult(result)) => return Err(result),
        Err(BrokerFeatureError::Unreachable(msg)) => {
            return Err(ExecResult::failed(ExecError::AgentUnreachable, msg));
        }
    };
    if command.desktop && !agreed.has(FEATURE_EXEC_DESKTOP) {
        return Err(exec_no_desktop_result());
    }
    if command.stdin && !agreed.has(FEATURE_EXEC_STDIN) {
        return Err(exec_no_stdin_result());
    }
    if lens_on && !agreed.has(FEATURE_LENS_CAPTURE) {
        return Err(exec_no_lens_result());
    }
    if lens_auto && !agreed.has(FEATURE_LENS_CAPTURE) {
        command.lens = None;
    } else if let Some(lens) = command.lens.as_mut()
        && lens.host_t0_ns.is_none()
    {
        lens.host_t0_ns = Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)),
        );
    }
    Ok(ExecNegotiation::Proceed)
}

pub(crate) fn exec_no_stdin_result() -> ExecResult {
    ExecResult::failed(ExecError::StartFailed, NO_STDIN_MESSAGE)
}

pub(crate) fn exec_no_desktop_result() -> ExecResult {
    ExecResult::failed(ExecError::StartFailed, NO_DESKTOP_MESSAGE)
}

pub(crate) fn exec_no_lens_result() -> ExecResult {
    ExecResult::failed(ExecError::StartFailed, NO_LENS_MESSAGE)
}

pub(crate) fn cp_no_dir_result() -> CpResult {
    CpResult {
        error: Some(ExecError::StartFailed),
        message: Some(NO_CP_DIR_MESSAGE.to_owned()),
        files: 0,
        bytes: 0,
        skipped: Vec::new(),
    }
}

pub(crate) fn cp_old_broker_result() -> CpResult {
    CpResult {
        error: Some(ExecError::StartFailed),
        message: Some(OLD_BROKER_CP_DIR_MESSAGE.to_owned()),
        files: 0,
        bytes: 0,
        skipped: Vec::new(),
    }
}
