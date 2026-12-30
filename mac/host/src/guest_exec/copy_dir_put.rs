// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Upload half of recursive `cp`: packs a folder on a thread of its own and streams it to the guest.

use crate::guest_exec::connect::GuestStream;
use crate::guest_exec::copy::{CP_PUT_CANCEL_WAIT, CpOptions, SOURCE_WAIT_CAP};
use crate::guest_exec::copy_dir::{DirCopyOutcome, guest_failure_to_outcome};
use crate::guest_exec::copy_dir_fs::{OpenedLocalDir, readdir_sorted_bounded};
use crate::guest_exec::copy_fs::{
    AnchoredDir, PUT_UNCONFIRMED_CLEANUP_WARNING, clear_nonblock, cp_cancelled_before_start, cp_failed,
    cp_finish_ending, cp_unconfirmed_end_message, fstat_fd, is_dir_mode, is_lnk_mode, is_reg_mode,
};
use crate::guest_exec::copy_io::{
    ManagedWorker, WORKER_JOIN_GRACE, WorkerExitGuard, WorkerTracker, reserve_slot,
};
use crate::guest_exec::v2_client::{BoundedWrite, Ending, FrameWriteError, READ_PIECE, write_all_bounded};
use guesthouse_guest_exec::pax::{
    MAX_DIR_DEPTH, PaxError, PaxLimits, PaxStats, PaxWriter, validate_pack_component,
};
use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, V2FrameDecoder, decode_cp_result_v2};

const MODE_BITS: u32 = 0o777;
use guesthouse_guest_exec::{
    CpResult, CreditPayload, ExecError, Frame, FrameType, MAX_PAYLOAD_LEN, encode_frame,
};
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

const PACK_CHANNEL_DEPTH: usize = 4;
const CHANNEL_POLL: Duration = Duration::from_millis(10);
const FRAME_WAIT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DirPackError {
    Cancelled,
    Symlink(String),
    Hidden(String),
    SpecialFile(String),
    MountBoundary(String),
    EntryLimit(u64),
    SizeLimit(u64),
    MetadataLimit(String),
    UnsafePath(String),
    Io(String),
}

impl DirPackError {
    pub(super) fn from_pax(err: PaxError) -> Self {
        match err {
            PaxError::HiddenPath(msg) => Self::Hidden(msg),
            PaxError::EntryLimitExceeded { max_entries } => Self::EntryLimit(max_entries),
            PaxError::SizeLimitExceeded { max_bytes } => Self::SizeLimit(max_bytes),
            PaxError::PaxHeaderLimitExceeded { .. } | PaxError::PathTableLimitExceeded { .. } => {
                Self::MetadataLimit(err.to_string())
            }
            PaxError::UnsafePath(msg) => Self::UnsafePath(msg),
            PaxError::Io(msg) => Self::Io(msg),
            other => Self::Io(other.to_string()),
        }
    }
}

struct CancelFileReader<'a> {
    file: File,
    cancel: &'a AtomicBool,
    stop: &'a AtomicBool,
}

impl Read for CancelFileReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let stopped = || self.cancel.load(Ordering::Acquire) || self.stop.load(Ordering::Acquire);
        // Never `Interrupted`: whoever reads tries again on that, and would never return.
        if stopped() {
            return Err(io::Error::other("cancelled"));
        }
        loop {
            match self.file.read(buf) {
                Err(err) if err.kind() == ErrorKind::Interrupted => {
                    if stopped() {
                        return Err(io::Error::other("cancelled"));
                    }
                }
                other => return other,
            }
        }
    }
}

/// Walks an open local directory strictly handle-relative and packs regular files and directories
/// into `writer` in deterministic sorted order.
pub(crate) fn pack_dir_to_writer<W: Write>(
    root: &OpenedLocalDir,
    limits: PaxLimits,
    enforce_same_dev: bool,
    cancel: &AtomicBool,
    stop: &AtomicBool,
    writer: &mut PaxWriter<W>,
) -> Result<(), DirPackError> {
    let mut seen_entries = 0u64;
    pack_dir_level(
        &root.dir,
        &root.read_fd,
        "",
        0,
        root.root_dev,
        limits,
        enforce_same_dev,
        cancel,
        stop,
        &mut seen_entries,
        writer,
    )
}

