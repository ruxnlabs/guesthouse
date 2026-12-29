// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Download half of recursive `cp`: unpacks the guest's archive on a thread of its own into a staging
//! folder, and puts it in place once the guest has confirmed what was sent.

use crate::guest_exec::connect::GuestStream;
use crate::guest_exec::copy::CpOptions;
use crate::guest_exec::copy_dir::{DirCopyOutcome, guest_failure_to_outcome};
use crate::guest_exec::copy_dir_fs::{AnchoredDirSink, STAGING_DIR_CLEANUP_IN_PROGRESS, StagedDirCleanup};
use crate::guest_exec::copy_fs::{
    CommitError, CommitGate, cp_cancelled_before_start, cp_failed, cp_finish_ending,
    cp_unconfirmed_end_message,
};
use crate::guest_exec::copy_io::{
    ManagedWorker, WORKER_JOIN_GRACE, WorkerExitGuard, WorkerTracker, reserve_slot,
};
use crate::guest_exec::v2_client::{BoundedWrite, Ending, FrameWriteError, READ_PIECE, write_all_bounded};
use guesthouse_guest_exec::pax::{PaxError, PaxLimits, PaxStats, PaxUnpacker};
use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, V2FrameDecoder, decode_cp_result_v2};
use guesthouse_guest_exec::{CpResult, ExecError, Frame, FrameType, encode_frame};
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

const UNPACK_CHANNEL_DEPTH: usize = 4;

pub(super) fn pax_unpack_error_to_outcome(err: PaxError) -> DirCopyOutcome {
    match err {
        PaxError::HiddenPath(_) => DirCopyOutcome::PermissionDenied(
            "The archive contains a hidden file or folder, which isn't allowed for this folder.".into(),
        ),
        PaxError::EntryLimitExceeded { max_entries } => {
            DirCopyOutcome::TooLarge(format!("The folder exceeds the copy limit of {max_entries} entries."))
        }
        PaxError::SizeLimitExceeded { max_bytes } => {
            DirCopyOutcome::TooLarge(format!("The folder exceeds the copy limit of {max_bytes} bytes."))
        }
        PaxError::PaxHeaderLimitExceeded { .. } | PaxError::PathTableLimitExceeded { .. } => {
            DirCopyOutcome::TooLarge(err.to_string())
        }
        PaxError::UnsupportedEntryType(flag) => {
            DirCopyOutcome::PermissionDenied(format!("Refusing unsupported archive entry type 0x{flag:02x}."))
        }
        PaxError::UnsafePath(msg) => DirCopyOutcome::PermissionDenied(format!("Unsafe archive path: {msg}.")),
        PaxError::DuplicatePath(path) => {
            DirCopyOutcome::Invalid(format!("Duplicate or conflicting archive path: {path}."))
        }
        PaxError::Malformed(msg) => DirCopyOutcome::Invalid(format!("Malformed folder archive: {msg}.")),
        PaxError::Truncated => DirCopyOutcome::Ended(cp_failed(
            ExecError::ConnectionLost,
            "The folder archive ended unexpectedly before the end-of-archive marker.",
        )),
        PaxError::Io(msg) => DirCopyOutcome::Ended(cp_failed(ExecError::StartFailed, msg)),
    }
}

enum UnpackCmd {
    Feed(Vec<u8>),
    Finish,
    Commit,
}

enum UnpackReply {
    Ok,
    Finished(PaxStats),
    PaxErr(PaxError),
    CommitErr(CommitError),
    Cancelled,
}

pub(super) struct AsyncDirUnpacker {
    cmd_tx: Option<SyncSender<UnpackCmd>>,
    reply_rx: Option<Receiver<UnpackReply>>,
    cleanup: StagedDirCleanup,
    gate: CommitGate,
    cancel: Arc<AtomicBool>,
    worker: Option<ManagedWorker<()>>,
}

