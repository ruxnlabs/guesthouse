//! Single-file copy (`cp_in` and `cp_out`) over `agent.sock` v2 broker streams.
//!
//! Shares the bounded frame write helper with [`super::v2_client`], reuses the anchored atomic
//! local I/O workers (`AsyncCpSink`, `AsyncCpSource`, `CommitGate`, `StagedFileCleanup`), and
//! streams 64 KiB `DATA` chunks directly on `cp_in` without waiting for client `CREDIT` frames.

use crate::guest_exec::connect::GuestStream;
use crate::guest_exec::copy::{CpOptions, SOURCE_WAIT_CAP};
use crate::guest_exec::copy_dir_fs::{
    DirTransferProblem, SharedDirState, dir_state_snapshot, record_dir_problem,
};
use crate::guest_exec::copy_fs::{
    CpSink, PUT_UNCONFIRMED_CLEANUP_WARNING, cp_cancelled_before_start, cp_failed, cp_finish_ending,
    cp_unconfirmed_end_message,
};
use crate::guest_exec::copy_io::{AsyncCpSink, AsyncCpSource, SourcePoll, sink_error_to_pair};
use crate::guest_exec::v2_client::{
    BoundedWrite, Ending, FrameWriteError, NOT_TAKEN, READ_PIECE, write_all_bounded,
};
use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, V2FrameDecoder, decode_cp_result_v2};
use guesthouse_guest_exec::{
    CpFailureKind, CpResult, CpResultPayload, ExecError, Frame, FrameType, MAX_PAYLOAD_LEN, encode_frame,
};
use std::io::{self, ErrorKind, Read};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

/// Between two looks at whether the broker read the OPEN, which it does within a few of these.
const LOOK_FOR_BROKER: Duration = Duration::from_millis(1);

/// How often it is looked whether the guest runs, in the time that it has to take something.
const LOOKS_AT_GUEST: u32 = 5;

/// Wait budget after `CANCEL` on v2 `CpPut`. Stays above the guest agents' `HEARD_AFTER_CANCEL` (4 s) and
/// below the broker's default `cancel_wait` / `tombstone_ttl` (5 s) so a silent guest reports that it did not
/// confirm rather than looking like a lost connection.
pub(crate) const V2_CP_PUT_CANCEL_WAIT: Duration = Duration::from_millis(4500);

/// How long the rest of a DATA frame may take that a CANCEL has to wait for. A guest that takes the file needs far
/// less, and with one that doesn't there is no use in waiting: only the end of the connection says it then.
const FRAME_WAIT: Duration = Duration::from_millis(500);

/// A time in which the guest takes nothing of what waits for it. Only what it could have used counts, so a pause of
/// its VM, or of this program, is none of it.
#[derive(Default)]
struct Stall(Option<Look>);

struct Look {
    at: Instant,
    /// Whether the guest ran then.
    ran: bool,
    /// How much counts until then.
    lasted: Duration,
}

impl Stall {
    /// Whether it lasts for `most` by now. To be asked again and again from its start on.
    fn is_over(&mut self, most: Duration, guest_runs: impl FnOnce() -> bool) -> bool {
        let look =
            self.0.get_or_insert_with(|| Look { at: Instant::now(), ran: true, lasted: Duration::ZERO });
        let between = most / LOOKS_AT_GUEST;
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

/// Downloads one file (`cp_out`) over an already-connected `agent.sock` v2 stream.
pub(crate) fn run_cp_get_v2<S: CpSink + Send + 'static>(
    stream: &mut dyn GuestStream,
    open: &[u8],
    sink: &mut AsyncCpSink<S>,
    options: &CpOptions,
) -> CpResult {
    V2CpClient::new(stream, options, false, TransferMode::SingleFile).run_get(open, sink)
}

/// Downloads a directory PAX tar stream (`cp_out`, `recursive: true`) over an already-connected
/// `agent.sock` v2 stream.
pub(crate) fn run_cp_get_dir_v2<S: CpSink + Send + 'static>(
    stream: &mut dyn GuestStream,
    open: &[u8],
    sink: &mut AsyncCpSink<S>,
    state: SharedDirState,
    options: &CpOptions,
) -> CpResult {
    V2CpClient::new(stream, options, false, TransferMode::Directory(state)).run_get(open, sink)
}

