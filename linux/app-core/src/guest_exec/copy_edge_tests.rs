//! Regression tests for `cp` cancellation races, protocol validation, path-style handling,
//! blocking local filesystem I/O, and unified parent vs final-component symlink policy.

use super::Timing;
use super::connect::{GuestConnector, GuestPathStyle, GuestStream};
use super::copy::{CpOptions, run_cp_get, run_cp_get_to_sink, run_cp_put, run_cp_put_from_reader};
use super::copy_fs::{
    AnchoredDir, AnchoredFileSink, CommitError, CommitGate, CommitHooks, CpSink, StagedFileCleanup,
};
use super::mock::{OneStream, stream_pair};
use super::ssh::SshExecConnector;
use super::tcp::TcpExecConnector;
use super::tests::{FarEnd, broker_and_guest};
use crate::machine::{Kind, Machine};
use crate::testing::{Scratch, scratch_context};
use guesthouse_guest_exec::{CpResultPayload, ExecError, FrameType, ResultPayload, encode_frame};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn fast_cp() -> CpOptions {
    CpOptions {
        cancel: Arc::new(AtomicBool::new(false)),
        timing: Timing {
            hello: Duration::from_millis(500),
            late: Duration::from_millis(100),
            after_cancel: Duration::from_millis(400),
            look: Duration::from_millis(10),
            write: Duration::from_millis(300),
        },
        wait: None,
        each_try: None,
        put_cancel_wait: None,
        put_frame_wait: None,
    }
}

fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Stream wrapper that triggers `cancel` right as the coalesced `DATA`+EOF+`RESULT` read returns,
/// reproducing cancel racing against a single coalesced recv buffer.
struct CancelOnDataReadStream<S> {
    inner: S,
    cancel: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    fired: bool,
}

impl<S: Read> Read for CancelOnDataReadStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 && self.armed.load(Ordering::Acquire) && !self.fired {
            self.fired = true;
            self.cancel.store(true, Ordering::Release);
        }
        Ok(n)
    }
}

impl<S: Write> Write for CancelOnDataReadStream<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<S: GuestStream> GuestStream for CancelOnDataReadStream<S> {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.inner.set_timeouts(read, write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.inner.shutdown_both()
    }
}

#[test]
fn cp_get_cancel_with_coalesced_data_eof_result_leaves_destination_untouched() {
    let scratch = Scratch::new();
    let dir = scratch.path("out");
    fs::create_dir_all(&dir).unwrap();
    let dst = dir.join("existing.txt");
    fs::write(&dst, b"keep-me").unwrap();

    let options = fast_cp();
    let cancel = options.cancel.clone();
    let armed = Arc::new(AtomicBool::new(false));
    let armed_far = armed.clone();

    let (near, far) = stream_pair();
    let wrapped = CancelOnDataReadStream { inner: near, cancel, armed, fired: false };
    let connector = OneStream::new(wrapped);

    let far_handle = thread::spawn(move || {
        let mut far = FarEnd::of(far);
        far.answer_hello();
        let open = far.wait_for(FrameType::Open);
        assert_eq!(open.stream_id, 1);

        // Coalesce DATA + EOF + RESULT into a single write so the client reads all three together.
        let mut coalesced = Vec::new();
        coalesced.extend_from_slice(&encode_frame(FrameType::Data, 1, b"overwrite").unwrap());
        coalesced.extend_from_slice(&encode_frame(FrameType::Data, 1, &[]).unwrap());
        let result = ResultPayload::Cp(CpResultPayload {
            error: None,
            message: None,
            files: 1,
            bytes: 9,
            skipped: Vec::new(),
            failure_kind: None,
        })
        .encode()
        .unwrap();
        coalesced.extend_from_slice(&encode_frame(FrameType::Result, 1, &result).unwrap());

        armed_far.store(true, Ordering::Release);
        far.stream.write_all(&coalesced).unwrap();
    });

    let res = run_cp_get(&connector, "/tmp/src.txt", dst.to_str().unwrap(), &options);
    far_handle.join().unwrap();

    assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
    assert_eq!(res.error.unwrap().cli_exit_code(), 130);
    assert_eq!(fs::read(&dst).unwrap(), b"keep-me", "existing destination must remain untouched");
    assert_eq!(dir_entries(&dir), vec!["existing.txt"], "no temp file may remain");
}