#[allow(clippy::too_many_arguments)]
fn pack_dir_level<W: Write>(
    dir: &AnchoredDir,
    read_fd: &OwnedFd,
    prefix: &str,
    depth: usize,
    root_dev: u64,
    limits: PaxLimits,
    enforce_same_dev: bool,
    cancel: &AtomicBool,
    stop: &AtomicBool,
    seen_entries: &mut u64,
    writer: &mut PaxWriter<W>,
) -> Result<(), DirPackError> {
    let stopped = || cancel.load(Ordering::Acquire) || stop.load(Ordering::Acquire);
    if stopped() {
        return Err(DirPackError::Cancelled);
    }
    let remaining_budget = limits.max_entries.saturating_sub(*seen_entries);
    let names = match readdir_sorted_bounded(read_fd, Some(cancel), Some(stop), Some(remaining_budget)) {
        Ok(names) => names,
        Err(_) if stopped() => return Err(DirPackError::Cancelled),
        Err(err) if err.kind() == ErrorKind::FileTooLarge => {
            return Err(DirPackError::EntryLimit(limits.max_entries));
        }
        Err(err) => return Err(DirPackError::Io(err.to_string())),
    };
    // Empty leaf directories at depth == MAX_DIR_DEPTH (128) are valid; any entry inside would have
    // depth 129 and is refused, matching shared PAX path validation.
    if !names.is_empty() && depth >= MAX_DIR_DEPTH {
        return Err(DirPackError::UnsafePath("directory exceeds maximum nesting depth".into()));
    }
    // Charge the full directory listing immediately so recursive ancestor listings cannot exceed
    // the configured entry budget across nested levels.
    *seen_entries = seen_entries.saturating_add(names.len() as u64);
    for name in names {
        if stopped() {
            return Err(DirPackError::Cancelled);
        }
        let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
        validate_pack_component(&name, limits.allow_hidden).map_err(DirPackError::from_pax)?;

        let st = dir.fstatat_nofollow(&name).map_err(|err| DirPackError::Io(err.to_string()))?;
        if is_lnk_mode(st.st_mode) {
            return Err(DirPackError::Symlink(rel));
        }
        if is_dir_mode(st.st_mode) {
            let child_read_fd = match dir.open_sub_dir_read_nofollow(&name) {
                Ok(fd) => fd,
                Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                    return Err(DirPackError::Symlink(rel));
                }
                Err(err) => return Err(DirPackError::Io(err.to_string())),
            };
            let child_st = fstat_fd(&child_read_fd).map_err(|err| DirPackError::Io(err.to_string()))?;
            if !is_dir_mode(child_st.st_mode) {
                return Err(DirPackError::SpecialFile(rel));
            }
            if enforce_same_dev && (child_st.st_dev as u64) != root_dev {
                return Err(DirPackError::MountBoundary(rel));
            }
            let mode = (child_st.st_mode as u32) & MODE_BITS;
            writer.write_dir(&rel, mode).map_err(DirPackError::from_pax)?;
            let child_dir = match dir.open_sub_dir_nofollow(&name) {
                Ok(handle) => handle,
                Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                    return Err(DirPackError::Symlink(rel));
                }
                Err(err) => return Err(DirPackError::Io(err.to_string())),
            };
            let (child_dev, child_ino) = child_dir.dev_ino().map_err(|e| DirPackError::Io(e.to_string()))?;
            if (child_dev, child_ino) != (child_st.st_dev as u64, child_st.st_ino as u64) {
                return Err(DirPackError::Io("source directory was replaced while packing".into()));
            }
            pack_dir_level(
                &child_dir,
                &child_read_fd,
                &rel,
                depth + 1,
                root_dev,
                limits,
                enforce_same_dev,
                cancel,
                stop,
                seen_entries,
                writer,
            )?;
        } else if is_reg_mode(st.st_mode) {
            let file_fd = match dir.open_file_nofollow(&name, true) {
                Ok(fd) => fd,
                Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                    return Err(DirPackError::Symlink(rel));
                }
                Err(err) => return Err(DirPackError::Io(err.to_string())),
            };
            let file_st = fstat_fd(&file_fd).map_err(|err| DirPackError::Io(err.to_string()))?;
            if !is_reg_mode(file_st.st_mode) {
                return Err(DirPackError::SpecialFile(rel));
            }
            if enforce_same_dev && (file_st.st_dev as u64) != root_dev {
                return Err(DirPackError::MountBoundary(rel));
            }
            clear_nonblock(&file_fd);
            let size = u64::try_from(file_st.st_size).unwrap_or(0);
            let mode = (file_st.st_mode as u32) & MODE_BITS;
            let mut reader = CancelFileReader { file: File::from(file_fd), cancel, stop };
            let write_res = (|| -> Result<(), PaxError> {
                writer.begin_file(&rel, size, mode)?;
                let mut chunk = [0u8; 64 * 1024];
                let mut left = size;
                while left > 0 {
                    let want = usize::try_from(left).unwrap_or(chunk.len()).min(chunk.len());
                    let n = reader.read(&mut chunk[..want]).map_err(|e| PaxError::Io(e.to_string()))?;
                    if n == 0 {
                        return Err(PaxError::Io("unexpected EOF while reading file".into()));
                    }
                    writer.write_file_chunk(&chunk[..n])?;
                    left -= n as u64;
                }
                writer.end_file()
            })();
            write_res.map_err(|err| {
                if stopped() { DirPackError::Cancelled } else { DirPackError::from_pax(err) }
            })?;
        } else {
            return Err(DirPackError::SpecialFile(rel));
        }
    }
    Ok(())
}

