//! Single-file copy to and from a guest over the `guesthouse-guest-exec` wire v1 protocol.
//!
//! - [`run_cp_get`] pulls one file from the guest into an exclusive temporary file inside the
//!   anchored target directory (`openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
//!   RESOLVE_NO_MAGICLINKS`), flushes it with `sync_all()`, re-checks cancellation before
//!   `renameat`, and atomically renames it over the final name only after BOTH an empty `DATA` EOF
//!   frame AND a `RESULT` with `error == None` and `files == 1` arrive.
//! - [`run_cp_put`] opens a local regular file safely beneath its anchored parent directory
//!   (refusing symlinks on the final component, directories, and non-regular files) and streams
//!   fixed 64 KiB `DATA` frames obeying guest `CREDIT` (`O(1)` memory regardless of file size).
//! - Local filesystem operations run on dedicated background workers (`copy_io`) with bounded
//!   channels and buffer pools so stalled disk I/O never blocks cancellation.
//!
//! Folder copy is intentionally not implemented in v1 until the folder entry format is confirmed.

use crate::guest_exec::client::Timing;
use crate::guest_exec::clock::CopyWait;
use crate::guest_exec::connect::{AGENT_BACK_WITHIN, GuestConnector, GuestStream, Patience, ask_until_there};
use crate::guest_exec::copy_fs::{
    CpSink, PUT_UNCONFIRMED_CLEANUP_WARNING, cp_cancelled_before_start as cancelled_before_start, cp_failed,
    cp_finish_ending, cp_unconfirmed_end_message, merge_cleanup_warning, resolve_remote_dst,
};
use crate::guest_exec::copy_io::{AsyncCpSink, AsyncCpSource, SourcePoll, sink_error_to_pair};
use crate::guest_exec::copy_mcp::{in_time, try_copy};
use crate::guest_exec::v2_client::{run_cp_get_v2, run_cp_put_v2};
use crate::random::random_bytes;
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    ClientEvent, ClientSession, CpOpen, CpPutOpen, CpResult, CreditPayload, CreditReturn, ExecError,
    FrameDecoder, FrameType, Hello, LostStream, MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_frame,
};
use std::io::{self, ErrorKind, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// One copy stream per client connection.
const MAX_STREAMS: u32 = 1;
/// Maximum poll slice while waiting for the next local source chunk before checking cancel / guest.
pub(crate) const SOURCE_WAIT_CAP: Duration = Duration::from_millis(5);
/// Wait budget after `CANCEL` on `CpPut`, exceeding Windows (2.2s + 5.0s) and Linux (1.5s + 1.0s) cleanup.
pub(crate) const CP_PUT_CANCEL_WAIT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Default)]
pub struct CpOptions {
    /// Set by Ctrl+C (`SIGINT`/`SIGTERM`).
    pub cancel: Arc<AtomicBool>,
    pub timing: Timing,
    /// As with a command: see [`ExecOptions::wait`](super::ExecOptions::wait).
    pub wait: Option<Duration>,
    /// What a try has to end in once it reached the agent, for a copy whose time is none of the wait.
    pub(crate) each_try: Option<Duration>,
    /// Optional override for `CpPut` cancel-confirmation wait (defaults to [`CP_PUT_CANCEL_WAIT`]).
    pub(crate) put_cancel_wait: Option<Duration>,
    /// The same for the rest of the frame that a cancelled copy over `agent.sock` was in the middle of.
    pub(crate) put_frame_wait: Option<Duration>,
}

/// Copies one file from the guest (`remote_src`) to the host (`local_dst`) using anchored atomic
/// writes inside the target directory.
pub fn run_cp_get(
    connector: &dyn GuestConnector,
    remote_src: &str,
    local_dst: &str,
    options: &CpOptions,
) -> CpResult {
    if remote_src.is_empty() {
        return cp_failed(ExecError::StartFailed, "The remote source path cannot be empty.");
    }
    if options.cancel.load(Ordering::Acquire) {
        return cancelled_before_start();
    }
    let sink = match AsyncCpSink::open_local(
        remote_src.to_owned(),
        local_dst.to_owned(),
        connector.path_style(),
        options.cancel.clone(),
        options.timing.look,
    ) {
        Ok(sink) => sink,
        Err(result) => return result,
    };
    let (result, _) = run_cp_get_with_async_sink(connector, remote_src, sink, options);
    result
}