#[test]
fn temp_file_commit_checks_cancel_after_sync_all_and_before_renameat() {
    let scratch = Scratch::new();
    let dir = scratch.path("dir");
    fs::create_dir_all(&dir).unwrap();
    let existing = dir.join("target.txt");
    fs::write(&existing, b"original").unwrap();
    let anchored = AnchoredDir::open(&dir).unwrap();

    // 1. Cancel fires right after `sync_all()` (call 0 before sync returns false, call 1 after sync returns true).
    {
        let mut temp = anchored.create_temp().unwrap();
        assert!(temp.is_unnamed(), "expected O_TMPFILE primary staging on Linux");
        temp.write_all(b"replacement-1").unwrap();
        assert_eq!(dir_entries(&dir), vec!["target.txt"], "O_TMPFILE must leave zero staging entries");

        let calls = AtomicUsize::new(0);
        let outcome =
            temp.commit("target.txt", &|| calls.fetch_add(1, Ordering::AcqRel) >= 1, &CommitGate::new());
        assert!(matches!(outcome, Err(CommitError::Cancelled)), "{outcome:?}");
        assert_eq!(calls.load(Ordering::Acquire), 2, "must check before and after sync_all()");
        assert_eq!(fs::read(&existing).unwrap(), b"original");
        assert_eq!(dir_entries(&dir), vec!["target.txt"], "temp file must be unlinked");
    }

    // 2. Cancel fires immediately before `renameat` (after sync_all and target entry check).
    {
        let mut temp = anchored.create_temp().unwrap();
        temp.write_all(b"replacement-2").unwrap();

        let calls = AtomicUsize::new(0);
        let outcome =
            temp.commit("target.txt", &|| calls.fetch_add(1, Ordering::AcqRel) >= 2, &CommitGate::new());
        assert!(matches!(outcome, Err(CommitError::Cancelled)), "{outcome:?}");
        assert_eq!(calls.load(Ordering::Acquire), 3, "must re-check right before renameat");
        assert_eq!(fs::read(&existing).unwrap(), b"original");
        assert_eq!(dir_entries(&dir), vec!["target.txt"], "temp file must be unlinked");
    }

    // 3. End-to-end `run_cp_get_to_sink` where cancel triggers between `sync_all()` and `renameat`
    //    returns `ExecError::Cancelled` (exit 130), leaves existing destination untouched, and
    //    unlinks the temp file.
    {
        struct CancelAfterSyncSink {
            inner: AnchoredFileSink,
            cancel: Arc<AtomicBool>,
        }
        impl CpSink for CancelAfterSyncSink {
            fn prepare(&mut self) -> io::Result<()> {
                self.inner.prepare()
            }
            fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
                self.inner.write_chunk(bytes)
            }
            fn commit(
                &mut self,
                is_cancelled: &dyn Fn() -> bool,
                gate: &CommitGate,
            ) -> Result<(), CommitError> {
                let calls = AtomicUsize::new(0);
                let cancel = &self.cancel;
                let res = self.inner.commit(
                    &|| {
                        let count = calls.fetch_add(1, Ordering::AcqRel);
                        if count == 2 {
                            // Call 0 = AnchoredFileSink::commit, call 1 = before sync_all(),
                            // call 2 = right after sync_all(), before renameat.
                            cancel.store(true, Ordering::Release);
                        }
                        is_cancelled()
                    },
                    gate,
                );
                assert_eq!(calls.load(Ordering::Acquire), 3);
                res
            }
            fn staged_cleanup(&self) -> Option<StagedFileCleanup> {
                self.inner.staged_cleanup()
            }
        }

        let (broker, guest, _port) = broker_and_guest(32);
        guest.add_file("/tmp/new.txt", b"replacement-3".to_vec());
        let options = fast_cp();
        let sink = CancelAfterSyncSink {
            inner: AnchoredFileSink::new(anchored, "target.txt".into()),
            cancel: options.cancel.clone(),
        };
        let (res, returned) = run_cp_get_to_sink(&*broker, "/tmp/new.txt", sink, &options);
        drop(returned);
        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        assert_eq!(fs::read(&existing).unwrap(), b"original");
        assert_eq!(dir_entries(&dir), vec!["target.txt"], "temp file must be unlinked");
    }
}

#[test]
fn cp_put_preserves_confirmed_guest_commit_on_late_cancel_after_eof() {
    let scratch = Scratch::new();
    let src = scratch.write("small.txt", b"abc");

    let options = fast_cp();
    let cancel = options.cancel.clone();
    let (near, far) = stream_pair();
    let connector = OneStream::new(near);

    let far_handle = thread::spawn(move || {
        let mut far = FarEnd::of(far);
        far.answer_hello();
        let open = far.wait_for(FrameType::Open);
        assert_eq!(open.stream_id, 1);

        // Read DATA("abc") and empty DATA (EOF).
        let mut received = 0u64;
        loop {
            let frame = far.wait_for(FrameType::Data);
            if frame.payload.is_empty() {
                break;
            }
            received += frame.payload.len() as u64;
        }
        assert_eq!(received, 3);

        // Trigger cancel AFTER EOF arrived at the guest, wait for host's CANCEL frame, then send
        // the guest's already-committed success RESULT.
        cancel.store(true, Ordering::Release);
        let cancel_frame = far.wait_for(FrameType::Cancel);
        assert_eq!(cancel_frame.stream_id, 1);

        let result = ResultPayload::Cp(CpResultPayload {
            error: None,
            message: None,
            files: 1,
            bytes: 3,
            skipped: Vec::new(),
            failure_kind: None,
        });
        far.finish(&result);
    });

    let res = run_cp_put(&connector, src.to_str().unwrap(), "/guest/small.txt", &options);
    far_handle.join().unwrap();

    assert_eq!(res.error, None, "confirmed guest commit after EOF must not become Cancelled: {res:?}");
    assert_eq!((res.files, res.bytes), (1, 3));
}