impl AsyncDirUnpacker {
    pub(super) fn start(
        sink: AnchoredDirSink,
        limits: PaxLimits,
        cancel: Arc<AtomicBool>,
        cleanup: StagedDirCleanup,
        gate: CommitGate,
        look: Duration,
    ) -> Result<Self, CpResult> {
        let slot = reserve_slot(&cancel, look)?;
        let (cmd_tx, cmd_rx) = sync_channel::<UnpackCmd>(UNPACK_CHANNEL_DEPTH);
        let (reply_tx, reply_rx) = sync_channel::<UnpackReply>(1);
        let worker_cancel = cancel.clone();
        let worker_gate = gate.clone();
        let tracker = Arc::new(WorkerTracker::new());
        let worker_tracker = tracker.clone();
        let handle = thread::Builder::new()
            .name("cp-dir-unpack".into())
            .spawn(move || {
                let _exit_guard = WorkerExitGuard::new(worker_tracker, slot);
                let mut unpacker = Some(PaxUnpacker::new(sink, limits));
                let mut finished_sink: Option<AnchoredDirSink> = None;
                while let Ok(cmd) = cmd_rx.recv() {
                    let reply = match cmd {
                        UnpackCmd::Feed(chunk) => {
                            if worker_cancel.load(Ordering::Acquire) || worker_gate.is_cancelled() {
                                UnpackReply::Cancelled
                            } else if let Some(u) = unpacker.as_mut() {
                                match u.feed(&chunk) {
                                    Ok(()) => UnpackReply::Ok,
                                    Err(err) => UnpackReply::PaxErr(err),
                                }
                            } else {
                                UnpackReply::PaxErr(PaxError::Malformed("data after archive finish".into()))
                            }
                        }
                        UnpackCmd::Finish => {
                            if worker_cancel.load(Ordering::Acquire) || worker_gate.is_cancelled() {
                                UnpackReply::Cancelled
                            } else if let Some(u) = unpacker.take() {
                                match u.finish() {
                                    Ok((sink, stats)) => {
                                        finished_sink = Some(sink);
                                        UnpackReply::Finished(stats)
                                    }
                                    Err(err) => UnpackReply::PaxErr(err),
                                }
                            } else {
                                UnpackReply::PaxErr(PaxError::Malformed("duplicate finish".into()))
                            }
                        }
                        UnpackCmd::Commit => {
                            let is_cancelled =
                                || worker_cancel.load(Ordering::Acquire) || worker_gate.is_cancelled();
                            if let Some(mut sink) = finished_sink.take() {
                                match sink.commit(&is_cancelled) {
                                    Ok(()) => UnpackReply::Ok,
                                    Err(err) => UnpackReply::CommitErr(err),
                                }
                            } else {
                                UnpackReply::CommitErr(CommitError::Io(io::Error::other(
                                    "no unpacked archive",
                                )))
                            }
                        }
                    };
                    let stop_after = matches!(
                        reply,
                        UnpackReply::PaxErr(_) | UnpackReply::CommitErr(_) | UnpackReply::Cancelled
                    );
                    if reply_tx.send(reply).is_err() || stop_after {
                        break;
                    }
                }
                drop(unpacker);
                drop(finished_sink);
                Some(())
            })
            .map_err(|err| cp_failed(ExecError::StartFailed, err.to_string()))?;
        Ok(Self {
            cmd_tx: Some(cmd_tx),
            reply_rx: Some(reply_rx),
            cleanup,
            gate,
            cancel,
            worker: Some(ManagedWorker::new(tracker, handle)),
        })
    }