/// Uploads one file (`cp_in`) over an already-connected `agent.sock` v2 stream.
pub(crate) fn run_cp_put_v2<R: Read + Send + 'static>(
    stream: &mut dyn GuestStream,
    open: &[u8],
    source: &mut AsyncCpSource<R>,
    options: &CpOptions,
) -> CpResult {
    V2CpClient::new(stream, options, true, TransferMode::SingleFile).run_put(open, source)
}

/// Uploads a directory PAX tar stream (`cp_in`, `recursive: true`) over an already-connected
/// `agent.sock` v2 stream.
pub(crate) fn run_cp_put_dir_v2<R: Read + Send + 'static>(
    stream: &mut dyn GuestStream,
    open: &[u8],
    source: &mut AsyncCpSource<R>,
    state: SharedDirState,
    options: &CpOptions,
) -> CpResult {
    V2CpClient::new(stream, options, true, TransferMode::Directory(state)).run_put(open, source)
}

enum TransferMode {
    SingleFile,
    Directory(SharedDirState),
}

struct V2CpClient<'a> {
    stream: &'a mut dyn GuestStream,
    options: &'a CpOptions,
    is_put: bool,
    mode: TransferMode,
    decoder: V2FrameDecoder,
    incoming_frame_pending: bool,
    read_buf: Vec<u8>,
    open_sent: bool,
    /// The broker read the OPEN.
    open_taken: bool,
    ending: Option<Ending>,
    /// It was cancelled in the middle of a frame, and the CANCEL goes out behind that.
    cancels_after_frame: bool,
    ending_skipped: Vec<String>,
    deaf: Option<(String, Instant)>,
    /// Some of the file came, or its end, whatever became of it here.
    saw_data: bool,
    saw_eof: bool,
    eof_queued: bool,
    eof_sent: bool,
    data_written: bool,
    bytes_transferred: u64,
    queued_data_len: u64,
    out_buf: Vec<u8>,
    out_pos: usize,
    stall: Stall,
}

impl<'a> V2CpClient<'a> {
    fn new(
        stream: &'a mut dyn GuestStream,
        options: &'a CpOptions,
        is_put: bool,
        mode: TransferMode,
    ) -> Self {
        Self {
            stream,
            options,
            is_put,
            mode,
            decoder: V2FrameDecoder::new(),
            incoming_frame_pending: false,
            read_buf: vec![0; READ_PIECE],
            open_sent: false,
            open_taken: false,
            ending: None,
            cancels_after_frame: false,
            ending_skipped: Vec::new(),
            deaf: None,
            saw_data: false,
            saw_eof: false,
            eof_queued: false,
            eof_sent: false,
            data_written: false,
            bytes_transferred: 0,
            queued_data_len: 0,
            out_buf: Vec::new(),
            out_pos: 0,
            stall: Stall::default(),
        }
    }

    fn record_guest_failure(&self, said: &CpResultPayload) {
        let TransferMode::Directory(state) = &self.mode else {
            return;
        };
        let Some(kind) = said.failure_kind else {
            return;
        };
        let problem = match kind {
            CpFailureKind::ByteLimit => {
                let message = said.message.clone().unwrap_or_else(|| "byte limit exceeded".into());
                if message.contains("PAX header metadata limit")
                    || message.contains("tracked path metadata limit")
                {
                    DirTransferProblem::MetadataLimit(message)
                } else {
                    DirTransferProblem::ByteLimit(message)
                }
            }
            CpFailureKind::EntryLimit => DirTransferProblem::EntryLimit(
                said.message.clone().unwrap_or_else(|| "entry limit exceeded".into()),
            ),
            CpFailureKind::PolicyDenied => DirTransferProblem::PolicyViolation(
                "The guest directory contains a disallowed entry (symbolic link, special file, or unsafe path)."
                    .into(),
            ),
        };
        record_dir_problem(state, problem);
    }