#[test]
fn cp_get_posix_backslash_filename_refused_into_dir_and_allowed_to_explicit_file_while_windows_splits() {
    let scratch = Scratch::new();
    let dir = scratch.path("dest");
    fs::create_dir_all(&dir).unwrap();
    let existing_final = dir.join("final.txt");
    fs::write(&existing_final, b"existing-final").unwrap();

    // Verify connector path styles match OS kinds.
    let ctx = scratch_context(&scratch);
    let linux_vm = Machine::new("lin", "Linux", "/d/lin", "/v");
    let win_vm = Machine { kind: Kind::Windows, ..Machine::new("win", "Win", "/d/win", "/v") };
    assert_eq!(SshExecConnector::new(ctx.clone(), linux_vm).path_style(), GuestPathStyle::Posix);
    assert_eq!(TcpExecConnector::new(ctx, win_vm).path_style(), GuestPathStyle::Windows);

    // 1. Linux (Posix) guest file `/tmp/records\final.txt` into a local directory -> refused
    //    before OPEN, existing `final.txt` completely untouched!
    let (broker, guest, _port) = broker_and_guest(32);
    broker.set_path_style(GuestPathStyle::Posix);
    guest.add_file(r"/tmp/records\final.txt", b"posix-backslash-file".to_vec());

    let dir_str = dir.to_str().unwrap();
    let dir_slash = format!("{dir_str}/");
    for dst in [dir_str, &dir_slash] {
        let res = run_cp_get(&*broker, r"/tmp/records\final.txt", dst, &fast_cp());
        assert_eq!(res.error, Some(ExecError::StartFailed), "dst={dst}: {res:?}");
        assert!(
            res.message.as_deref().unwrap_or("").contains("explicit local destination file path"),
            "expected guidance for explicit destination file path: {res:?}"
        );
    }
    assert!(guest.opened().is_empty(), "Posix backslash basename must be rejected before OPEN");
    assert_eq!(fs::read(&existing_final).unwrap(), b"existing-final");

    // 2. Copying the exact same Linux file to an explicit local file path succeeds.
    let explicit_out = scratch.path("out.txt");
    let ok = run_cp_get(&*broker, r"/tmp/records\final.txt", explicit_out.to_str().unwrap(), &fast_cp());
    assert_eq!(ok.error, None, "{ok:?}");
    assert_eq!(fs::read(&explicit_out).unwrap(), b"posix-backslash-file");
    assert_eq!(fs::read(&existing_final).unwrap(), b"existing-final");

    // 3. Windows guest file `C:\records\final.txt` into a local directory writes `final.txt`
    //    (exercising both `MockBroker` and `OneStream::with_path_style`).
    broker.set_path_style(GuestPathStyle::Windows);
    guest.add_file(r"C:\records\final.txt", b"windows-content".to_vec());
    let win_ok = run_cp_get(&*broker, r"C:\records\final.txt", &dir_slash, &fast_cp());
    assert_eq!(win_ok.error, None, "{win_ok:?}");
    assert_eq!(fs::read(&existing_final).unwrap(), b"windows-content");

    let (near, far) = stream_pair();
    let win_stream_connector = OneStream::new(near).with_path_style(GuestPathStyle::Windows);
    let far_handle = thread::spawn(move || {
        let mut far = FarEnd::of(far);
        far.answer_hello();
        let _ = far.wait_for(FrameType::Open);
        far.send(FrameType::Data, b"win2");
        far.send(FrameType::Data, &[]);
        far.finish(&ResultPayload::Cp(CpResultPayload {
            error: None,
            message: None,
            files: 1,
            bytes: 4,
            skipped: Vec::new(),
            failure_kind: None,
        }));
    });
    let win_ok2 = run_cp_get(&win_stream_connector, r"C:\records\final.txt", &dir_slash, &fast_cp());
    far_handle.join().unwrap();
    assert_eq!(win_ok2.error, None, "{win_ok2:?}");
    assert_eq!(fs::read(&existing_final).unwrap(), b"win2");
}