/// Streams one file from the guest into `sink`, committing only when BOTH empty `DATA` EOF and
/// `RESULT { error: None, files: 1 }` arrive without cancellation. Returns the sink back when the
/// background I/O worker finished without being abandoned.
#[cfg(test)]
pub(crate) fn run_cp_get_to_sink<S: CpSink + Send + 'static>(
    connector: &dyn GuestConnector,
    remote_src: &str,
    sink: S,
    options: &CpOptions,
) -> (CpResult, Option<S>) {
    if remote_src.is_empty() {
        return (cp_failed(ExecError::StartFailed, "The remote source path cannot be empty."), Some(sink));
    }
    if options.cancel.load(Ordering::Acquire) {
        return (cancelled_before_start(), Some(sink));
    }
    let async_sink = match AsyncCpSink::from_sink(sink, options.cancel.clone(), options.timing.look) {
        Ok(sink) => sink,
        Err(result) => return (result, None),
    };
    run_cp_get_with_async_sink(connector, remote_src, async_sink, options)
}

pub(crate) fn run_cp_get_with_async_sink<S: CpSink + Send + 'static>(
    connector: &dyn GuestConnector,
    remote_src: &str,
    mut sink: AsyncCpSink<S>,
    options: &CpOptions,
) -> (CpResult, Option<S>) {
    if options.cancel.load(Ordering::Acquire) {
        let (returned, warning) = sink.close();
        return (merge_cleanup_warning(cancelled_before_start(), warning), returned);
    }
    let get = OpenKind::CpGet(CpOpen { path: remote_src.to_owned(), recursive: false });
    let wait_until = options.wait.and_then(|wait| Instant::now().checked_add(wait));
    let patience = Patience::of(options.wait, AGENT_BACK_WITHIN);
    let result = ask_until_there(connector, &options.cancel, patience, || {
        try_copy(
            connector,
            &get,
            options,
            wait_until,
            &mut sink,
            |s, open, sink, w| CpClient::new(s, options, false).run_v1(open, w, |c, _| c.run_get(sink)),
            |s, open, sink| run_cp_get_v2(s, open, sink, options),
        )
    });
    let (returned, warning) = sink.close();
    (merge_cleanup_warning(result, warning), returned)
}

/// Copies one local regular file (`local_src`) to the guest (`remote_dst`), streaming in fixed
/// 64 KiB chunks obeying guest `CREDIT`.
pub fn run_cp_put(
    connector: &dyn GuestConnector,
    local_src: &str,
    remote_dst: &str,
    options: &CpOptions,
) -> CpResult {
    let wait_until = options.wait.and_then(|wait| Instant::now().checked_add(wait));
    // Each try reads the file from its start.
    ask_until_there(connector, &options.cancel, Patience::of(options.wait, AGENT_BACK_WITHIN), || {
        put_once(connector, local_src, remote_dst, options, wait_until)
    })
}

fn put_once(
    connector: &dyn GuestConnector,
    local_src: &str,
    remote_dst: &str,
    options: &CpOptions,
    wait_until: Option<Instant>,
) -> CpResult {
    if options.cancel.load(Ordering::Acquire) {
        return cancelled_before_start();
    }
    let (source, size, basename) =
        match AsyncCpSource::open_local(local_src.to_owned(), options.cancel.clone(), options.timing.look) {
            Ok(opened) => opened,
            Err(result) => return result,
        };
    let effective_dst = match resolve_remote_dst(remote_dst, &basename, connector.path_style()) {
        Ok(dst) => dst,
        Err(message) => {
            let _ = source.close();
            return cp_failed(ExecError::StartFailed, message);
        }
    };
    let (result, _) =
        run_cp_put_with_async_source(connector, source, &effective_dst, Some(size), options, wait_until);
    result
}