    fn request(&mut self, cmd: UnpackCmd, look: Duration) -> UnpackReply {
        let is_commit = matches!(cmd, UnpackCmd::Commit);
        if self.cancel.load(Ordering::Acquire) {
            if self.gate.try_cancel() {
                self.cleanup.request_cancel();
            }
            return UnpackReply::Cancelled;
        }
        let Some(tx) = self.cmd_tx.as_ref() else {
            return UnpackReply::Cancelled;
        };
        if tx.send(cmd).is_err() {
            return UnpackReply::PaxErr(PaxError::Io("unpack worker ended".into()));
        }
        loop {
            let Some(rx) = self.reply_rx.as_ref() else {
                return UnpackReply::Cancelled;
            };
            match rx.recv_timeout(look) {
                Ok(reply) => return reply,
                Err(RecvTimeoutError::Timeout) => {
                    if self.cancel.load(Ordering::Acquire) {
                        if is_commit && !self.gate.try_cancel() {
                            return rx.recv().unwrap_or(UnpackReply::Cancelled);
                        }
                        let _ = self.gate.try_cancel();
                        self.cleanup.request_cancel();
                        self.cmd_tx = None;
                        self.reply_rx = None;
                        return UnpackReply::Cancelled;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return UnpackReply::PaxErr(PaxError::Io("unpack worker disconnected".into()));
                }
            }
        }
    }

    pub(super) fn close(mut self) -> Option<String> {
        let cancelled = self.gate.try_cancel();
        if cancelled {
            self.cleanup.request_cancel();
        }
        self.cmd_tx = None;
        self.reply_rx = None;
        // Worker retains staging cleanup ownership so a stalled filesystem call or deep deletion
        // cannot block cancellation or timeout indefinitely; wait briefly for clean completion.
        let exited = self.worker.take().is_none_or(|worker| worker.finish(WORKER_JOIN_GRACE).is_some());
        if exited {
            self.cleanup.last_error()
        } else if cancelled {
            Some(STAGING_DIR_CLEANUP_IN_PROGRESS.to_owned())
        } else {
            self.cleanup.last_error()
        }
    }
}

pub(super) struct DirGetSession<'a> {
    stream: &'a mut dyn GuestStream,
    options: &'a CpOptions,
    limits: PaxLimits,
    decoder: V2FrameDecoder,
    read_buf: Vec<u8>,
    open_sent: bool,
    ending: Option<Ending>,
    unpack_outcome: Option<DirCopyOutcome>,
    received_any_data: bool,
    saw_eof: bool,
    unpacked_stats: Option<PaxStats>,
}

impl<'a> DirGetSession<'a> {
    pub(super) fn new(stream: &'a mut dyn GuestStream, options: &'a CpOptions, limits: PaxLimits) -> Self {
        Self {
            stream,
            options,
            limits,
            decoder: V2FrameDecoder::new(),
            read_buf: vec![0; READ_PIECE],
            open_sent: false,
            ending: None,
            unpack_outcome: None,
            received_any_data: false,
            saw_eof: false,
            unpacked_stats: None,
        }
    }

    fn cancelled(&self) -> bool {
        self.options.cancel.load(Ordering::Acquire)
    }

    fn send_open(&mut self, open: &[u8]) -> Result<(), DirCopyOutcome> {
        if self.cancelled() {
            return Err(DirCopyOutcome::Ended(cp_cancelled_before_start()));
        }
        let bytes = encode_frame(FrameType::Open, CLIENT_STREAM_ID, open)
            .map_err(|e| DirCopyOutcome::Ended(cp_failed(ExecError::StartFailed, e.to_string())))?;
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
            Err(FrameWriteError::Cancelled) => {
                if !self.open_sent {
                    Err(DirCopyOutcome::Ended(cp_cancelled_before_start()))
                } else {
                    Err(DirCopyOutcome::Ended(cp_failed(ExecError::Cancelled, "It was cancelled.")))
                }
            }
            Err(FrameWriteError::Io(err)) => {
                let kind =
                    if self.open_sent { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
                Err(DirCopyOutcome::Ended(cp_failed(kind, err.to_string())))
            }
        }
    }

    pub(super) fn run(mut self, open: &[u8], unpacker: &mut AsyncDirUnpacker) -> DirCopyOutcome {
        if let Err(outcome) = self.send_open(open) {
            return outcome;
        }
        loop {
            if let Some(ending) = self.ending.as_ref().filter(|e| Instant::now() >= e.until) {
                if let Some(outcome) = self.unpack_outcome.take() {
                    return outcome;
                }
                let msg = cp_unconfirmed_end_message(false, ending.error, &ending.message, false);
                return DirCopyOutcome::Ended(cp_failed(ending.error, msg));
            }
            if self.cancelled() && self.ending.is_none() {
                self.end(ExecError::Cancelled, "It was cancelled.".into());
            }
            if let Some(outcome) = self.read_once(unpacker) {
                return outcome;
            }
        }
    }