#[test]
fn cp_get_and_put_reject_invalid_files_count_zero_and_two() {
    let scratch = Scratch::new();
    let dir = scratch.path("out");
    fs::create_dir_all(&dir).unwrap();
    let existing = dir.join("keep.txt");
    fs::write(&existing, b"keep-original").unwrap();
    let src = scratch.write("upload.txt", b"hello");

    for bad_files in [0u64, 2u64] {
        // GET with invalid `files` count must NOT commit and must return ConnectionLost (exit 125).
        {
            let (near, far) = stream_pair();
            let connector = OneStream::new(near);
            let far_handle = thread::spawn(move || {
                let mut far = FarEnd::of(far);
                far.answer_hello();
                let _ = far.wait_for(FrameType::Open);
                far.send(FrameType::Data, b"new-bytes");
                far.send(FrameType::Data, &[]);
                far.finish(&ResultPayload::Cp(CpResultPayload {
                    error: None,
                    message: None,
                    files: bad_files,
                    bytes: 9,
                    skipped: Vec::new(),
                    failure_kind: None,
                }));
            });

            let res = run_cp_get(&connector, "/tmp/src", existing.to_str().unwrap(), &fast_cp());
            far_handle.join().unwrap();
            assert_eq!(res.error, Some(ExecError::ConnectionLost), "GET files={bad_files}: {res:?}");
            assert_eq!(res.error.unwrap().cli_exit_code(), 125);
            assert!(
                res.message.as_deref().unwrap_or("").contains("Protocol violation"),
                "GET files={bad_files}: {res:?}"
            );
            assert_eq!(fs::read(&existing).unwrap(), b"keep-original");
            assert_eq!(dir_entries(&dir), vec!["keep.txt"], "temp file must be cleaned up");
        }

        // PUT with invalid `files` count must return ConnectionLost (exit 125).
        {
            let (near, far) = stream_pair();
            let connector = OneStream::new(near);
            let far_handle = thread::spawn(move || {
                let mut far = FarEnd::of(far);
                far.answer_hello();
                let _ = far.wait_for(FrameType::Open);
                loop {
                    let frame = far.wait_for(FrameType::Data);
                    if frame.payload.is_empty() {
                        break;
                    }
                }
                far.finish(&ResultPayload::Cp(CpResultPayload {
                    error: None,
                    message: None,
                    files: bad_files,
                    bytes: 5,
                    skipped: Vec::new(),
                    failure_kind: None,
                }));
            });

            let res = run_cp_put(&connector, src.to_str().unwrap(), "/tmp/dst", &fast_cp());
            far_handle.join().unwrap();
            assert_eq!(res.error, Some(ExecError::ConnectionLost), "PUT files={bad_files}: {res:?}");
            assert_eq!(res.error.unwrap().cli_exit_code(), 125);
            assert!(
                res.message.as_deref().unwrap_or("").contains("Protocol violation"),
                "PUT files={bad_files}: {res:?}"
            );
        }
    }
}

/// Stream that lets HELLO complete normally, writes exactly 1 byte of the subsequent `OPEN` frame,
/// signals `open_started`, and then stalls every further write with `TimedOut` (sleeping `look`).
struct PartialOpenStallStream {
    inner: super::mock::MockStream,
    hello_done: bool,
    open_first_byte_written: bool,
    open_started: Option<std::sync::mpsc::Sender<()>>,
    cancel_on_second_write: Option<Arc<AtomicBool>>,
}

impl Read for PartialOpenStallStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hello_done = true;
        }
        Ok(n)
    }
}

impl Write for PartialOpenStallStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.hello_done {
            return self.inner.write(buf);
        }
        if !self.open_first_byte_written {
            self.open_first_byte_written = true;
            let written = self.inner.write(&buf[..1])?;
            if let Some(tx) = self.open_started.take() {
                let _ = tx.send(());
            }
            return Ok(written);
        }
        if let Some(cancel) = self.cancel_on_second_write.take() {
            cancel.store(true, Ordering::Release);
        }
        thread::sleep(Duration::from_millis(10));
        Err(ErrorKind::TimedOut.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl GuestStream for PartialOpenStallStream {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.inner.set_timeouts(read, write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.inner.shutdown_both()
    }
}

#[test]
fn cp_cancel_after_one_byte_partial_open_write_returns_cancelled_not_connection_lost() {
    let scratch = Scratch::new();
    let dst = scratch.path("out.bin");

    // 1. 1-byte partial OPEN write + cancel + TimedOut -> Cancelled (exit 130).
    {
        let options = fast_cp();
        let (near, far) = stream_pair();
        let stream = PartialOpenStallStream {
            inner: near,
            hello_done: false,
            open_first_byte_written: false,
            open_started: None,
            cancel_on_second_write: Some(options.cancel.clone()),
        };
        let connector = OneStream::new(stream);
        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let mut byte = [0u8; 1];
            let _ = far.stream.read(&mut byte);
        });

        let started = Instant::now();
        let res = run_cp_get(&connector, "/tmp/a", dst.to_str().unwrap(), &options);
        let elapsed = started.elapsed();
        far_handle.join().unwrap();

        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        assert!(elapsed < Duration::from_secs(1), "cancel during OPEN stalled: {elapsed:?}");
        assert!(!dst.exists());
    }

    // 2. Without cancel, 1-byte partial OPEN write + timeout still returns ConnectionLost (125).
    {
        let options = fast_cp();
        let (near, far) = stream_pair();
        let stream = PartialOpenStallStream {
            inner: near,
            hello_done: false,
            open_first_byte_written: false,
            open_started: None,
            cancel_on_second_write: None,
        };
        let connector = OneStream::new(stream);
        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let mut byte = [0u8; 1];
            let _ = far.stream.read(&mut byte);
        });

        let res = run_cp_get(&connector, "/tmp/a", dst.to_str().unwrap(), &options);
        far_handle.join().unwrap();
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
    }
}