/// Streams file bytes from `reader` into the guest at `remote_dst` in fixed 64 KiB chunks obeying
/// guest `CREDIT`. Returns the reader back when the background I/O worker reached EOF/error or
/// never started reading.
#[cfg(test)]
pub(crate) fn run_cp_put_from_reader<R: Read + Send + 'static>(
    connector: &dyn GuestConnector,
    reader: R,
    remote_dst: &str,
    size_hint: Option<u64>,
    options: &CpOptions,
) -> (CpResult, Option<R>) {
    if remote_dst.is_empty() {
        return (
            cp_failed(ExecError::StartFailed, "The remote destination path cannot be empty."),
            Some(reader),
        );
    }
    if options.cancel.load(Ordering::Acquire) {
        return (cancelled_before_start(), Some(reader));
    }
    let source = match AsyncCpSource::from_reader(reader, options.cancel.clone(), options.timing.look) {
        Ok(source) => source,
        Err(result) => return (result, None),
    };
    let wait_until = options.wait.and_then(|wait| Instant::now().checked_add(wait));
    run_cp_put_with_async_source(connector, source, remote_dst, size_hint, options, wait_until)
}

pub(crate) fn run_cp_put_with_async_source<R: Read + Send + 'static>(
    connector: &dyn GuestConnector,
    mut source: AsyncCpSource<R>,
    remote_dst: &str,
    size_hint: Option<u64>,
    options: &CpOptions,
    wait_until: Option<Instant>,
) -> (CpResult, Option<R>) {
    if remote_dst.is_empty() {
        let returned = source.close();
        return (cp_failed(ExecError::StartFailed, "The remote destination path cannot be empty."), returned);
    }
    if options.cancel.load(Ordering::Acquire) {
        let returned = source.close();
        return (cancelled_before_start(), returned);
    }
    let put =
        OpenKind::CpPut(CpPutOpen { path: remote_dst.to_owned(), size_hint, mode: None, recursive: false });
    let result = try_copy(
        connector,
        &put,
        options,
        wait_until,
        &mut source,
        |s, open, src, w| CpClient::new(s, options, true).run_v1(open, w, |c, id| c.run_put(id, src)),
        |s, open, src| run_cp_put_v2(s, open, src, options),
    );
    let returned = source.close();
    (result, returned)
}

struct Ending {
    error: ExecError,
    message: String,
    until: Instant,
}

enum FrameWriteError {
    Cancelled { partial: bool },
    Io(io::Error),
}

struct CpClient<'a> {
    stream: &'a mut dyn GuestStream,
    options: &'a CpOptions,
    is_put: bool,
    decoder: FrameDecoder,
    session: ClientSession,
    to_give_back: CreditReturn,
    /// Fixed 64 KiB read buffer reused across reads (`O(1)` memory).
    read_buf: Vec<u8>,
    /// Set once the first byte of `OPEN` has been written.
    stream_id: Option<u32>,
    ending: Option<Ending>,
    deaf: Option<(String, Instant)>,
    saw_eof: bool,
    eof_queued: bool,
    eof_sent: bool,
    bytes_transferred: u64,
    /// Buffered outgoing frame for non-blocking `CpPut` writes.
    out_buf: Vec<u8>,
    out_pos: usize,
    write_stall_since: Option<Instant>,
}

impl<'a> CpClient<'a> {
    fn new(stream: &'a mut dyn GuestStream, options: &'a CpOptions, is_put: bool) -> Self {
        Self {
            stream,
            options,
            is_put,
            decoder: FrameDecoder::new(),
            session: ClientSession::new(new_hello()),
            to_give_back: CreditReturn::default(),
            read_buf: vec![0; MAX_PAYLOAD_LEN],
            stream_id: None,
            ending: None,
            deaf: None,
            saw_eof: false,
            eof_queued: false,
            eof_sent: false,
            bytes_transferred: 0,
            out_buf: Vec::new(),
            out_pos: 0,
            write_stall_since: None,
        }
    }

    fn cancel_wait(&self) -> Duration {
        if self.is_put {
            self.options.put_cancel_wait.unwrap_or(CP_PUT_CANCEL_WAIT)
        } else {
            self.options.timing.after_cancel
        }
    }

    fn run_v1(
        mut self,
        open: &[u8],
        wait_try: &mut CopyWait,
        transfer: impl FnOnce(&mut Self, u32) -> CpResult,
    ) -> CpResult {
        if let Err(result) = self.handshake().and_then(|()| wait_try.open()) {
            return result;
        }
        let options = self.options;
        in_time(options.each_try, options, || {
            if self.cancelled() {
                return cancelled_before_start();
            }
            let stream_id = match self.session.open() {
                Ok(stream_id) => stream_id,
                Err(error) => return cp_failed(error, error.to_string()),
            };
            if let Err(result) = self.send_open(stream_id, open) {
                return result;
            }
            transfer(&mut self, stream_id)
        })
    }