enum PackEvent {
    Data(Vec<u8>),
    Finished(PaxStats),
    Err(DirPackError),
}

struct ChannelWriter {
    tx: SyncSender<PackEvent>,
    buf: Vec<u8>,
    cancel: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl ChannelWriter {
    fn new(tx: SyncSender<PackEvent>, cancel: Arc<AtomicBool>, stop: Arc<AtomicBool>) -> Self {
        Self { tx, buf: Vec::with_capacity(MAX_PAYLOAD_LEN), cancel, stop }
    }

    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(MAX_PAYLOAD_LEN));
        self.send_blocking(PackEvent::Data(chunk))
    }

    fn send_blocking(&self, mut event: PackEvent) -> io::Result<()> {
        loop {
            if self.cancel.load(Ordering::Acquire) || self.stop.load(Ordering::Acquire) {
                // Not `Interrupted`: `write_all` tries again on that, and would never return.
                return Err(io::Error::other("cancelled"));
            }
            match self.tx.try_send(event) {
                Ok(()) => return Ok(()),
                Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                    event = returned;
                    thread::sleep(CHANNEL_POLL);
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    return Err(io::Error::from(ErrorKind::BrokenPipe));
                }
            }
        }
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        let total = data.len();
        while !data.is_empty() {
            let space = MAX_PAYLOAD_LEN - self.buf.len();
            let take = space.min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == MAX_PAYLOAD_LEN {
                self.flush_chunk()?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_chunk()
    }
}

pub(super) struct AsyncDirPacker {
    rx: Option<Receiver<PackEvent>>,
    stop: Arc<AtomicBool>,
    worker: Option<ManagedWorker<()>>,
}