struct BlockingReader {
    entered: Option<std::sync::mpsc::Sender<()>>,
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl Read for BlockingReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        if let Some(tx) = self.entered.take() {
            let _ = tx.send(());
        }
        let (lock, cond) = &*self.release;
        let _guard = cond.wait_while(lock.lock().unwrap(), |released| !*released).unwrap();
        Ok(0)
    }
}

struct BlockingSink {
    block_on_commit: bool,
    entered: Option<std::sync::mpsc::Sender<()>>,
    release: Arc<(Mutex<bool>, Condvar)>,
    committed: Arc<AtomicBool>,
}

impl CpSink for BlockingSink {
    fn prepare(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn write_chunk(&mut self, _bytes: &[u8]) -> io::Result<()> {
        if !self.block_on_commit {
            if let Some(tx) = self.entered.take() {
                let _ = tx.send(());
            }
            let (lock, cond) = &*self.release;
            let _guard = cond.wait_while(lock.lock().unwrap(), |released| !*released).unwrap();
        }
        Ok(())
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        if self.block_on_commit {
            if let Some(tx) = self.entered.take() {
                let _ = tx.send(());
            }
            let (lock, cond) = &*self.release;
            let _guard = cond.wait_while(lock.lock().unwrap(), |released| !*released).unwrap();
        }
        if is_cancelled() || !gate.claim_commit() {
            return Err(CommitError::Cancelled);
        }
        self.committed.store(true, Ordering::Release);
        Ok(())
    }
}

#[test]
fn cp_cancel_returns_promptly_when_local_read_write_or_sync_blocks() {
    // 1. Blocking local source read on PUT + cancel -> Cancelled promptly without hanging!
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let options = fast_cp();
        let cancel = options.cancel.clone();
        let (entered_tx, entered_rx) = channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let reader = BlockingReader { entered: Some(entered_tx), release: release.clone() };

        let handle = thread::spawn(move || {
            let (res, _) = run_cp_put_from_reader(&*broker, reader, "/guest/blocked", None, &options);
            res
        });

        entered_rx.recv_timeout(Duration::from_secs(3)).expect("reader entered blocking read");
        let started = Instant::now();
        cancel.store(true, Ordering::Release);
        let res = handle.join().unwrap();
        let elapsed = started.elapsed();

        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        assert!(elapsed < Duration::from_secs(1), "blocked local read stalled cancel: {elapsed:?}");

        // Release background thread cleanly so test process exits without lingering waiters.
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
    }

