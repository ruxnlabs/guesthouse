// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Single-file copy (`cp_in` and `cp_out`) over `agent-v2.sock` broker streams.

use crate::guest_exec::connect::GuestStream;
use crate::guest_exec::copy::{CP_PUT_CANCEL_WAIT, CpOptions, SOURCE_WAIT_CAP};
use crate::guest_exec::copy_fs::{
    CpSink, PUT_UNCONFIRMED_CLEANUP_WARNING, cp_cancelled_before_start, cp_failed, cp_finish_ending,
    cp_unconfirmed_end_message,
};
use crate::guest_exec::copy_io::{AsyncCpSink, AsyncCpSource, SourcePoll, sink_error_to_pair};
use crate::guest_exec::v2_client::{BoundedWrite, Ending, FrameWriteError, READ_PIECE, write_all_bounded};
use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, V2FrameDecoder, decode_cp_result_v2};
use guesthouse_guest_exec::{CpResult, ExecError, Frame, FrameType, MAX_PAYLOAD_LEN, encode_frame};
use std::io::{self, ErrorKind, Read};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const FRAME_WAIT: Duration = Duration::from_millis(500);

pub(crate) fn run_cp_get_v2<S: CpSink + Send + 'static>(
    stream: &mut dyn GuestStream,
    open: &[u8],
    sink: &mut AsyncCpSink<S>,
    options: &CpOptions,
) -> CpResult {
    V2CpClient::new(stream, options, false).run_get(open, sink)
}

pub(crate) fn run_cp_put_v2<R: Read + Send + 'static>(
    stream: &mut dyn GuestStream,
    open: &[u8],
    source: &mut AsyncCpSource<R>,
    options: &CpOptions,
) -> CpResult {
    V2CpClient::new(stream, options, true).run_put(open, source)
}

struct V2CpClient<'a> {
    stream: &'a mut dyn GuestStream,
    options: &'a CpOptions,
    is_put: bool,
    decoder: V2FrameDecoder,
    incoming_frame_pending: bool,
    read_buf: Vec<u8>,
    open_sent: bool,
    ending: Option<Ending>,
    /// Cancelled mid-frame; the remaining bytes of the current frame drain before `CANCEL` is sent.
    cancels_after_frame: bool,
    deaf: Option<(String, Instant)>,
    saw_data: bool,
    saw_eof: bool,
    eof_queued: bool,
    eof_sent: bool,
    bytes_transferred: u64,
    queued_data_len: u64,
    out_buf: Vec<u8>,
    out_pos: usize,
    write_stall_since: Option<Instant>,
}

impl<'a> V2CpClient<'a> {
    fn new(stream: &'a mut dyn GuestStream, options: &'a CpOptions, is_put: bool) -> Self {
        Self {
            stream,
            options,
            is_put,
            decoder: V2FrameDecoder::new(),
            incoming_frame_pending: false,
            read_buf: vec![0; READ_PIECE],
            open_sent: false,
            ending: None,
            cancels_after_frame: false,
            deaf: None,
            saw_data: false,
            saw_eof: false,
            eof_queued: false,
            eof_sent: false,
            bytes_transferred: 0,
            queued_data_len: 0,
            out_buf: Vec::new(),
            out_pos: 0,
            write_stall_since: None,
        }
    }

    fn response_frame_in_progress(&self) -> bool {
        self.incoming_frame_pending || self.decoder.held_len() > 0
    }

    fn cancel_wait(&self) -> Duration {
        if self.is_put {
            self.options.put_cancel_wait.unwrap_or(CP_PUT_CANCEL_WAIT)
        } else {
            self.options.timing.after_cancel
        }
    }