impl AsyncDirPacker {
    pub(super) fn start(
        opened: OpenedLocalDir,
        limits: PaxLimits,
        enforce_same_dev: bool,
        cancel: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        look: Duration,
    ) -> Result<Self, CpResult> {
        let slot = reserve_slot(&cancel, look)?;
        let (tx, rx) = sync_channel::<PackEvent>(PACK_CHANNEL_DEPTH);
        let worker_stop = stop.clone();
        let tracker = Arc::new(WorkerTracker::new());
        let worker_tracker = tracker.clone();
        let handle = thread::Builder::new()
            .name("cp-dir-pack".into())
            .spawn(move || {
                let _exit_guard = WorkerExitGuard::new(worker_tracker, slot);
                let combined_cancel = cancel;
                let writer_sink =
                    ChannelWriter::new(tx.clone(), combined_cancel.clone(), worker_stop.clone());
                let mut pax = PaxWriter::new(writer_sink, limits);
                let res = pack_dir_to_writer(
                    &opened,
                    limits,
                    enforce_same_dev,
                    &combined_cancel,
                    &worker_stop,
                    &mut pax,
                );
                match res {
                    Ok(()) => match pax.finish() {
                        Ok((_, stats)) => {
                            let _ = tx.send(PackEvent::Finished(stats));
                        }
                        Err(err) => {
                            let _ = tx.send(PackEvent::Err(map_pax_pack_err(err)));
                        }
                    },
                    Err(err) => {
                        let _ = tx.send(PackEvent::Err(err));
                    }
                }
                Some(())
            })
            .map_err(|err| cp_failed(ExecError::StartFailed, err.to_string()))?;
        Ok(Self { rx: Some(rx), stop, worker: Some(ManagedWorker::new(tracker, handle)) })
    }

    fn poll(&mut self, wait: Duration) -> Option<PackEvent> {
        let rx = self.rx.as_ref()?;
        match rx.try_recv() {
            Ok(ev) => Some(ev),
            Err(TryRecvError::Empty) => match rx.recv_timeout(wait) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    self.rx = None;
                    Some(PackEvent::Err(DirPackError::Io("directory packer stopped unexpectedly".into())))
                }
            },
            Err(TryRecvError::Disconnected) => {
                self.rx = None;
                Some(PackEvent::Err(DirPackError::Io("directory packer stopped unexpectedly".into())))
            }
        }
    }

    fn abandon(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.rx = None;
    }

    pub(super) fn close(mut self) {
        self.abandon();
        if let Some(worker) = self.worker.take() {
            let _ = worker.finish(WORKER_JOIN_GRACE);
        }
    }
}

fn map_pax_pack_err(err: PaxError) -> DirPackError {
    DirPackError::from_pax(err)
}

pub(super) fn dir_pack_error_to_outcome(err: DirPackError) -> DirCopyOutcome {
    match err {
        DirPackError::Cancelled => {
            DirCopyOutcome::Ended(cp_failed(ExecError::Cancelled, "It was cancelled."))
        }
        DirPackError::Symlink(path) => DirCopyOutcome::PolicyRefused {
            skipped: vec![path],
            message: "The directory contains a symbolic link, which is never followed.".into(),
        },
        DirPackError::Hidden(_) => DirCopyOutcome::PermissionDenied(
            "The folder contains a hidden file or folder, which isn't allowed for this folder.".into(),
        ),
        DirPackError::MountBoundary(path) => {
            DirCopyOutcome::PermissionDenied(format!("Refusing to cross filesystem boundary at '{path}'."))
        }
        DirPackError::SpecialFile(path) => DirCopyOutcome::PermissionDenied(format!(
            "Refusing to copy non-regular file (FIFO, device, or socket) at '{path}'."
        )),
        DirPackError::EntryLimit(limit) => {
            DirCopyOutcome::TooLarge(format!("The folder exceeds the copy limit of {limit} entries."))
        }
        DirPackError::SizeLimit(limit) => {
            DirCopyOutcome::TooLarge(format!("The folder exceeds the copy limit of {limit} bytes."))
        }
        DirPackError::MetadataLimit(msg) => DirCopyOutcome::TooLarge(msg),
        DirPackError::UnsafePath(msg) => {
            DirCopyOutcome::PermissionDenied(format!("Unsafe file name in folder: {msg}."))
        }
        DirPackError::Io(msg) => DirCopyOutcome::Ended(cp_failed(ExecError::StartFailed, msg)),
    }
}