    // 2. Blocking local destination write AND blocking local destination commit/sync on GET + cancel!
    for block_on_commit in [false, true] {
        let (broker, guest, _port) = broker_and_guest(32);
        guest.add_file("/guest/file.bin", b"some-payload".to_vec());
        let options = fast_cp();
        let cancel = options.cancel.clone();
        let (entered_tx, entered_rx) = channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let committed = Arc::new(AtomicBool::new(false));
        let sink = BlockingSink {
            block_on_commit,
            entered: Some(entered_tx),
            release: release.clone(),
            committed: committed.clone(),
        };

        let handle = thread::spawn(move || {
            let (res, _) = run_cp_get_to_sink(&*broker, "/guest/file.bin", sink, &options);
            res
        });

        entered_rx.recv_timeout(Duration::from_secs(3)).expect("sink entered blocking op");
        let started = Instant::now();
        cancel.store(true, Ordering::Release);
        let res = handle.join().unwrap();
        let elapsed = started.elapsed();

        assert_eq!(res.error, Some(ExecError::Cancelled), "commit={block_on_commit}: {res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        assert!(elapsed < Duration::from_secs(1), "commit={block_on_commit} stalled: {elapsed:?}");

        // Release blocked sink thread and verify it NEVER commits after cancellation.
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        thread::sleep(Duration::from_millis(20));
        assert!(!committed.load(Ordering::Acquire), "abandoned sink must never commit after cancel");
    }
}

#[test]
fn parent_and_final_symlink_policy_is_consistent_for_source_and_destination() {
    let scratch = Scratch::new();
    let real_root = scratch.path("real");
    let sub_dir = real_root.join("sub");
    fs::create_dir_all(&sub_dir).unwrap();
    let file_in_root = real_root.join("a.txt");
    let file_in_sub = sub_dir.join("b.txt");
    fs::write(&file_in_root, b"root-data").unwrap();
    fs::write(&file_in_sub, b"sub-data").unwrap();

    // Symlink inside real_root pointing to a regular file (final-component symlink).
    let leaf_sym = real_root.join("leaf-sym.txt");
    symlink(&file_in_root, &leaf_sym).unwrap();

    // Parent directory symlink pointing to real_root.
    let link_dir = scratch.path("link-dir");
    symlink(&real_root, &link_dir).unwrap();

    let (broker, guest, _port) = broker_and_guest(32);

    // 1. Parent symlink (`link-dir/a.txt`) and grandparent symlink (`link-dir/sub/b.txt`):
    //    ALLOWED uniformly for both source (PUT) and destination (GET).
    let put_parent = run_cp_put(&*broker, link_dir.join("a.txt").to_str().unwrap(), "/g/p1", &fast_cp());
    assert_eq!(put_parent.error, None, "PUT via parent symlink: {put_parent:?}");
    assert_eq!(guest.read_file("/g/p1").as_deref(), Some(&b"root-data"[..]));

    let put_grand = run_cp_put(&*broker, link_dir.join("sub/b.txt").to_str().unwrap(), "/g/p2", &fast_cp());
    assert_eq!(put_grand.error, None, "PUT via grandparent symlink: {put_grand:?}");
    assert_eq!(guest.read_file("/g/p2").as_deref(), Some(&b"sub-data"[..]));

    let get_parent_dst = link_dir.join("from-guest-1.txt");
    let get_parent = run_cp_get(&*broker, "/g/p1", get_parent_dst.to_str().unwrap(), &fast_cp());
    assert_eq!(get_parent.error, None, "GET via parent symlink: {get_parent:?}");
    assert_eq!(fs::read(real_root.join("from-guest-1.txt")).unwrap(), b"root-data");

    let get_grand_dst = link_dir.join("sub/from-guest-2.txt");
    let get_grand = run_cp_get(&*broker, "/g/p2", get_grand_dst.to_str().unwrap(), &fast_cp());
    assert_eq!(get_grand.error, None, "GET via grandparent symlink: {get_grand:?}");
    assert_eq!(fs::read(sub_dir.join("from-guest-2.txt")).unwrap(), b"sub-data");

    // 2. Final component is a symlink (`link-dir/leaf-sym.txt`, `link-dir`, `link-dir/`):
    //    REFUSED uniformly for both source (PUT) and destination (GET)!
    let via_parent_leaf_sym = link_dir.join("leaf-sym.txt");
    let put_sym = run_cp_put(&*broker, via_parent_leaf_sym.to_str().unwrap(), "/g/no", &fast_cp());
    assert_eq!(put_sym.error, Some(ExecError::StartFailed), "{put_sym:?}");
    assert_eq!(put_sym.skipped, vec![via_parent_leaf_sym.to_str().unwrap().to_owned()]);

    let get_sym = run_cp_get(&*broker, "/g/p1", via_parent_leaf_sym.to_str().unwrap(), &fast_cp());
    assert_eq!(get_sym.error, Some(ExecError::StartFailed), "{get_sym:?}");

    for dir_dst in [link_dir.display().to_string(), format!("{}/", link_dir.display())] {
        let get_dir_sym = run_cp_get(&*broker, "/g/p1", &dir_dst, &fast_cp());
        assert_eq!(get_dir_sym.error, Some(ExecError::StartFailed), "dst={dir_dst}: {get_dir_sym:?}");

        let put_dir_sym = run_cp_put(&*broker, &dir_dst, "/g/no-dir", &fast_cp());
        assert_eq!(put_dir_sym.error, Some(ExecError::StartFailed), "src={dir_dst}: {put_dir_sym:?}");
        assert_eq!(put_dir_sym.skipped, vec![dir_dst]);
    }
    assert_eq!(fs::read(&file_in_root).unwrap(), b"root-data");
}

#[test]
fn cp_get_commit_gate_synchronizes_cancel_before_and_after_point_of_no_return() {
    let scratch = Scratch::new();
    let dir = scratch.path("dir");
    fs::create_dir_all(&dir).unwrap();
    let target = dir.join("target.txt");
    fs::write(&target, b"original-content").unwrap();

    // (a) Cancel wins right before `CommitGate::claim_commit()` (after the final `is_cancelled()`
    //     check): returns `Cancelled`, synchronously unlinks the staging file BEFORE the paused
    //     worker resumes, and NEVER replaces the destination even after the worker resumes.
    {
        let (broker, guest, _port) = broker_and_guest(32);
        guest.add_file("/tmp/new.txt", b"replacement".to_vec());
        let options = fast_cp();
        let cancel = options.cancel.clone();
        let (entered_tx, entered_rx) = channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_release = release.clone();
        let (resumed_tx, resumed_rx) = channel();

        let anchored = AnchoredDir::open(&dir).unwrap();
        let sink = AnchoredFileSink::new(anchored, "target.txt".into()).with_commit_hooks(CommitHooks {
            before_claim: Some(Box::new(move || {
                let _ = entered_tx.send(());
                let (lock, cond) = &*worker_release;
                let _guard = cond.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
                let _ = resumed_tx.send(());
            })),
            ..CommitHooks::default()
        });

        let handle = thread::spawn(move || {
            let (res, _) = run_cp_get_to_sink(&*broker, "/tmp/new.txt", sink, &options);
            res
        });

        entered_rx.recv_timeout(Duration::from_secs(3)).expect("worker paused before CommitGate CAS");
        assert_eq!(
            dir_entries(&dir),
            vec!["target.txt"],
            "O_TMPFILE staging must leave zero directory entries before CommitGate CAS"
        );

        let started = Instant::now();
        cancel.store(true, Ordering::Release);
        let res = handle.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "cancel stalled before CommitGate");
        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        assert_eq!(fs::read(&target).unwrap(), b"original-content");
        assert_eq!(
            dir_entries(&dir),
            vec!["target.txt"],
            "staging file must be unlinked synchronously even while worker is still paused"
        );

        // Resume paused worker and verify `renameat` is never called.
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        resumed_rx.recv_timeout(Duration::from_secs(3)).expect("worker resumed");
        thread::sleep(Duration::from_millis(30));
        assert_eq!(fs::read(&target).unwrap(), b"original-content", "worker must never rename after cancel");
        assert_eq!(dir_entries(&dir), vec!["target.txt"]);
    }