    fn expected_totals(&self) -> (u64, u64) {
        match &self.mode {
            TransferMode::SingleFile => (1, self.bytes_transferred),
            TransferMode::Directory(state) => {
                let (stats, _) = dir_state_snapshot(state);
                (stats.files, stats.bytes)
            }
        }
    }

    fn with_ending_skipped(&mut self, mut result: CpResult) -> CpResult {
        if result.skipped.is_empty() && !self.ending_skipped.is_empty() {
            result.skipped = std::mem::take(&mut self.ending_skipped);
        }
        result
    }

    fn response_frame_in_progress(&self) -> bool {
        self.incoming_frame_pending || self.decoder.held_len() > 0
    }

    fn cancel_wait(&self) -> Duration {
        if self.is_put {
            self.options.put_cancel_wait.unwrap_or(V2_CP_PUT_CANCEL_WAIT)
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
            if self.ending.is_none() {
                self.is_open_taken();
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
            // Drain any early RESULT or close from the broker immediately without blocking writes.
            if self.stream.has_readable()
                && let Some(result) = self.read_once(Self::handle_put)
            {
                return result;
            }
            // Pause all outgoing DATA writes and queuing while a response frame (even just its
            // 9-byte header) is still arriving, and keep draining until it completes.
            if self.response_frame_in_progress() {
                if let Some(result) = self.read_once(Self::handle_put) {
                    return result;
                }
                continue;
            }
            // 1. Finish any partially written outgoing frame before queuing another.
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
                if std::mem::take(&mut self.cancels_after_frame) {
                    let until = Instant::now() + self.cancel_wait();
                    self.ending.iter_mut().for_each(|ending| ending.until = until);
                    self.tell_cancel();
                }
            }
            // Until the broker has the OPEN, a reset says for certain that nothing was started.
            if self.ending.is_none() && !self.is_open_taken() {
                thread::sleep(LOOK_FOR_BROKER);
                continue;
            }
            // 2. While active and not yet at EOF, stream 64 KiB DATA chunks directly (no client CREDIT).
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
                            let message = match &self.mode {
                                TransferMode::Directory(state) => match dir_state_snapshot(state).1 {
                                    Some(DirTransferProblem::Symlink { path, message }) => {
                                        self.ending_skipped.push(path);
                                        message
                                    }
                                    Some(
                                        DirTransferProblem::ByteLimit(message)
                                        | DirTransferProblem::EntryLimit(message)
                                        | DirTransferProblem::MetadataLimit(message)
                                        | DirTransferProblem::Hidden(message)
                                        | DirTransferProblem::PolicyViolation(message),
                                    ) => message,
                                    None => format!("Could not read source directory: {error}."),
                                },
                                TransferMode::SingleFile => format!("Could not read source file: {error}."),
                            };
                            self.end(ExecError::StartFailed, message);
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
            // 3. Waiting for final RESULT, slow disk, or cancel confirmation / broker EOF.
            if let Some(result) = self.read_once(Self::handle_put) {
                return result;
            }
        }
    }

    /// Whether the broker read the OPEN. One that doesn't in the time that a write has is given up.
    fn is_open_taken(&mut self) -> bool {
        if self.open_taken {
            return true;
        }
        self.open_taken = self.stream.is_all_taken();
        if self.open_taken {
            self.stall = Stall::default();
        } else if self.deaf.is_none()
            && self.stall.is_over(self.options.timing.write, || self.stream.guest_runs())
        {
            self.mark_deaf("The guest's agent didn't take the request in time.".into());
        }
        self.open_taken
    }

    fn is_ending_over(&self) -> bool {
        self.ending.as_ref().is_some_and(|ending| Instant::now() >= ending.until)
    }