pub(super) struct DirPutSession<'a> {
    stream: &'a mut dyn GuestStream,
    options: &'a CpOptions,
    limits: PaxLimits,
    decoder: V2FrameDecoder,
    read_buf: Vec<u8>,
    open_sent: bool,
    ending: Option<Ending>,
    /// Cancelled mid-frame; let the remainder of the current frame drain before sending `CANCEL`.
    cancels_after_frame: bool,
    deaf: Option<(String, Instant)>,
    pack_error: Option<DirPackError>,
    packed_stats: Option<PaxStats>,
    eof_queued: bool,
    eof_sent: bool,
    saw_credit: bool,
    out_buf: Vec<u8>,
    out_pos: usize,
    write_stall_since: Option<Instant>,
}

impl<'a> DirPutSession<'a> {
    pub(super) fn new(stream: &'a mut dyn GuestStream, options: &'a CpOptions, limits: PaxLimits) -> Self {
        Self {
            stream,
            options,
            limits,
            decoder: V2FrameDecoder::new(),
            read_buf: vec![0; READ_PIECE],
            open_sent: false,
            ending: None,
            cancels_after_frame: false,
            deaf: None,
            pack_error: None,
            packed_stats: None,
            eof_queued: false,
            eof_sent: false,
            saw_credit: false,
            out_buf: Vec::new(),
            out_pos: 0,
            write_stall_since: None,
        }
    }