    // (b) Worker crosses `CommitGate::claim_commit()` before cancel: caller waits for `renameat`
    //     and reports truthful confirmed success (`error: None, files: 1`) instead of `Cancelled`.
    {
        let (broker, guest, _port) = broker_and_guest(32);
        guest.add_file("/tmp/new.txt", b"new-content".to_vec());
        let options = fast_cp();
        let cancel = options.cancel.clone();
        let look = options.timing.look;
        let (entered_tx, entered_rx) = channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_release = release.clone();

        let anchored = AnchoredDir::open(&dir).unwrap();
        let sink = AnchoredFileSink::new(anchored, "target.txt".into()).with_commit_hooks(CommitHooks {
            after_claim_before_rename: Some(Box::new(move || {
                let _ = entered_tx.send(());
                let (lock, cond) = &*worker_release;
                let _guard = cond.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
            })),
            ..CommitHooks::default()
        });

        let handle = thread::spawn(move || {
            let (res, _) = run_cp_get_to_sink(&*broker, "/tmp/new.txt", sink, &options);
            res
        });

        entered_rx.recv_timeout(Duration::from_secs(3)).expect("worker entered COMMITTING");
        cancel.store(true, Ordering::Release);
        thread::sleep(look * 4);
        assert!(!handle.is_finished(), "caller must wait for in-flight renameat after COMMITTING");

        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        let res = handle.join().unwrap();
        assert_eq!(res.error, None, "post-gate commit must report truthful success: {res:?}");
        assert_eq!((res.files, res.bytes), (1, 11));
        assert_eq!(fs::read(&target).unwrap(), b"new-content");
        assert_eq!(dir_entries(&dir), vec!["target.txt"]);
    }