    fn run_get<S: CpSink + Send + 'static>(&mut self, sink: &mut AsyncCpSink<S>) -> CpResult {
        loop {
            if let Some(result) = self.check_deadlines() {
                return result;
            }
            if self.cancelled() {
                self.end(ExecError::Cancelled, "It was cancelled.".into());
            }
            if let Some(result) = self.read_once(|client, event| client.handle_get(event, sink)) {
                return result;
            }
        }
    }

    fn run_put<R: Read + Send + 'static>(
        &mut self,
        stream_id: u32,
        source: &mut AsyncCpSource<R>,
    ) -> CpResult {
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
            // 1. Finish any partially written outgoing frame before queuing another.
            if self.out_pos < self.out_buf.len() {
                if !self.try_write_outgoing() {
                    if self.cancelled() && self.ending.is_none() {
                        source.abandon();
                        self.cancel_put();
                        continue;
                    }
                    if let Some(result) = self.read_once(Self::handle_put) {
                        return result;
                    }
                    continue;
                }
                if self.eof_queued && self.deaf.is_none() {
                    self.eof_sent = true;
                    let _ = self.stream.flush();
                }
                if self.ending.is_some() && self.deaf.is_none() && self.session.cancel(stream_id) {
                    self.tell(FrameType::Cancel, stream_id, &[]);
                } else if self.cancelled() && self.ending.is_none() {
                    source.abandon();
                    self.cancel_put();
                }
            }
            // 2. While active and not yet at EOF, pull and queue the next DATA frame.
            if self.ending.is_none() && self.deaf.is_none() && !self.eof_queued {
                if pending.is_none() {
                    match source.recv_chunk(source_wait) {
                        SourcePoll::Data(buf, len) => pending = Some((buf, 0, len)),
                        SourcePoll::Eof => {
                            if let Err(error) = self.session.send_data(stream_id, 0) {
                                return self.lost(error.to_string());
                            }
                            if let Err(error) = self.queue_frame(FrameType::Data, stream_id, &[]) {
                                return self.lost(error.to_string());
                            }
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
                    let credit = self.session.sending_credit(stream_id).unwrap_or(0) as usize;
                    if credit > 0 {
                        let take = (*len - *pos).min(credit).min(MAX_PAYLOAD_LEN);
                        if let Err(error) = self.session.send_data(stream_id, take) {
                            return self.lost(error.to_string());
                        }
                        self.bytes_transferred += take as u64;
                        let chunk = &buf[*pos..*pos + take];
                        *pos += take;
                        let queued = self.queue_frame(FrameType::Data, stream_id, chunk);
                        if *pos == *len
                            && let Some((done_buf, _, _)) = pending.take()
                        {
                            source.recycle(done_buf);
                        }
                        if let Err(error) = queued {
                            return self.lost(error.to_string());
                        }
                        continue;
                    }
                }
            }
            // 3. Waiting for CREDIT, early RESULT, final RESULT, slow disk, or cancel confirmation.
            if let Some(result) = self.read_once(Self::handle_put) {
                return result;
            }
        }
    }

    fn check_deadlines(&mut self) -> Option<CpResult> {
        if let Some(ending) = self.ending.as_ref().filter(|ending| Instant::now() >= ending.until) {
            let message = cp_unconfirmed_end_message(self.is_put, ending.error, &ending.message, false);
            return Some(cp_failed(ending.error, message));
        }
        if let Some((message, _)) = self.deaf.take_if(|(_, until)| Instant::now() >= *until) {
            return Some(self.lost(message));
        }
        None
    }

    /// Completes the `HELLO` handshake before the stream is opened.
    fn handshake(&mut self) -> Result<(), CpResult> {
        if self.cancelled() {
            return Err(cancelled_before_start());
        }
        let Timing { hello, look, .. } = self.options.timing;
        // Use short `look` slices for both read and write so cancellation during `HELLO`, `OPEN`,
        // or frame writes is noticed within `look` instead of stalling for the full `write` limit.
        self.stream.set_timeouts(look, look).map_err(|error| self.before_open_error(error))?;
        self.say_hello()?;
        let give_up = Instant::now() + hello;
        while self.session.peer().is_none() {
            if self.cancelled() {
                return Err(cancelled_before_start());
            }
            if Instant::now() >= give_up {
                return Err(cp_failed(ExecError::AgentUnreachable, "The guest's agent didn't answer."));
            }
            if let Some(result) = self.read_once(Self::handle_handshake) {
                if self.stream_id.is_none() && self.cancelled() {
                    return Err(cancelled_before_start());
                }
                return Err(result);
            }
            if self.cancelled() {
                return Err(cancelled_before_start());
            }
        }
        Ok(())
    }

    fn say_hello(&mut self) -> Result<(), CpResult> {
        let bytes = encode_hello(self.session.hello());
        let deadline = Instant::now() + self.options.timing.write;
        match self.write_all_bounded(&bytes, deadline, true, false, None) {
            Ok(()) => Ok(()),
            Err(FrameWriteError::Cancelled { .. }) => Err(cancelled_before_start()),
            Err(FrameWriteError::Io(error)) => Err(self.before_open_error(error)),
        }
    }

    fn before_open_error(&self, error: io::Error) -> CpResult {
        if self.stream_id.is_none() && self.cancelled() {
            cancelled_before_start()
        } else {
            cp_failed(ExecError::AgentUnreachable, error.to_string())
        }
    }

    /// Marks the stream as sent on the very first byte written so any later non-cancel failure
    /// reports `ConnectionLost` instead of `AgentUnreachable`. Checks cancellation before writing,
    /// between partial writes, and on timeouts/errors so cancelling mid-`OPEN` returns `Cancelled`.
    fn send_open(&mut self, stream_id: u32, open: &[u8]) -> Result<(), CpResult> {
        if self.cancelled() {
            return Err(cancelled_before_start());
        }
        let bytes = encode_frame(FrameType::Open, stream_id, open)
            .map_err(|error| cp_failed(ExecError::StartFailed, error.to_string()))?;
        let deadline = Instant::now() + self.options.timing.write;
        match self.write_all_bounded(&bytes, deadline, true, true, Some(stream_id)) {
            Ok(()) => Ok(()),
            Err(FrameWriteError::Cancelled { .. }) => Err(self.cancelled_on_open()),
            Err(FrameWriteError::Io(error)) => Err(self.open_write_failed(error)),
        }
    }

    fn cancelled_on_open(&self) -> CpResult {
        if self.stream_id.is_none() {
            cancelled_before_start()
        } else if self.is_put {
            cp_failed(ExecError::Cancelled, format!("It was cancelled. {PUT_UNCONFIRMED_CLEANUP_WARNING}"))
        } else {
            cp_failed(ExecError::Cancelled, "It was cancelled.")
        }
    }

    fn open_write_failed(&mut self, error: io::Error) -> CpResult {
        if self.stream_id.is_none() { self.before_open_error(error) } else { self.lost(error.to_string()) }
    }

    fn write_all_bounded(
        &mut self,
        bytes: &[u8],
        deadline: Instant,
        abort_on_cancel: bool,
        flush_after: bool,
        mark_open: Option<u32>,
    ) -> Result<(), FrameWriteError> {
        let mut left = bytes;
        let mut wrote_any = false;
        while !left.is_empty() {
            if abort_on_cancel && self.cancelled() {
                return Err(FrameWriteError::Cancelled { partial: wrote_any });
            }
            match self.stream.write(left) {
                Ok(0) => {
                    if abort_on_cancel && self.cancelled() {
                        return Err(FrameWriteError::Cancelled { partial: wrote_any });
                    }
                    return Err(FrameWriteError::Io(ErrorKind::WriteZero.into()));
                }
                Ok(written) => {
                    wrote_any = true;
                    if let Some(open_id) = mark_open
                        && self.stream_id.is_none()
                    {
                        self.session.open_sent(open_id);
                        self.stream_id = Some(open_id);
                    }
                    left = &left[written..];
                    if abort_on_cancel && !left.is_empty() && self.cancelled() {
                        return Err(FrameWriteError::Cancelled { partial: true });
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) if abort_on_cancel && self.cancelled() => {
                    return Err(FrameWriteError::Cancelled { partial: wrote_any });
                }
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if Instant::now() >= deadline {
                        return Err(FrameWriteError::Io(error));
                    }
                }
                Err(error) => return Err(FrameWriteError::Io(error)),
            }
        }
        if flush_after {
            loop {
                match self.stream.flush() {
                    Ok(()) => return Ok(()),
                    Err(_) if abort_on_cancel && self.cancelled() => {
                        return Err(FrameWriteError::Cancelled { partial: true });
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                        if Instant::now() >= deadline {
                            return Err(FrameWriteError::Io(error));
                        }
                    }
                    Err(error) => return Err(FrameWriteError::Io(error)),
                }
            }
        }
        Ok(())
    }

    fn cancelled(&self) -> bool {
        self.options.cancel.load(Ordering::Acquire)
    }

    fn cancel_put(&mut self) {
        if self.out_pos == 0 {
            self.eof_queued = false;
            self.out_buf.clear();
            self.end(ExecError::Cancelled, "It was cancelled.".into());
        } else {
            // Finish the in-flight frame first so CANCEL lands on a clean frame boundary.
            let until = Instant::now() + self.cancel_wait();
            self.ending =
                Some(Ending { error: ExecError::Cancelled, message: "It was cancelled.".into(), until });
        }
    }

    fn end(&mut self, error: ExecError, message: String) {
        if self.ending.is_some() {
            return;
        }
        let until = Instant::now() + self.cancel_wait();
        self.ending = Some(Ending { error, message, until });
        if let Some(stream_id) = self.stream_id
            && self.session.cancel(stream_id)
        {
            self.tell(FrameType::Cancel, stream_id, &[]);
        }
    }

    fn queue_frame(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) -> io::Result<()> {
        self.out_buf = encode_frame(kind, stream_id, payload).map_err(io::Error::other)?;
        self.out_pos = 0;
        Ok(())
    }

    /// Makes progress on `out_buf`. Returns `true` when the frame has been completely written (or
    /// abandoned on error), and `false` if the write would block or cancellation interrupted it.
    fn try_write_outgoing(&mut self) -> bool {
        while self.out_pos < self.out_buf.len() {
            if self.cancelled() && self.ending.is_none() {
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

    fn tell(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        if self.deaf.is_some() {
            return;
        }
        let bytes = match encode_frame(kind, stream_id, payload) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.deaf = Some((error.to_string(), Instant::now() + self.options.timing.after_cancel));
                return;
            }
        };
        let abort_on_cancel = kind != FrameType::Cancel;
        let deadline = if kind == FrameType::Cancel {
            let until = self.ending.as_ref().map_or_else(|| Instant::now() + self.cancel_wait(), |e| e.until);
            (Instant::now() + self.options.timing.write).min(until)
        } else {
            Instant::now() + self.options.timing.write
        };
        match self.write_all_bounded(&bytes, deadline, abort_on_cancel, true, None) {
            Ok(()) => {}
            Err(FrameWriteError::Cancelled { partial: false }) => {
                // Zero bytes were written, so framing is intact and a subsequent CANCEL can still
                // be sent cleanly on the stream.
            }
            Err(FrameWriteError::Cancelled { partial: true }) => {
                self.deaf = Some((
                    "Write interrupted during cancellation.".into(),
                    Instant::now() + self.options.timing.after_cancel,
                ));
            }
            Err(FrameWriteError::Io(error)) => {
                self.deaf = Some((error.to_string(), Instant::now() + self.options.timing.after_cancel));
            }
        }
    }

    fn read_once(
        &mut self,
        mut on_event: impl FnMut(&mut Self, ClientEvent) -> Option<CpResult>,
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
            let mut left = &self.read_buf[cursor..read];
            let frame_result = self.decoder.next_frame(&mut left);
            cursor = read - left.len();
            let event = match frame_result {
                Ok(None) => return None,
                Ok(Some(frame)) => self.session.receive(frame).map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let result = match event {
                Ok(event) => on_event(self, event),
                Err(_) if self.stream_id.is_none() => self.start_over(),
                Err(message) => Some(self.lost(message)),
            };
            if result.is_some() {
                return result;
            }
        }
        None
    }

    fn start_over(&mut self) -> Option<CpResult> {
        self.decoder.reset();
        self.session.propose(new_hello());
        self.say_hello().err()
    }

    fn handle_handshake(&mut self, event: ClientEvent) -> Option<CpResult> {
        match event {
            ClientEvent::NotAnEcho => {
                self.decoder.reset();
                self.say_hello().err()
            }
            ClientEvent::Restarted { .. } => self.start_over(),
            ClientEvent::Connected { .. } | ClientEvent::Dropped => None,
            _ => self.start_over(),
        }
    }

    fn handle_get<S: CpSink + Send + 'static>(
        &mut self,
        event: ClientEvent,
        sink: &mut AsyncCpSink<S>,
    ) -> Option<CpResult> {
        let look = self.options.timing.look;
        match event {
            ClientEvent::NotAnEcho => {
                self.decoder.reset();
                self.say_hello().err()
            }
            ClientEvent::Restarted { .. } if self.stream_id.is_none() => self.start_over(),
            ClientEvent::Restarted { lost } => {
                Some(self.lost_stream(lost.first(), "The other end started over.".into()))
            }
            ClientEvent::Data { stream_id, bytes } => {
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
                if let Some(back) = self.to_give_back.dealt_with(len)
                    && self.session.grant(stream_id, back).is_ok_and(|open| open)
                {
                    self.tell(FrameType::Credit, stream_id, &CreditPayload(back).encode());
                }
                None
            }
            ClientEvent::Result { result: ResultPayload::Cp(said), .. } => {
                if let Some(ending) = self.ending.take() {
                    return Some(cp_finish_ending(ending.error, ending.message, said));
                }
                if self.cancelled() {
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
            ClientEvent::Result { result: ResultPayload::Exec(_), .. } => Some(cp_failed(
                ExecError::ConnectionLost,
                "The guest answered a copy as if it were a command.",
            )),
            ClientEvent::Stdout { .. } | ClientEvent::Stderr { .. } => {
                Some(cp_failed(ExecError::ConnectionLost, "The guest sent command output on a copy stream."))
            }
            ClientEvent::Connected { .. } | ClientEvent::Credit { .. } | ClientEvent::Dropped => None,
        }
    }

    fn handle_put(&mut self, event: ClientEvent) -> Option<CpResult> {
        match event {
            ClientEvent::NotAnEcho => {
                self.decoder.reset();
                self.say_hello().err()
            }
            ClientEvent::Restarted { .. } if self.stream_id.is_none() => self.start_over(),
            ClientEvent::Restarted { lost } => {
                Some(self.lost_stream(lost.first(), "The other end started over.".into()))
            }
            ClientEvent::Credit { .. } => None,
            ClientEvent::Result { result: ResultPayload::Cp(said), .. } => {
                let confirmed_success = self.eof_sent
                    && said.error.is_none()
                    && said.files == 1
                    && said.bytes == self.bytes_transferred;
                if let Some(ending) = self.ending.take() {
                    // If the entire file + EOF was already sent and the guest committed cleanly
                    // before cancellation took effect, preserve the confirmed commit.
                    if ending.error == ExecError::Cancelled && confirmed_success {
                        return Some(CpResult {
                            error: None,
                            message: said.message,
                            files: 1,
                            bytes: self.bytes_transferred,
                            skipped: said.skipped,
                        });
                    }
                    return Some(cp_finish_ending(ending.error, ending.message, said));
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
            ClientEvent::Result { result: ResultPayload::Exec(_), .. } => Some(cp_failed(
                ExecError::ConnectionLost,
                "The guest answered a copy as if it were a command.",
            )),
            ClientEvent::Stdout { .. } | ClientEvent::Stderr { .. } | ClientEvent::Data { .. } => {
                Some(cp_failed(ExecError::ConnectionLost, "The guest sent unexpected data on a copy upload."))
            }
            ClientEvent::Connected { .. } | ClientEvent::Dropped => None,
        }
    }

    fn lost(&mut self, message: String) -> CpResult {
        let lost = self.session.disconnect();
        self.lost_stream(lost.first(), message)
    }

    fn lost_stream(&mut self, stream: Option<&LostStream>, message: String) -> CpResult {
        if let Some(ending) = self.ending.take() {
            let message = cp_unconfirmed_end_message(self.is_put, ending.error, &ending.message, true);
            return cp_failed(ending.error, message);
        }
        if self.cancelled() {
            if self.stream_id.is_none() {
                return cancelled_before_start();
            }
            let message =
                cp_unconfirmed_end_message(self.is_put, ExecError::Cancelled, "It was cancelled.", true);
            return cp_failed(ExecError::Cancelled, message);
        }
        cp_failed(stream.map_or(ExecError::AgentUnreachable, |stream| stream.error), message)
    }
}

fn new_hello() -> Hello {
    Hello::new(u64::from_le_bytes(random_bytes()), MAX_STREAMS)
}