    fn cancel_wait(&self) -> Duration {
        self.options.put_cancel_wait.unwrap_or(CP_PUT_CANCEL_WAIT)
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
                    Err(DirCopyOutcome::Ended(cp_failed(
                        ExecError::Cancelled,
                        format!("It was cancelled. {PUT_UNCONFIRMED_CLEANUP_WARNING}"),
                    )))
                }
            }
            Err(FrameWriteError::Io(err)) => {
                let kind =
                    if self.open_sent { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
                Err(DirCopyOutcome::Ended(cp_failed(kind, err.to_string())))
            }
        }
    }

    pub(super) fn run(mut self, open: &[u8], packer: &mut AsyncDirPacker) -> DirCopyOutcome {
        if let Err(outcome) = self.send_open(open) {
            return outcome;
        }
        let mut pending: Option<(Vec<u8>, usize)> = None;
        let poll_wait = self.options.timing.look.min(SOURCE_WAIT_CAP);

        loop {
            if let Some(outcome) = self.check_deadlines() {
                return outcome;
            }
            if self.cancelled() && self.ending.is_none() {
                packer.abandon();
                self.cancel_put();
            }
            if self.stream.has_readable()
                && let Some(outcome) = self.read_once()
            {
                return outcome;
            }
            if self.out_pos < self.out_buf.len() {
                if !self.try_write_outgoing() {
                    if self.cancelled() && self.ending.is_none() {
                        packer.abandon();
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
                                && let Some(outcome) = self.read_once()
                            {
                                return outcome;
                            }
                        } else if let Some(outcome) = self.read_once() {
                            return outcome;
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
                if pending.is_none()
                    && let Some(event) = packer.poll(poll_wait)
                {
                    match event {
                        PackEvent::Data(bytes) => pending = Some((bytes, 0)),
                        PackEvent::Finished(stats) => {
                            self.packed_stats = Some(stats);
                            if let Err(err) = self.queue_frame(FrameType::Data, &[]) {
                                return self.lost(err.to_string());
                            }
                            self.eof_queued = true;
                            continue;
                        }
                        PackEvent::Err(err) => {
                            self.pack_error = Some(err.clone());
                            let msg = match dir_pack_error_to_outcome(err) {
                                DirCopyOutcome::TooLarge(m)
                                | DirCopyOutcome::PermissionDenied(m)
                                | DirCopyOutcome::PolicyRefused { message: m, .. }
                                | DirCopyOutcome::Invalid(m) => m,
                                DirCopyOutcome::Ended(res)
                                | DirCopyOutcome::GuestFailure { cli: res, .. } => {
                                    res.message.unwrap_or_default()
                                }
                            };
                            self.end(ExecError::StartFailed, msg);
                            continue;
                        }
                    }
                }
                if let Some((buf, pos)) = pending.as_mut() {
                    let take = (buf.len() - *pos).min(MAX_PAYLOAD_LEN);
                    let chunk = &buf[*pos..*pos + take];
                    *pos += take;
                    let queued = self.queue_frame(FrameType::Data, chunk);
                    if *pos == buf.len() {
                        pending = None;
                    }
                    if let Err(err) = queued {
                        return self.lost(err.to_string());
                    }
                    continue;
                }
            }
            if let Some(outcome) = self.read_once() {
                return outcome;
            }
        }
    }

    fn is_ending_over(&self) -> bool {
        self.ending.as_ref().is_some_and(|e| Instant::now() >= e.until)
    }

    fn check_deadlines(&mut self) -> Option<DirCopyOutcome> {
        if self.is_ending_over()
            && let Some(ending) = &self.ending
        {
            if let Some(pack_err) = self.pack_error.take() {
                return Some(dir_pack_error_to_outcome(pack_err));
            }
            let message = cp_unconfirmed_end_message(true, ending.error, &ending.message, false);
            return Some(DirCopyOutcome::Ended(cp_failed(ending.error, message)));
        }
        if let Some((message, _)) = self.deaf.take_if(|(_, until)| Instant::now() >= *until) {
            return Some(self.lost(message));
        }
        None
    }

    fn cancel_put(&mut self) {
        if self.out_pos == 0 {
            self.eof_queued = false;
            self.out_buf.clear();
            self.end(ExecError::Cancelled, "It was cancelled.".into());
        } else {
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
        if self.open_sent && self.out_pos == 0 && self.deaf.is_none() {
            self.out_buf.clear();
            self.tell_cancel();
        }
    }

    fn tell_cancel(&mut self) {
        if self.deaf.is_some() {
            return;
        }
        let Ok(bytes) = encode_frame(FrameType::Cancel, CLIENT_STREAM_ID, &[]) else {
            return;
        };
        let deadline = Instant::now() + self.options.timing.write.min(self.cancel_wait());
        if let Err(FrameWriteError::Io(err)) = write_all_bounded(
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
            self.deaf = Some((err.to_string(), Instant::now() + self.options.timing.after_cancel));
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
                    self.mark_deaf(io::Error::from(ErrorKind::WriteZero).to_string());
                    return true;
                }
                Ok(written) => {
                    self.out_pos += written;
                    self.write_stall_since = None;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    let since = *self.write_stall_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= self.options.timing.write {
                        self.mark_deaf("Timed out writing to the guest.".into());
                        return true;
                    }
                    return false;
                }
                Err(err) => {
                    self.mark_deaf(err.to_string());
                    return true;
                }
            }
        }
        self.out_buf.clear();
        self.out_pos = 0;
        self.write_stall_since = None;
        true
    }

    fn mark_deaf(&mut self, message: String) {
        self.out_buf.clear();
        self.out_pos = 0;
        self.write_stall_since = None;
        if self.deaf.is_none() {
            self.deaf = Some((message, Instant::now() + self.options.timing.after_cancel));
        }
    }

    fn read_once(&mut self) -> Option<DirCopyOutcome> {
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
            if let Some(outcome) = self.handle_frame(frame) {
                return Some(outcome);
            }
        }
        None
    }

    fn handle_frame(&mut self, frame: Frame) -> Option<DirCopyOutcome> {
        if frame.stream_id != CLIENT_STREAM_ID {
            return Some(self.lost(format!("Unexpected stream id {}.", frame.stream_id)));
        }
        match frame.kind {
            FrameType::Credit => match CreditPayload::decode(&frame.payload) {
                Ok(CreditPayload(bytes)) if bytes > 0 => {
                    self.saw_credit = true;
                    None
                }
                Ok(_) => Some(self.lost("Invalid zero credit grant from broker.".into())),
                Err(err) => Some(self.lost(err.to_string())),
            },
            FrameType::Result => {
                let mut said = match decode_cp_result_v2(&frame.payload) {
                    Ok(decoded) => decoded,
                    Err(err) => return Some(self.lost(err.to_string())),
                };
                let failure_kind = said.failure_kind;
                if let Some(pack_err) = self.pack_error.take() {
                    return Some(dir_pack_error_to_outcome(pack_err));
                }
                let is_refusal = said.error == Some(ExecError::AgentUnreachable);
                let saw_guest_progress = self.saw_credit || said.bytes > 0 || said.files > 0;
                if is_refusal && saw_guest_progress {
                    said.error = Some(ExecError::ConnectionLost);
                }
                if let Some(ending) = self.ending.take() {
                    if ending.error == ExecError::Cancelled
                        && self.eof_sent
                        && said.error.is_none()
                        && let Some(stats) = self.packed_stats
                        && said.files == stats.files
                        && said.bytes == stats.bytes
                    {
                        return Some(DirCopyOutcome::Ended(CpResult {
                            error: None,
                            message: said.message,
                            files: stats.files,
                            bytes: stats.bytes,
                            skipped: said.skipped,
                        }));
                    }
                    if is_refusal {
                        let msg = if saw_guest_progress {
                            cp_unconfirmed_end_message(true, ending.error, &ending.message, true)
                        } else {
                            format!("{} Nothing was started.", ending.message)
                        };
                        return Some(DirCopyOutcome::Ended(cp_failed(ending.error, msg)));
                    }
                    return Some(DirCopyOutcome::Ended(cp_finish_ending(ending.error, ending.message, said)));
                }
                if self.cancelled() && is_refusal {
                    let msg = if saw_guest_progress {
                        cp_unconfirmed_end_message(true, ExecError::Cancelled, "It was cancelled.", true)
                    } else {
                        "It was cancelled. Nothing was started.".into()
                    };
                    return Some(DirCopyOutcome::Ended(cp_failed(ExecError::Cancelled, msg)));
                }
                if said.error.is_some() {
                    return Some(guest_failure_to_outcome(said, failure_kind, self.limits));
                }
                let Some(stats) = self.packed_stats else {
                    return Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::ConnectionLost,
                        "The guest finished the copy before receiving the entire folder archive.",
                    )));
                };
                if !self.eof_sent {
                    return Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::ConnectionLost,
                        "The guest finished the copy before the end-of-archive marker was sent.",
                    )));
                }
                if said.files != stats.files {
                    return Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "File count mismatch: sent {} files, guest reported {}.",
                            stats.files, said.files
                        ),
                    )));
                }
                if said.bytes != stats.bytes {
                    return Some(DirCopyOutcome::Ended(cp_failed(
                        ExecError::ConnectionLost,
                        format!(
                            "Byte count mismatch: sent {} bytes, guest reported {}.",
                            stats.bytes, said.bytes
                        ),
                    )));
                }
                Some(DirCopyOutcome::Ended(CpResult {
                    error: None,
                    message: said.message,
                    files: stats.files,
                    bytes: stats.bytes,
                    skipped: said.skipped,
                }))
            }
            other => Some(self.lost(format!("Unexpected {other:?} frame on recursive cp_in stream."))),
        }
    }

    fn lost(&mut self, message: String) -> DirCopyOutcome {
        if let Some(pack_err) = self.pack_error.take() {
            return dir_pack_error_to_outcome(pack_err);
        }
        if let Some(ending) = self.ending.take() {
            let msg = cp_unconfirmed_end_message(true, ending.error, &ending.message, true);
            return DirCopyOutcome::Ended(cp_failed(ending.error, msg));
        }
        if self.cancelled() {
            if !self.open_sent {
                return DirCopyOutcome::Ended(cp_cancelled_before_start());
            }
            let msg = cp_unconfirmed_end_message(true, ExecError::Cancelled, "It was cancelled.", true);
            return DirCopyOutcome::Ended(cp_failed(ExecError::Cancelled, msg));
        }
        let kind = if self.open_sent { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
        DirCopyOutcome::Ended(cp_failed(kind, message))
    }
}