    fn end(&mut self, error: ExecError, message: String) {
        if self.ending.is_some() {
            return;
        }
        let until = Instant::now() + self.options.timing.after_cancel;
        self.ending = Some(Ending { error, message, until });
        if self.open_sent
            && let Ok(bytes) = encode_frame(FrameType::Cancel, CLIENT_STREAM_ID, &[])
        {
            let deadline = Instant::now() + self.options.timing.write.min(self.options.timing.after_cancel);
            let _ = write_all_bounded(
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
            );
        }
    }

    fn read_once(&mut self, unpacker: &mut AsyncDirUnpacker) -> Option<DirCopyOutcome> {
        let read = match self.stream.read(&mut self.read_buf) {
            Ok(0) => return Some(self.lost("The other end closed the connection.".into())),
            Ok(n) => n,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                return None;
            }
            Err(err) => return Some(self.lost(err.to_string())),
        };
        let mut cursor = 0usize;
        while cursor < read {
            let mut left = &self.read_buf[cursor..read];
            let frame = match self.decoder.next_frame(&mut left) {
                Ok(None) => return None,
                Ok(Some(frame)) => frame,
                Err(err) => return Some(self.lost(err.to_string())),
            };
            cursor = read - left.len();
            if let Some(outcome) = self.handle_frame(frame, unpacker) {
                return Some(outcome);
            }
        }
        None
    }

    fn handle_frame(&mut self, frame: Frame, unpacker: &mut AsyncDirUnpacker) -> Option<DirCopyOutcome> {
        if frame.stream_id != CLIENT_STREAM_ID {
            return Some(self.lost(format!("Unexpected stream id {}.", frame.stream_id)));
        }
        let look = self.options.timing.look;
        match frame.kind {
            FrameType::Data => {
                self.received_any_data = true;
                if self.ending.is_some() {
                    return None;
                }
                if self.saw_eof {
                    return Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::ConnectionLost,
                        "The guest sent archive data after the end-of-file marker.",
                    )));
                }
                if frame.payload.is_empty() {
                    self.saw_eof = true;
                    match unpacker.request(UnpackCmd::Finish, look) {
                        UnpackReply::Finished(stats) => self.unpacked_stats = Some(stats),
                        UnpackReply::PaxErr(err) => {
                            let outcome = pax_unpack_error_to_outcome(err);
                            self.unpack_outcome = Some(outcome);
                            self.end(ExecError::StartFailed, "Archive validation failed.".into());
                        }
                        UnpackReply::Cancelled => {
                            self.end(ExecError::Cancelled, "It was cancelled.".into());
                        }
                        UnpackReply::Ok | UnpackReply::CommitErr(_) => {
                            self.end(ExecError::StartFailed, "Unexpected unpacker response.".into());
                        }
                    }
                } else {
                    match unpacker.request(UnpackCmd::Feed(frame.payload), look) {
                        UnpackReply::Ok => {}
                        UnpackReply::PaxErr(err) => {
                            let outcome = pax_unpack_error_to_outcome(err);
                            self.unpack_outcome = Some(outcome);
                            self.end(ExecError::StartFailed, "Archive validation failed.".into());
                        }
                        UnpackReply::Cancelled => {
                            self.end(ExecError::Cancelled, "It was cancelled.".into());
                        }
                        UnpackReply::Finished(_) | UnpackReply::CommitErr(_) => {
                            self.end(ExecError::StartFailed, "Unexpected unpacker response.".into());
                        }
                    }
                }
                None
            }
            FrameType::Credit => None,
            FrameType::Result => {
                let mut said = match decode_cp_result_v2(&frame.payload) {
                    Ok(decoded) => decoded,
                    Err(err) => return Some(self.lost(err.to_string())),
                };
                let failure_kind = said.failure_kind;
                if let Some(outcome) = self.unpack_outcome.take() {
                    return Some(outcome);
                }
                let is_refusal = said.error == Some(ExecError::AgentUnreachable);
                if is_refusal && (self.received_any_data || self.saw_eof) {
                    said.error = Some(ExecError::ConnectionLost);
                }
                if let Some(ending) = self.ending.take() {
                    if is_refusal {
                        let msg = if self.received_any_data || self.saw_eof {
                            cp_unconfirmed_end_message(false, ending.error, &ending.message, true)
                        } else {
                            format!("{} Nothing was started.", ending.message)
                        };
                        return Some(DirCopyOutcome::Ended(cp_failed(ending.error, msg)));
                    }
                    return Some(DirCopyOutcome::Ended(cp_finish_ending(ending.error, ending.message, said)));
                }
                if self.cancelled() {
                    if is_refusal {
                        let msg = if self.received_any_data || self.saw_eof {
                            cp_unconfirmed_end_message(false, ExecError::Cancelled, "It was cancelled.", true)
                        } else {
                            "It was cancelled. Nothing was started.".into()
                        };
                        return Some(DirCopyOutcome::Ended(cp_failed(ExecError::Cancelled, msg)));
                    }
                    return Some(DirCopyOutcome::Ended(cp_finish_ending(
                        ExecError::Cancelled,
                        "It was cancelled.".into(),
                        said,
                    )));
                }
                if said.error.is_some() {
                    return Some(guest_failure_to_outcome(said, failure_kind, self.limits));
                }
                let Some(stats) = self.unpacked_stats else {
                    return Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::ConnectionLost,
                        "The guest finished the copy without sending the end-of-archive marker.",
                    )));
                };
                if said.files != stats.files {
                    return Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "File count mismatch: unpacked {} files, guest reported {}.",
                            stats.files, said.files
                        ),
                    )));
                }
                if said.bytes != stats.bytes {
                    return Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Byte count mismatch: unpacked {} bytes, guest reported {}.",
                            stats.bytes, said.bytes
                        ),
                    )));
                }
                match unpacker.request(UnpackCmd::Commit, look) {
                    UnpackReply::Ok => Some(DirCopyOutcome::Ended(CpResult {
                        error: None,
                        message: said.message,
                        files: stats.files,
                        bytes: stats.bytes,
                        skipped: said.skipped,
                    })),
                    UnpackReply::CommitErr(CommitError::Cancelled) | UnpackReply::Cancelled => {
                        Some(DirCopyOutcome::Ended(cp_failed(ExecError::Cancelled, "It was cancelled.")))
                    }
                    UnpackReply::CommitErr(CommitError::Io(err)) => Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::StartFailed,
                        format!("Could not finalize destination folder: {err}."),
                    ))),
                    UnpackReply::PaxErr(err) => Some(pax_unpack_error_to_outcome(err)),
                    UnpackReply::Finished(_) => Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::StartFailed,
                        "Unexpected commit response.",
                    ))),
                }
            }
            other => Some(self.lost(format!("Unexpected {other:?} frame on recursive cp_out stream."))),
        }
    }

    fn lost(&mut self, message: String) -> DirCopyOutcome {
        if let Some(outcome) = self.unpack_outcome.take() {
            return outcome;
        }
        if let Some(ending) = self.ending.take() {
            let msg = cp_unconfirmed_end_message(false, ending.error, &ending.message, true);
            return DirCopyOutcome::Ended(cp_failed(ending.error, msg));
        }
        if self.cancelled() {
            if !self.open_sent {
                return DirCopyOutcome::Ended(cp_cancelled_before_start());
            }
            let msg = cp_unconfirmed_end_message(false, ExecError::Cancelled, "It was cancelled.", true);
            return DirCopyOutcome::Ended(cp_failed(ExecError::Cancelled, msg));
        }
        let kind = if self.open_sent { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
        DirCopyOutcome::Ended(cp_failed(kind, message))
    }
}