    // (c) Worker crosses `CommitGate::claim_commit()` before cancel, then `renameat` fails with
    //     `EISDIR`: caller reports truthful I/O failure (`StartFailed`) and temp file is unlinked.
    {
        let (broker, guest, _port) = broker_and_guest(32);
        guest.add_file("/tmp/fail.txt", b"cannot-replace-dir".to_vec());
        let options = fast_cp();
        let cancel = options.cancel.clone();
        let look = options.timing.look;
        let (entered_tx, entered_rx) = channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_release = release.clone();

        let anchored = AnchoredDir::open(&dir).unwrap();
        let sink = AnchoredFileSink::new(anchored, "target.txt".into()).with_commit_hooks(CommitHooks {
            after_claim_before_rename: Some(Box::new(move || {
                let _ = entered_tx.send(());
                let (lock, cond) = &*worker_release;
                let _guard = cond.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
            })),
            ..CommitHooks::default()
        });

        let handle = thread::spawn(move || {
            let (res, _) = run_cp_get_to_sink(&*broker, "/tmp/fail.txt", sink, &options);
            res
        });

        entered_rx.recv_timeout(Duration::from_secs(3)).expect("worker entered COMMITTING");
        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();
        cancel.store(true, Ordering::Release);
        thread::sleep(look * 4);
        assert!(!handle.is_finished());

        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        let res = handle.join().unwrap();
        assert_eq!(res.error, Some(ExecError::StartFailed), "failed renameat must report I/O error: {res:?}");
        assert_eq!(
            dir_entries(&dir),
            vec!["target.txt"],
            "staging file must be unlinked on renameat failure"
        );
    }
}

#[test]
fn cp_cancel_preserves_guest_cleanup_warning_and_connection_lost_in_result_and_json() {
    let scratch = Scratch::new();
    let src = scratch.write("upload.txt", vec![b'P'; 300 * 1024]);
    let dst = scratch.path("download.txt");
    let warning =
        "the copy was cancelled, and its unfinished file, whose name starts with .gh-cp-, may still be there";

    let run_cancelled_put = |guest_error: ExecError, guest_msg: Option<&str>| {
        let options = fast_cp();
        let cancel = options.cancel.clone();
        let (near, far) = stream_pair();
        let connector = OneStream::new(near);
        let msg = guest_msg.map(str::to_owned);
        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let _ = far.wait_for(FrameType::Open);
            cancel.store(true, Ordering::Release);
            let _ = far.wait_for(FrameType::Cancel);
            far.finish(&ResultPayload::Cp(CpResultPayload {
                error: Some(guest_error),
                message: msg,
                files: 0,
                bytes: 0,
                skipped: Vec::new(),
                failure_kind: None,
            }));
        });
        let res = run_cp_put(&connector, src.to_str().unwrap(), "/guest/dst.txt", &options);
        far_handle.join().unwrap();
        res
    };

    // 1. PUT cancelled + guest cleanup warning -> exit 130 AND warning preserved in CpResult & JSON.
    let res = run_cancelled_put(ExecError::Cancelled, Some(warning));
    assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
    assert_eq!(res.error.unwrap().cli_exit_code(), 130);
    assert_eq!(res.message.as_deref(), Some(warning));
    let json = serde_json::to_value(&res).unwrap();
    assert_eq!(json["error"], "cancelled");
    assert_eq!(json["message"], warning);

    // 2. PUT cancelled + guest ConnectionLost warning -> preserves ConnectionLost (125) & message.
    let lost = run_cancelled_put(ExecError::ConnectionLost, Some("guest cleanup timed out"));
    assert_eq!(lost.error, Some(ExecError::ConnectionLost), "{lost:?}");
    assert_eq!(lost.error.unwrap().cli_exit_code(), 125);
    assert_eq!(lost.message.as_deref(), Some("guest cleanup timed out"));

    // 3. PUT cancelled + empty/None guest message -> falls back to host cancellation message.
    for empty in [None, Some(""), Some("   ")] {
        let fallback = run_cancelled_put(ExecError::Cancelled, empty);
        assert_eq!(fallback.error, Some(ExecError::Cancelled), "{fallback:?}");
        assert_eq!(fallback.message.as_deref(), Some("It was cancelled."));
    }

    // 4. GET cancelled + guest Cancelled warning or ConnectionLost warning -> both preserved.
    for (guest_error, expected_error, msg) in [
        (ExecError::Cancelled, ExecError::Cancelled, warning),
        (ExecError::ConnectionLost, ExecError::ConnectionLost, "guest worker stuck"),
    ] {
        let options = fast_cp();
        let cancel = options.cancel.clone();
        let (near, far) = stream_pair();
        let connector = OneStream::new(near);
        let msg_owned = msg.to_owned();
        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let _ = far.wait_for(FrameType::Open);
            cancel.store(true, Ordering::Release);
            let _ = far.wait_for(FrameType::Cancel);
            far.finish(&ResultPayload::Cp(CpResultPayload {
                error: Some(guest_error),
                message: Some(msg_owned),
                files: 0,
                bytes: 0,
                skipped: Vec::new(),
                failure_kind: None,
            }));
        });
        let get_res = run_cp_get(&connector, "/guest/src.txt", dst.to_str().unwrap(), &options);
        far_handle.join().unwrap();
        assert_eq!(get_res.error, Some(expected_error), "{get_res:?}");
        assert_eq!(get_res.message.as_deref(), Some(msg));
    }
}