    fn run_get<S: CpSink + Send + 'static>(mut self, open: &[u8], sink: &mut AsyncCpSink<S>) -> CpResult {
        if let Err(result) = self.start(open) {
            return result;
        }
        loop {
            if let Some(result) = self.check_deadlines() {
                return result;
            }
            if self.cancelled() {
                self.end(ExecError::Cancelled, "It was cancelled.".into());
            }
            if let Some(result) = self.read_once(|client, frame| client.handle_get(frame, sink)) {
                return result;
            }
        }
    }

    fn run_put<R: Read + Send + 'static>(mut self, open: &[u8], source: &mut AsyncCpSource<R>) -> CpResult {
        if let Err(result) = self.start(open) {
            return result;
        }
        let mut pending: Option<(Vec<u8>, usize, usize)> = None;
        let source_wait = self.options.timing.look.min(SOURCE_WAIT_CAP);

        loop {
            if let Some(result) = self.check_deadlines() {
                return result;
            }
            if self.cancelled() && self.ending.is_none() {
                source.abandon();
                self.cancel_put();
            }
            if self.stream.has_readable()
                && let Some(result) = self.read_once(Self::handle_put)
            {
                return result;
            }
            if self.response_frame_in_progress() {
                if let Some(result) = self.read_once(Self::handle_put) {
                    return result;
                }
                continue;
            }
            if self.out_pos < self.out_buf.len() {
                if !self.try_write_outgoing() {
                    if self.cancelled() && self.ending.is_none() {
                        source.abandon();
                        self.cancel_put();
                        continue;
                    }
                    if !self.is_ending_over() {
                        let wait = self.ending.as_ref().map_or(self.options.timing.look, |ending| {
                            ending
                                .until
                                .saturating_duration_since(Instant::now())
                                .min(self.options.timing.look)
                        });
                        if self.stream.wait_ready(true, true, wait) {
                            if self.stream.has_readable()
                                && let Some(result) = self.read_once(Self::handle_put)
                            {
                                return result;
                            }
                        } else if let Some(result) = self.read_once(Self::handle_put) {
                            return result;
                        }
                    }
                    continue;
                }
                if self.is_ending_over() {
                    continue;
                }
                if self.eof_queued && self.deaf.is_none() {
                    self.eof_sent = true;
                    let _ = self.stream.flush();
                }
                if self.deaf.is_none() && std::mem::take(&mut self.cancels_after_frame) {
                    let until = Instant::now() + self.cancel_wait();
                    if let Some(ending) = self.ending.as_mut() {
                        ending.until = until;
                    }
                    self.tell_cancel();
                }
            }
            if self.ending.is_none() && self.deaf.is_none() && !self.eof_queued {
                if pending.is_none() {
                    match source.recv_chunk(source_wait) {
                        SourcePoll::Data(buf, len) => pending = Some((buf, 0, len)),
                        SourcePoll::Eof => {
                            if let Err(error) = self.queue_frame(FrameType::Data, &[]) {
                                return self.lost(error.to_string());
                            }
                            self.queued_data_len = 0;
                            self.eof_queued = true;
                            continue;
                        }
                        SourcePoll::Err(error) => {
                            self.end(ExecError::StartFailed, format!("Could not read source file: {error}."));
                            continue;
                        }
                        SourcePoll::Pending => {
                            if self.cancelled() {
                                source.abandon();
                                self.cancel_put();
                                continue;
                            }
                        }
                    }
                }
                if let Some((buf, pos, len)) = pending.as_mut() {
                    let take = (*len - *pos).min(MAX_PAYLOAD_LEN);
                    let chunk = &buf[*pos..*pos + take];
                    *pos += take;
                    let queued = self.queue_frame(FrameType::Data, chunk);
                    if *pos == *len
                        && let Some((done_buf, _, _)) = pending.take()
                    {
                        source.recycle(done_buf);
                    }
                    if let Err(error) = queued {
                        return self.lost(error.to_string());
                    }
                    self.queued_data_len = take as u64;
                    continue;
                }
            }
            if let Some(result) = self.read_once(Self::handle_put) {
                return result;
            }
        }
    }

    fn is_ending_over(&self) -> bool {
        self.ending.as_ref().is_some_and(|ending| Instant::now() >= ending.until)
    }

    fn check_deadlines(&mut self) -> Option<CpResult> {
        if self.is_ending_over()
            && let Some(ending) = &self.ending
        {
            let message = cp_unconfirmed_end_message(self.is_put, ending.error, &ending.message, false);
            return Some(cp_failed(ending.error, message));
        }
        if let Some((message, _)) = self.deaf.take_if(|(_, until)| Instant::now() >= *until) {
            return Some(self.lost(message));
        }
        None
    }

    fn start(&mut self, open: &[u8]) -> Result<(), CpResult> {
        if self.cancelled() {
            return Err(cp_cancelled_before_start());
        }
        let look = self.options.timing.look;
        self.stream.set_timeouts(look, look).map_err(|error| self.before_open_error(error))?;
        self.send_open(open)
    }

    fn send_open(&mut self, open: &[u8]) -> Result<(), CpResult> {
        if self.cancelled() {
            return Err(cp_cancelled_before_start());
        }
        let bytes = encode_frame(FrameType::Open, CLIENT_STREAM_ID, open)
            .map_err(|error| cp_failed(ExecError::StartFailed, error.to_string()))?;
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
                started: None,
            },
        ) {
            Ok(()) => Ok(()),
            Err(FrameWriteError::Cancelled) => Err(self.cancelled_on_open()),
            Err(FrameWriteError::Io(error)) => {
                if !self.open_sent {
                    Err(self.before_open_error(error))
                } else {
                    Err(self.lost(error.to_string()))
                }
            }
        }
    }

    fn before_open_error(&self, error: io::Error) -> CpResult {
        if !self.open_sent && self.cancelled() {
            cp_cancelled_before_start()
        } else {
            cp_failed(ExecError::AgentUnreachable, error.to_string())
        }
    }

    fn cancelled_on_open(&self) -> CpResult {
        if !self.open_sent {
            cp_cancelled_before_start()
        } else if self.is_put {
            cp_failed(ExecError::Cancelled, format!("It was cancelled. {PUT_UNCONFIRMED_CLEANUP_WARNING}"))
        } else {
            cp_failed(ExecError::Cancelled, "It was cancelled.")
        }
    }

    fn cancelled(&self) -> bool {
        self.options.cancel.load(Ordering::Acquire)
    }

    fn cancel_put(&mut self) {
        if self.out_pos == 0 {
            self.eof_queued = false;
            self.queued_data_len = 0;
            self.out_buf.clear();
            self.end(ExecError::Cancelled, "It was cancelled.".into());
        } else {
            // Cannot inject CANCEL mid-frame; give the remainder of the current frame a short
            // budget to drain so CANCEL can follow cleanly and the guest can confirm cleanup.
            let until = Instant::now() + self.options.put_frame_wait.unwrap_or(FRAME_WAIT);
            self.ending =
                Some(Ending { error: ExecError::Cancelled, message: "It was cancelled.".into(), until });
            self.cancels_after_frame = true;
        }
    }

    fn end(&mut self, error: ExecError, message: String) {
        if self.ending.is_some() {
            return;
        }
        let until = Instant::now() + self.cancel_wait();
        self.ending = Some(Ending { error, message, until });
        if self.open_sent {
            self.tell_cancel();
        }
    }

    fn queue_frame(&mut self, kind: FrameType, payload: &[u8]) -> io::Result<()> {
        self.out_buf = encode_frame(kind, CLIENT_STREAM_ID, payload).map_err(io::Error::other)?;
        self.out_pos = 0;
        Ok(())
    }

    fn try_write_outgoing(&mut self) -> bool {
        while self.out_pos < self.out_buf.len() {
            if self.is_ending_over() || (self.cancelled() && self.ending.is_none()) {
                return false;
            }
            if !self.stream.is_writable() {
                let since = *self.write_stall_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= self.options.timing.write {
                    self.mark_deaf("Timed out writing to the guest.".into());
                    return true;
                }
                return false;
            }
            match self.stream.write(&self.out_buf[self.out_pos..]) {
                Ok(0) => {
                    if self.cancelled() && self.ending.is_none() {
                        return false;
                    }
                    self.mark_deaf(io::Error::from(ErrorKind::WriteZero).to_string());
                    return true;
                }
                Ok(written) => {
                    self.out_pos += written;
                    self.write_stall_since = None;
                    if self.out_pos < self.out_buf.len() && self.cancelled() && self.ending.is_none() {
                        return false;
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {
                    if self.cancelled() && self.ending.is_none() {
                        return false;
                    }
                }
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if self.cancelled() && self.ending.is_none() {
                        return false;
                    }
                    let since = *self.write_stall_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= self.options.timing.write {
                        self.mark_deaf("Timed out writing to the guest.".into());
                        return true;
                    }
                    return false;
                }
                Err(error) => {
                    if self.cancelled() && self.ending.is_none() {
                        return false;
                    }
                    self.mark_deaf(error.to_string());
                    return true;
                }
            }
        }
        self.bytes_transferred += self.queued_data_len;
        self.queued_data_len = 0;
        self.out_buf.clear();
        self.out_pos = 0;
        self.write_stall_since = None;
        true
    }

    fn mark_deaf(&mut self, message: String) {
        self.out_buf.clear();
        self.out_pos = 0;
        self.queued_data_len = 0;
        self.write_stall_since = None;
        if self.deaf.is_none() {
            self.deaf = Some((message, Instant::now() + self.options.timing.after_cancel));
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
        let budget = self.options.timing.write.min(self.cancel_wait());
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

    fn read_once(
        &mut self,
        mut on_frame: impl FnMut(&mut Self, Frame) -> Option<CpResult>,
    ) -> Option<CpResult> {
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
            let before = read - cursor;
            let mut left = &self.read_buf[cursor..read];
            let frame_result = self.decoder.next_frame(&mut left);
            let consumed = before - left.len();
            cursor = read - left.len();
            let frame = match frame_result {
                Ok(None) => {
                    if consumed > 0 || self.decoder.held_len() > 0 {
                        self.incoming_frame_pending = true;
                    }
                    return None;
                }
                Ok(Some(frame)) => {
                    self.incoming_frame_pending = false;
                    frame
                }
                Err(error) => return Some(self.lost(error.to_string())),
            };
            if let Some(result) = on_frame(self, frame) {
                return Some(result);
            }
        }
        None
    }

    fn handle_get<S: CpSink + Send + 'static>(
        &mut self,
        frame: Frame,
        sink: &mut AsyncCpSink<S>,
    ) -> Option<CpResult> {
        if frame.stream_id != CLIENT_STREAM_ID {
            let message =
                format!("Unexpected frame for stream {} (expected {}).", frame.stream_id, CLIENT_STREAM_ID);
            return Some(self.lost(message));
        }
        let look = self.options.timing.look;
        match frame.kind {
            FrameType::Data => {
                self.saw_data = true;
                let bytes = frame.payload;
                let len = bytes.len();
                if self.ending.is_none() && self.cancelled() {
                    self.end(ExecError::Cancelled, "It was cancelled.".into());
                }
                if self.ending.is_none() {
                    if self.saw_eof {
                        return Some(cp_failed(
                            ExecError::ConnectionLost,
                            "The guest sent file data after the end-of-file marker.",
                        ));
                    }
                    if bytes.is_empty() {
                        self.saw_eof = true;
                        if let Err(error) = sink.prepare(look) {
                            let (kind, msg) = sink_error_to_pair(error, "create");
                            self.end(kind, msg);
                        }
                    } else {
                        match sink.write_chunk(bytes, look) {
                            Ok(()) => self.bytes_transferred += len as u64,
                            Err(error) => {
                                let (kind, msg) = sink_error_to_pair(error, "write");
                                self.end(kind, msg);
                            }
                        }
                    }
                }
                None
            }
            FrameType::Credit => None,
            FrameType::Result => {
                let mut said = match decode_cp_result_v2(&frame.payload) {
                    Ok(said) => said,
                    Err(error) => return Some(self.lost(error.to_string())),
                };
                let is_refusal = said.error == Some(ExecError::AgentUnreachable);
                if is_refusal && self.saw_data {
                    said.error = Some(ExecError::ConnectionLost);
                }
                if let Some(ending) = self.ending.take() {
                    if is_refusal {
                        return Some(self.ended_before_start(ending.error, &ending.message));
                    }
                    return Some(cp_finish_ending(ending.error, ending.message, said));
                }
                if self.cancelled() {
                    if is_refusal {
                        return Some(self.ended_before_start(ExecError::Cancelled, "It was cancelled."));
                    }
                    return Some(cp_finish_ending(ExecError::Cancelled, "It was cancelled.".into(), said));
                }
                if said.error.is_some() {
                    return Some(CpResult::from(said));
                }
                if !self.saw_eof {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        "The guest finished the copy without sending the end-of-file marker.",
                    ));
                }
                if said.files != 1 {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Protocol violation: expected 1 copied file, but guest reported {}.",
                            said.files
                        ),
                    ));
                }
                if said.bytes != self.bytes_transferred {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Byte count mismatch: received {} bytes, but guest reported {}.",
                            self.bytes_transferred, said.bytes
                        ),
                    ));
                }
                if self.cancelled() {
                    return Some(cp_failed(ExecError::Cancelled, "It was cancelled."));
                }
                match sink.commit(look) {
                    Ok(()) => Some(CpResult {
                        error: None,
                        message: said.message,
                        files: 1,
                        bytes: self.bytes_transferred,
                        skipped: said.skipped,
                    }),
                    Err(error) => {
                        let (kind, msg) = sink_error_to_pair(error, "finalize");
                        Some(cp_failed(kind, msg))
                    }
                }
            }
            FrameType::Stdout | FrameType::Stderr => {
                Some(self.lost("The guest sent command output on a copy stream.".into()))
            }
            FrameType::Hello | FrameType::Open | FrameType::Cancel => {
                Some(self.lost(format!("Unexpected {:?} frame on v2 copy stream.", frame.kind)))
            }
        }
    }

    fn handle_put(&mut self, frame: Frame) -> Option<CpResult> {
        if frame.stream_id != CLIENT_STREAM_ID {
            let message =
                format!("Unexpected frame for stream {} (expected {}).", frame.stream_id, CLIENT_STREAM_ID);
            return Some(self.lost(message));
        }
        match frame.kind {
            FrameType::Credit => None,
            FrameType::Result => {
                let said = match decode_cp_result_v2(&frame.payload) {
                    Ok(said) => said,
                    Err(error) => return Some(self.lost(error.to_string())),
                };
                // However much was written locally: an explicit `AgentUnreachable` refusal from the
                // broker or guest means the stream was never started.
                let is_refusal = said.error == Some(ExecError::AgentUnreachable);
                let confirmed_success = self.eof_sent
                    && said.error.is_none()
                    && said.files == 1
                    && said.bytes == self.bytes_transferred;
                if let Some(ending) = self.ending.take() {
                    if ending.error == ExecError::Cancelled && confirmed_success {
                        return Some(CpResult {
                            error: None,
                            message: said.message,
                            files: 1,
                            bytes: self.bytes_transferred,
                            skipped: said.skipped,
                        });
                    }
                    if is_refusal {
                        return Some(self.ended_before_start(ending.error, &ending.message));
                    }
                    return Some(cp_finish_ending(ending.error, ending.message, said));
                }
                if self.cancelled() && is_refusal {
                    return Some(self.ended_before_start(ExecError::Cancelled, "It was cancelled."));
                }
                if said.error.is_some() {
                    return Some(CpResult::from(said));
                }
                if !self.eof_sent {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        "The guest finished the copy before receiving the entire file.",
                    ));
                }
                if said.files != 1 {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Protocol violation: expected 1 copied file, but guest reported {}.",
                            said.files
                        ),
                    ));
                }
                if said.bytes != self.bytes_transferred {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Byte count mismatch: sent {} bytes, but guest reported {}.",
                            self.bytes_transferred, said.bytes
                        ),
                    ));
                }
                Some(CpResult {
                    error: None,
                    message: said.message,
                    files: 1,
                    bytes: self.bytes_transferred,
                    skipped: said.skipped,
                })
            }
            FrameType::Stdout | FrameType::Stderr | FrameType::Data => {
                Some(self.lost("The guest sent unexpected data on a copy upload.".into()))
            }
            FrameType::Hello | FrameType::Open | FrameType::Cancel => {
                Some(self.lost(format!("Unexpected {:?} frame on v2 copy upload.", frame.kind)))
            }
        }
    }

    fn ended_before_start(&self, error: ExecError, base: &str) -> CpResult {
        if self.saw_data {
            return cp_failed(error, cp_unconfirmed_end_message(false, error, base, true));
        }
        cp_failed(error, format!("{base} Nothing was started."))
    }

    fn lost(&mut self, message: String) -> CpResult {
        if let Some(ending) = self.ending.take() {
            let message = cp_unconfirmed_end_message(self.is_put, ending.error, &ending.message, true);
            return cp_failed(ending.error, message);
        }
        if self.cancelled() {
            if !self.open_sent {
                return cp_cancelled_before_start();
            }
            let message =
                cp_unconfirmed_end_message(self.is_put, ExecError::Cancelled, "It was cancelled.", true);
            return cp_failed(ExecError::Cancelled, message);
        }
        let error = if self.open_sent { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
        cp_failed(error, message)
    }
}