    fn check_deadlines(&mut self) -> Option<CpResult> {
        if self.is_ending_over()
            && let Some(ending) = &self.ending
        {
            let message = cp_unconfirmed_end_message(self.is_put, ending.error, &ending.message, false);
            return Some(self.with_ending_skipped(cp_failed(ending.error, message)));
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

    fn was_answered_or_fed(&self) -> bool {
        self.data_written || self.saw_data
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
            // Nothing can be said in the middle of a frame. If its rest doesn't go out in time, the connection is
            // closed here, and nobody confirms the end.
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
            // However much of it goes out each time, it may be too little.
            if self.is_ending_over() || self.cancelled() && self.ending.is_none() {
                return false;
            }
            if !self.stream.is_writable() {
                if self.stall.is_over(self.options.timing.write, || self.stream.guest_runs()) {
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
                    self.data_written = true;
                    self.stall = Stall::default();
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
                    if self.stall.is_over(self.options.timing.write, || self.stream.guest_runs()) {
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
        self.stall = Stall::default();
        true
    }

    fn mark_deaf(&mut self, message: String) {
        self.out_buf.clear();
        self.out_pos = 0;
        self.queued_data_len = 0;
        self.stall = Stall::default();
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
                    ErrorKind::ConnectionReset if self.ending.is_none() && !self.was_answered_or_fed() => {
                        Some(cp_failed(ExecError::AgentUnreachable, NOT_TAKEN))
                    }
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
                    self.record_guest_failure(&said);
                    return Some(CpResult::from(said));
                }
                if !self.saw_eof {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        "The guest finished the copy without sending the end-of-file marker.",
                    ));
                }
                let (expected_files, expected_bytes) = self.expected_totals();
                if said.files != expected_files {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Protocol violation: expected {expected_files} copied file(s), but guest reported {}.",
                            said.files
                        ),
                    ));
                }
                if said.bytes != expected_bytes {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Byte count mismatch: received {expected_bytes} bytes, but guest reported {}.",
                            said.bytes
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
                        files: expected_files,
                        bytes: expected_bytes,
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
                // However much was sent by now: whoever says so has begun nothing with it.
                let is_refusal = said.error == Some(ExecError::AgentUnreachable);
                let (expected_files, expected_bytes) = self.expected_totals();
                let confirmed_success = self.eof_sent
                    && said.error.is_none()
                    && said.files == expected_files
                    && said.bytes == expected_bytes;
                if let Some(ending) = self.ending.take() {
                    if ending.error == ExecError::Cancelled && confirmed_success {
                        return Some(CpResult {
                            error: None,
                            message: said.message,
                            files: expected_files,
                            bytes: expected_bytes,
                            skipped: said.skipped,
                        });
                    }
                    if is_refusal {
                        return Some(
                            self.with_ending_skipped(self.ended_before_start(ending.error, &ending.message)),
                        );
                    }
                    return Some(self.with_ending_skipped(cp_finish_ending(
                        ending.error,
                        ending.message,
                        said,
                    )));
                }
                if self.cancelled() && is_refusal {
                    return Some(self.ended_before_start(ExecError::Cancelled, "It was cancelled."));
                }
                if said.error.is_some() {
                    self.record_guest_failure(&said);
                    return Some(CpResult::from(said));
                }
                if !self.eof_sent {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        "The guest finished the copy before receiving the entire transfer.",
                    ));
                }
                if said.files != expected_files {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Protocol violation: expected {expected_files} copied file(s), but guest reported {}.",
                            said.files
                        ),
                    ));
                }
                if said.bytes != expected_bytes {
                    return Some(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Byte count mismatch: sent {expected_bytes} bytes, but guest reported {}.",
                            said.bytes
                        ),
                    ));
                }
                Some(CpResult {
                    error: None,
                    message: said.message,
                    files: expected_files,
                    bytes: expected_bytes,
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

    /// For a copy that was ended here as it was refused there, which confirms that there is nothing to end. A guest
    /// that sent some of a file and says so contradicts itself.
    fn ended_before_start(&self, error: ExecError, base: &str) -> CpResult {
        if self.saw_data {
            return cp_failed(error, cp_unconfirmed_end_message(false, error, base, true));
        }
        cp_failed(error, format!("{base} Nothing was started."))
    }

    fn lost(&mut self, message: String) -> CpResult {
        if let Some(ending) = self.ending.take() {
            let message = cp_unconfirmed_end_message(self.is_put, ending.error, &ending.message, true);
            return self.with_ending_skipped(cp_failed(ending.error, message));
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
