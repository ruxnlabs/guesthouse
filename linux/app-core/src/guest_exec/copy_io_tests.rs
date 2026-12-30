//! Subprocess and isolation regression tests for stalled local I/O cancellation:
//! - Synchronous staging-file cleanup before returning `Cancelled` (exit 130), even while the
//!   sink worker remains permanently blocked in `write()` or `sync_all()`/`commit()`.
//! - Graceful worker join + hard detached-worker cap (`MAX_DETACHED_IO_WORKERS`) and clean
//!   recovery back to 0 once stalled reads are released.

use super::Timing;
use super::connect::GuestStream;
use super::copy::{
    CP_PUT_CANCEL_WAIT, CpOptions, run_cp_get, run_cp_get_to_sink, run_cp_put, run_cp_put_from_reader,
};
use super::copy_fs::{
    AnchoredDir, AnchoredFileSink, CommitError, CommitGate, CpSink, StageHooks, StagedFileCleanup,
};
use super::copy_io::{
    MAX_DETACHED_IO_WORKERS, MAX_IO_WORKERS, TOO_MANY_STALLED_IO_MESSAGE, detached_io_workers,
    live_io_workers, peak_live_io_workers, reset_peak_live_io_workers,
};
use super::copy_stage::set_force_named_staging;
use super::mock::{OneStream, stream_pair, wait_until};
use super::tests::{FarEnd, broker_and_guest};
use crate::testing::Scratch;
use guesthouse_guest_exec::{CpResultPayload, ExecError, FrameType, ResultPayload, encode_frame};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MODE_ENV: &str = "GUESTHOUSE_CP_IO_TEST_MODE";
const DIR_ENV: &str = "GUESTHOUSE_CP_IO_TEST_DIR";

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

struct RestoreDirMode(PathBuf);

impl Drop for RestoreDirMode {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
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

/// Wraps a real [`AnchoredFileSink`] so a staging file is created, then stalls permanently on
/// either the first write chunk or inside `commit` before the `CommitGate` transition.
struct StalledAnchoredSink {
    inner: AnchoredFileSink,
    stall_on_commit: bool,
    writes_seen: usize,
    entered: Option<std::sync::mpsc::Sender<()>>,
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl StalledAnchoredSink {
    fn block(&mut self) {
        if let Some(tx) = self.entered.take() {
            let _ = tx.send(());
        }
        let (lock, cond) = &*self.release;
        let _guard = cond.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
    }
}

impl CpSink for StalledAnchoredSink {
    fn prepare(&mut self) -> io::Result<()> {
        self.inner.prepare()
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writes_seen += 1;
        self.inner.write_chunk(bytes)?;
        if !self.stall_on_commit && self.writes_seen == 1 {
            self.block();
        }
        Ok(())
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        if self.stall_on_commit {
            self.block();
        }
        self.inner.commit(is_cancelled, gate)
    }

    fn staged_cleanup(&self) -> Option<StagedFileCleanup> {
        self.inner.staged_cleanup()
    }

    fn set_gate(&mut self, gate: CommitGate) {
        self.inner.set_gate(gate);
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

/// Subprocess worker executing isolated stalled-I/O and detached-worker-cap scenarios.
#[test]
#[ignore = "a part of another test"]
fn cp_io_edge_subprocess_helper() {
    let Ok(mode) = std::env::var(MODE_ENV) else {
        return;
    };
    match mode.as_str() {
        "stalled-write" | "stalled-commit" => {
            let dir = std::path::PathBuf::from(std::env::var(DIR_ENV).expect("dir env"));
            let stall_on_commit = mode == "stalled-commit";
            let (broker, guest, _port) = broker_and_guest(32);
            guest.add_file("/guest/stalled.bin", vec![b'Z'; 16 * 1024]);

            let options = fast_cp();
            let cancel = options.cancel.clone();
            let (entered_tx, entered_rx) = channel();
            let never_release = Arc::new((Mutex::new(false), Condvar::new()));
            let anchored = AnchoredDir::open(&dir).unwrap();
            let sink = StalledAnchoredSink {
                inner: AnchoredFileSink::new(anchored, "keep.txt".into()),
                stall_on_commit,
                writes_seen: 0,
                entered: Some(entered_tx),
                release: never_release,
            };

            let trigger = thread::spawn(move || {
                entered_rx.recv_timeout(Duration::from_secs(3)).expect("sink entered stalled op");
                cancel.store(true, Ordering::Release);
            });

            let (res, _) = run_cp_get_to_sink(&*broker, "/guest/stalled.bin", sink, &options);
            trigger.join().unwrap();
            assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
            let code = res.error.unwrap().cli_exit_code();
            assert_eq!(code, 130);
            // Exit immediately while the blocked sink worker is STILL stuck in `block()`.
            std::process::exit(i32::from(code));
        }
        "detached-cap" => {
            assert_eq!(detached_io_workers(), 0, "must start at 0 detached workers");

            let scratch = Scratch::new();
            let src_file = scratch.write("normal.txt", b"hello-world");
            let dst_file = scratch.path("out.txt");
            let (broker, guest, _port) = broker_and_guest(32);
            guest.add_file("/guest/small.txt", b"hi".to_vec());

            // 1. Pre-cancelled calls spawn 0 workers.
            let pre_cancelled = fast_cp();
            pre_cancelled.cancel.store(true, Ordering::Release);
            let pre_put = run_cp_put(&*broker, src_file.to_str().unwrap(), "/guest/pre", &pre_cancelled);
            assert_eq!(pre_put.error, Some(ExecError::Cancelled));
            let pre_get =
                run_cp_get(&*broker, "/guest/small.txt", dst_file.to_str().unwrap(), &pre_cancelled);
            assert_eq!(pre_get.error, Some(ExecError::Cancelled));
            assert_eq!(detached_io_workers(), 0);

            // 2. Non-stalled cancelled read joins cleanly within the grace window (0 detached).
            {
                let opts = fast_cp();
                let cancel = opts.cancel.clone();
                let (entered_tx, entered_rx) = channel();
                let release = Arc::new((Mutex::new(false), Condvar::new()));
                let reader = BlockingReader { entered: Some(entered_tx), release: release.clone() };
                let broker_c = Arc::clone(&broker);
                let handle = thread::spawn(move || {
                    let (res, _) = run_cp_put_from_reader(&*broker_c, reader, "/guest/grace", None, &opts);
                    res
                });
                entered_rx.recv_timeout(Duration::from_secs(3)).expect("reader entered");
                cancel.store(true, Ordering::Release);
                // Release immediately so the worker exits within `WORKER_JOIN_GRACE` and is joined.
                *release.0.lock().unwrap() = true;
                release.1.notify_all();
                let res = handle.join().unwrap();
                assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
                assert_eq!(detached_io_workers(), 0, "unblocked worker must be joined, not detached");
            }

            // 3. Eight cancelled blocked reads strictly cap detached workers at `MAX_DETACHED_IO_WORKERS`.
            let release = Arc::new((Mutex::new(false), Condvar::new()));
            for attempt in 0..8 {
                let opts = fast_cp();
                let cancel = opts.cancel.clone();
                let (entered_tx, entered_rx) = channel();
                let reader = BlockingReader { entered: Some(entered_tx), release: release.clone() };
                let broker_c = Arc::clone(&broker);
                let dst = format!("/guest/blocked-{attempt}");
                if attempt < MAX_DETACHED_IO_WORKERS {
                    let handle = thread::spawn(move || {
                        let (res, _) = run_cp_put_from_reader(&*broker_c, reader, &dst, None, &opts);
                        res
                    });
                    entered_rx.recv_timeout(Duration::from_secs(3)).expect("reader entered blocked read");
                    cancel.store(true, Ordering::Release);
                    let res = handle.join().unwrap();
                    assert_eq!(res.error, Some(ExecError::Cancelled), "attempt {attempt}: {res:?}");
                    assert_eq!(
                        detached_io_workers(),
                        attempt + 1,
                        "expected detached count {} after attempt {attempt}",
                        attempt + 1
                    );
                } else {
                    let (res, _) = run_cp_put_from_reader(&*broker_c, reader, &dst, None, &opts);
                    assert_eq!(res.error, Some(ExecError::StartFailed), "attempt {attempt}: {res:?}");
                    assert_eq!(res.message.as_deref(), Some(TOO_MANY_STALLED_IO_MESSAGE));
                    assert!(
                        entered_rx.try_recv().is_err(),
                        "cap-rejected attempt {attempt} must not spawn a worker"
                    );
                    assert_eq!(detached_io_workers(), MAX_DETACHED_IO_WORKERS);
                }
            }

            // Local file `run_cp_put` / `run_cp_get` are also refused while cap is saturated.
            let capped_put = run_cp_put(&*broker, src_file.to_str().unwrap(), "/guest/cap", &fast_cp());
            assert_eq!(capped_put.error, Some(ExecError::StartFailed));
            assert_eq!(capped_put.message.as_deref(), Some(TOO_MANY_STALLED_IO_MESSAGE));
            let capped_get = run_cp_get(&*broker, "/guest/small.txt", dst_file.to_str().unwrap(), &fast_cp());
            assert_eq!(capped_get.error, Some(ExecError::StartFailed));
            assert_eq!(capped_get.message.as_deref(), Some(TOO_MANY_STALLED_IO_MESSAGE));

            // 4. Releasing the blocked reads decrements detached workers cleanly back to 0.
            *release.0.lock().unwrap() = true;
            release.1.notify_all();
            wait_until("detached workers return to 0", || detached_io_workers() == 0);

            // 5. Subsequent copies succeed cleanly after recovery.
            let ok_put = run_cp_put(&*broker, src_file.to_str().unwrap(), "/guest/recovered.txt", &fast_cp());
            assert_eq!(ok_put.error, None, "{ok_put:?}");
            let ok_get = run_cp_get(&*broker, "/guest/recovered.txt", dst_file.to_str().unwrap(), &fast_cp());
            assert_eq!(ok_get.error, None, "{ok_get:?}");
            assert_eq!(fs::read(&dst_file).unwrap(), b"hello-world");
            assert_eq!(detached_io_workers(), 0);
        }
        "after-openat2" => {
            let dir = PathBuf::from(std::env::var(DIR_ENV).expect("dir env"));
            let (broker, guest, _port) = broker_and_guest(32);
            guest.add_file("/guest/race.bin", vec![b'R'; 16 * 1024]);

            let options = fast_cp();
            let cancel = options.cancel.clone();
            let (entered_tx, entered_rx) = channel();
            let never_release = Arc::new((Mutex::new(false), Condvar::new()));
            let anchored = AnchoredDir::open(&dir).unwrap();
            let sink = AnchoredFileSink::new(anchored, "keep.txt".into()).with_stage_hooks(StageHooks {
                force_named: true,
                after_temp_created: Some(Box::new(move || {
                    let _ = entered_tx.send(());
                    let (lock, cond) = &*never_release;
                    let _guard = cond.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
                })),
                ..StageHooks::default()
            });

            let dir_check = dir.clone();
            let trigger = thread::spawn(move || {
                entered_rx.recv_timeout(Duration::from_secs(3)).expect("worker paused right after openat2");
                let entries = dir_entries(&dir_check);
                assert_eq!(
                    entries.len(),
                    2,
                    "expected empty named fallback staging file on disk before cancel: {entries:?}"
                );
                let staged = entries.iter().find(|n| n.starts_with(".gh-cp-")).expect("staging file");
                assert_eq!(fs::metadata(dir_check.join(staged)).unwrap().len(), 0);
                cancel.store(true, Ordering::Release);
            });

            let (res, _) = run_cp_get_to_sink(&*broker, "/guest/race.bin", sink, &options);
            trigger.join().unwrap();
            assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
            let code = res.error.unwrap().cli_exit_code();
            assert_eq!(code, 130);
            std::process::exit(i32::from(code));
        }
        "ro-dest-cancel" => {
            // Exercise Finding #5.2 leftover warnings on the named fallback path end-to-end.
            set_force_named_staging(true);
            let dir = PathBuf::from(std::env::var(DIR_ENV).expect("dir env"));
            fs::create_dir_all(&dir).unwrap();
            let _restore = RestoreDirMode(dir.clone());
            let dst = dir.join("out.bin");
            let chunk = vec![b'A'; 64 * 1024];

            // (a) Write 128 KiB, chmod 0555 dest dir, cancel between chunks -> exit 130 + warning.
            {
                let options = fast_cp();
                let cancel = options.cancel.clone();
                let (near, far) = stream_pair();
                let connector = OneStream::new(near);
                let dir_far = dir.clone();
                let chunk_far = chunk.clone();
                let far_handle = thread::spawn(move || {
                    let mut far = FarEnd::of(far);
                    far.answer_hello();
                    let _ = far.wait_for(FrameType::Open);
                    far.stream.write_all(&encode_frame(FrameType::Data, 1, &chunk_far).unwrap()).unwrap();
                    far.stream.write_all(&encode_frame(FrameType::Data, 1, &chunk_far).unwrap()).unwrap();
                    far.stream.flush().unwrap();
                    wait_until("128 KiB staged on disk", || {
                        dir_entries(&dir_far).iter().any(|n| {
                            n.starts_with(".gh-cp-")
                                && fs::metadata(dir_far.join(n)).is_ok_and(|m| m.len() == 128 * 1024)
                        })
                    });
                    fs::set_permissions(&dir_far, fs::Permissions::from_mode(0o555)).unwrap();
                    cancel.store(true, Ordering::Release);
                    let _ = far.wait_for(FrameType::Cancel);
                    far.finish(&ResultPayload::Cp(CpResultPayload {
                        error: Some(ExecError::Cancelled),
                        message: None,
                        files: 0,
                        bytes: 0,
                        skipped: Vec::new(),
                        failure_kind: None,
                    }));
                });

                let res = run_cp_get(&connector, "/guest/ro.bin", dst.to_str().unwrap(), &options);
                far_handle.join().unwrap();
                assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
                assert_eq!(res.error.unwrap().cli_exit_code(), 130);
                let entries = dir_entries(&dir);
                assert_eq!(entries.len(), 1, "expected leftover staging file: {entries:?}");
                let leftover = &entries[0];
                assert!(leftover.starts_with(".gh-cp-"), "{leftover}");
                assert_eq!(fs::metadata(dir.join(leftover)).unwrap().len(), 128 * 1024);
                let msg = res.message.as_deref().unwrap_or("");
                assert!(
                    msg.contains(leftover)
                        && msg.contains("could not be removed")
                        && msg.contains("may still be there"),
                    "missing leftover staging warning in {res:?}"
                );
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
                fs::remove_file(dir.join(leftover)).unwrap();
            }

            // (b) Cancel while sink worker is stalled in write_chunk on 0555 dir -> warning via SinkError.
            {
                let options = fast_cp();
                let cancel = options.cancel.clone();
                let (entered_tx, entered_rx) = channel();
                let release = Arc::new((Mutex::new(false), Condvar::new()));
                let anchored = AnchoredDir::open(&dir).unwrap();
                let sink = StalledAnchoredSink {
                    inner: AnchoredFileSink::new(anchored, "stalled-ro.bin".into()),
                    stall_on_commit: false,
                    writes_seen: 0,
                    entered: Some(entered_tx),
                    release: release.clone(),
                };
                let (near, far) = stream_pair();
                let connector = OneStream::new(near);
                let dir_far = dir.clone();
                let chunk_far = chunk.clone();
                let far_handle = thread::spawn(move || {
                    let mut far = FarEnd::of(far);
                    far.answer_hello();
                    let _ = far.wait_for(FrameType::Open);
                    far.stream.write_all(&encode_frame(FrameType::Data, 1, &chunk_far).unwrap()).unwrap();
                    far.stream.flush().unwrap();
                    entered_rx.recv_timeout(Duration::from_secs(3)).expect("stalled in write_chunk");
                    fs::set_permissions(&dir_far, fs::Permissions::from_mode(0o555)).unwrap();
                    cancel.store(true, Ordering::Release);
                    let _ = far.wait_for(FrameType::Cancel);
                    far.finish(&ResultPayload::Cp(CpResultPayload {
                        error: Some(ExecError::Cancelled),
                        message: None,
                        files: 0,
                        bytes: 0,
                        skipped: Vec::new(),
                        failure_kind: None,
                    }));
                });

                let (res, _) = run_cp_get_to_sink(&connector, "/guest/ro-stall.bin", sink, &options);
                far_handle.join().unwrap();
                assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
                assert_eq!(res.error.unwrap().cli_exit_code(), 130);
                let entries = dir_entries(&dir);
                assert_eq!(entries.len(), 1, "{entries:?}");
                let leftover = &entries[0];
                let msg = res.message.as_deref().unwrap_or("");
                assert_eq!(
                    msg.matches("could not be removed").count(),
                    1,
                    "warning must appear exactly once: {res:?}"
                );
                assert!(msg.contains(leftover) && msg.contains("may still be there"), "{res:?}");
                *release.0.lock().unwrap() = true;
                release.1.notify_all();
                wait_until("stalled sink worker exits", || live_io_workers() == 0);
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
                fs::remove_file(dir.join(leftover)).unwrap();
            }

            // (c) Failed GET after 128 KiB on 0555 dir -> StartFailed + leftover staging warning.
            {
                let options = fast_cp();
                let (near, far) = stream_pair();
                let connector = OneStream::new(near);
                let dir_far = dir.clone();
                let chunk_far = chunk;
                let far_handle = thread::spawn(move || {
                    let mut far = FarEnd::of(far);
                    far.answer_hello();
                    let _ = far.wait_for(FrameType::Open);
                    far.stream.write_all(&encode_frame(FrameType::Data, 1, &chunk_far).unwrap()).unwrap();
                    far.stream.write_all(&encode_frame(FrameType::Data, 1, &chunk_far).unwrap()).unwrap();
                    far.stream.flush().unwrap();
                    wait_until("128 KiB staged before guest error", || {
                        dir_entries(&dir_far).iter().any(|n| {
                            n.starts_with(".gh-cp-")
                                && fs::metadata(dir_far.join(n)).is_ok_and(|m| m.len() == 128 * 1024)
                        })
                    });
                    fs::set_permissions(&dir_far, fs::Permissions::from_mode(0o555)).unwrap();
                    far.finish(&ResultPayload::Cp(CpResultPayload {
                        error: Some(ExecError::StartFailed),
                        message: Some("guest read failed".into()),
                        files: 0,
                        bytes: 0,
                        skipped: Vec::new(),
                        failure_kind: None,
                    }));
                });

                let res = run_cp_get(&connector, "/guest/ro-fail.bin", dst.to_str().unwrap(), &options);
                far_handle.join().unwrap();
                assert_eq!(res.error, Some(ExecError::StartFailed), "{res:?}");
                let entries = dir_entries(&dir);
                assert_eq!(entries.len(), 1, "{entries:?}");
                let leftover = &entries[0];
                let msg = res.message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("guest read failed")
                        && msg.contains(leftover)
                        && msg.contains("could not be removed"),
                    "failed GET missing leftover staging warning: {res:?}"
                );
            }
        }
        "concurrent-cap" => {
            assert_eq!((live_io_workers(), detached_io_workers()), (0, 0));
            let (broker, _guest, _port) = broker_and_guest(32);

            for cancel_immediately in [false, true] {
                reset_peak_live_io_workers();
                let barrier = Arc::new(Barrier::new(6));
                let release = Arc::new((Mutex::new(false), Condvar::new()));
                let (entered_tx, entered_rx) = channel::<usize>();
                let cancels: Vec<Arc<AtomicBool>> =
                    (0..6).map(|_| Arc::new(AtomicBool::new(false))).collect();

                let mut handles = Vec::new();
                for (idx, cancel) in cancels.iter().enumerate() {
                    let broker_c = Arc::clone(&broker);
                    let barrier_c = Arc::clone(&barrier);
                    let release_c = Arc::clone(&release);
                    let entered_c = entered_tx.clone();
                    let cancel_c = Arc::clone(cancel);
                    handles.push(thread::spawn(move || {
                        let (tx, rx) = channel();
                        let waiter = thread::spawn(move || {
                            if rx.recv().is_ok() {
                                let _ = entered_c.send(idx);
                            }
                        });
                        let reader = BlockingReader { entered: Some(tx), release: release_c };
                        let mut opts = fast_cp();
                        opts.cancel = cancel_c;
                        barrier_c.wait();
                        let (res, _) = run_cp_put_from_reader(
                            &*broker_c,
                            reader,
                            &format!("/guest/conc-{idx}"),
                            None,
                            &opts,
                        );
                        let _ = waiter.join();
                        (idx, res)
                    }));
                }
                drop(entered_tx);

                let mut entered = Vec::new();
                for _ in 0..MAX_IO_WORKERS {
                    entered.push(
                        entered_rx.recv_timeout(Duration::from_secs(3)).expect("4 workers must enter read"),
                    );
                }
                assert!(live_io_workers() <= MAX_IO_WORKERS);
                assert!(peak_live_io_workers() <= MAX_IO_WORKERS);

                if !cancel_immediately {
                    // Let the 2 excess ops hit the slot wait budget while 4 active ops remain blocked.
                    thread::sleep(Duration::from_millis(320));
                }
                for &idx in &entered {
                    cancels[idx].store(true, Ordering::Release);
                }

                let mut cancelled = 0usize;
                let mut rejected = 0usize;
                for handle in handles {
                    let (idx, res) = handle.join().unwrap();
                    if res.error == Some(ExecError::Cancelled) {
                        cancelled += 1;
                    } else if res.error == Some(ExecError::StartFailed)
                        && res.message.as_deref() == Some(TOO_MANY_STALLED_IO_MESSAGE)
                    {
                        rejected += 1;
                    } else {
                        panic!("unexpected outcome for idx={idx} (immediate={cancel_immediately}): {res:?}");
                    }
                }
                assert_eq!(cancelled, MAX_IO_WORKERS, "immediate={cancel_immediately}");
                assert_eq!(rejected, 2, "immediate={cancel_immediately}");
                assert!(
                    peak_live_io_workers() <= MAX_IO_WORKERS,
                    "peak live workers {} exceeded cap {}",
                    peak_live_io_workers(),
                    MAX_IO_WORKERS
                );
                assert_eq!(detached_io_workers(), MAX_IO_WORKERS);
                assert_eq!(live_io_workers(), MAX_IO_WORKERS);

                *release.0.lock().unwrap() = true;
                release.1.notify_all();
                wait_until("concurrent-cap workers return to 0", || {
                    live_io_workers() == 0 && detached_io_workers() == 0
                });
            }
        }
        other => panic!("unknown cp_io_edge_subprocess_helper mode: {other}"),
    }
}

#[test]
fn cp_stalled_write_and_commit_cancel_subprocess_exits_130_with_zero_staging_files() {
    for mode in ["stalled-write", "stalled-commit"] {
        let scratch = Scratch::new();
        let dir = scratch.path("dest");
        fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("keep.txt");
        fs::write(&existing, b"keep-original").unwrap();

        let started = Instant::now();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "guest_exec::copy_io_tests::cp_io_edge_subprocess_helper",
                "--nocapture",
            ])
            .env(MODE_ENV, mode)
            .env(DIR_ENV, &dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            output.status.code(),
            Some(130),
            "mode={mode} expected exit 130, got {:?}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(elapsed < Duration::from_secs(3), "mode={mode} stalled: {elapsed:?}");
        assert_eq!(fs::read(&existing).unwrap(), b"keep-original");
        assert_eq!(
            dir_entries(&dir),
            vec!["keep.txt"],
            "mode={mode} left staging file behind after exiting 130"
        );
    }
}

#[test]
fn cp_cancelled_blocked_reads_cap_detached_workers_and_recover_on_release() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "guest_exec::copy_io_tests::cp_io_edge_subprocess_helper",
            "--nocapture",
        ])
        .env(MODE_ENV, "detached-cap")
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "detached-cap subprocess failed: {:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn cp_staging_creation_race_after_openat2_subprocess_exits_130_with_zero_staging_files() {
    let scratch = Scratch::new();
    let dir = scratch.path("dest");
    fs::create_dir_all(&dir).unwrap();
    let existing = dir.join("keep.txt");
    fs::write(&existing, b"keep-original").unwrap();

    let started = Instant::now();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "guest_exec::copy_io_tests::cp_io_edge_subprocess_helper",
            "--nocapture",
        ])
        .env(MODE_ENV, "after-openat2")
        .env(DIR_ENV, &dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(
        output.status.code(),
        Some(130),
        "after-openat2 expected exit 130, got {:?}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(elapsed < Duration::from_secs(3), "after-openat2 stalled: {elapsed:?}");
    assert_eq!(fs::read(&existing).unwrap(), b"keep-original");
    assert_eq!(
        dir_entries(&dir),
        vec!["keep.txt"],
        "after-openat2 left staging file behind after exiting 130"
    );
}

#[test]
fn cp_get_readonly_dest_cancel_and_failure_warn_about_leftover_staging_file() {
    let scratch = Scratch::new();
    fs::set_permissions(scratch.root(), fs::Permissions::from_mode(0o777)).unwrap();
    let dir = scratch.path("ro-dest");

    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--ignored",
        "--exact",
        "guest_exec::copy_io_tests::cp_io_edge_subprocess_helper",
        "--nocapture",
    ])
    .env(MODE_ENV, "ro-dest-cancel")
    .env(DIR_ENV, &dir)
    .stdin(Stdio::null());
    if rustix::process::geteuid().is_root() {
        cmd.uid(65534).gid(65534);
    }

    let output = cmd.output().unwrap();
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
    assert!(
        output.status.success(),
        "ro-dest-cancel subprocess failed: {:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn cp_six_overlapping_blocked_ops_never_exceed_worker_cap_and_recover() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "guest_exec::copy_io_tests::cp_io_edge_subprocess_helper",
            "--nocapture",
        ])
        .env(MODE_ENV, "concurrent-cap")
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "concurrent-cap subprocess failed: {:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn cp_put_default_cancel_wait_receives_delayed_guest_cleanup_warning() {
    assert!(CP_PUT_CANCEL_WAIT >= Duration::from_secs(8));

    let scratch = Scratch::new();
    let src = scratch.write("slow-cleanup.bin", vec![b'P'; 256 * 1024]);
    let warning =
        "the copy was cancelled, and its unfinished file, whose name starts with .gh-cp-, may still be there";

    let options = CpOptions::default();
    let cancel = options.cancel.clone();
    let (near, far) = stream_pair();
    let connector = OneStream::new(near);

    let far_handle = thread::spawn(move || {
        let mut far = FarEnd::of(far);
        far.answer_hello();
        let _ = far.wait_for(FrameType::Open);
        cancel.store(true, Ordering::Release);
        let _ = far.wait_for(FrameType::Cancel);
        // Exceeds the old 3.0s `Timing::default().after_cancel` budget.
        thread::sleep(Duration::from_millis(3150));
        far.finish(&ResultPayload::Cp(CpResultPayload {
            error: Some(ExecError::Cancelled),
            message: Some(warning.into()),
            files: 0,
            bytes: 0,
            skipped: Vec::new(),
            failure_kind: None,
        }));
    });

    let res = run_cp_put(&connector, src.to_str().unwrap(), "/guest/dst.bin", &options);
    far_handle.join().unwrap();

    assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
    assert_eq!(res.error.unwrap().cli_exit_code(), 130);
    assert_eq!(res.message.as_deref(), Some(warning));
}

#[test]
fn cp_put_unconfirmed_cancel_timeout_and_disconnect_warn_about_guest_leftovers() {
    let scratch = Scratch::new();
    let src = scratch.write("unconfirmed.bin", vec![b'U'; 128 * 1024]);

    // (a) Guest never responds within `put_cancel_wait` -> Cancelled (130) + explicit `.gh-cp-` warning.
    {
        let mut options = fast_cp();
        options.put_cancel_wait = Some(Duration::from_millis(100));
        let cancel = options.cancel.clone();
        let (near, far) = stream_pair();
        let connector = OneStream::new(near);
        let (done_tx, done_rx) = channel();

        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let _ = far.wait_for(FrameType::Open);
            cancel.store(true, Ordering::Release);
            let _ = far.wait_for(FrameType::Cancel);
            let _ = done_rx.recv_timeout(Duration::from_secs(3));
        });

        let started = Instant::now();
        let res = run_cp_put(&connector, src.to_str().unwrap(), "/guest/timeout.bin", &options);
        let elapsed = started.elapsed();
        let _ = done_tx.send(());
        far_handle.join().unwrap();

        assert!(elapsed < Duration::from_secs(1), "short override wait stalled: {elapsed:?}");
        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        let msg = res.message.as_deref().unwrap_or("");
        assert!(
            msg.contains("Guest cleanup was not confirmed") && msg.contains(".gh-cp-"),
            "missing guest leftover warning on cancel timeout: {res:?}"
        );
    }

    // (b) Connection drops after CANCEL before RESULT -> Cancelled (130) + explicit `.gh-cp-` warning.
    {
        let options = fast_cp();
        let cancel = options.cancel.clone();
        let (near, far) = stream_pair();
        let connector = OneStream::new(near);

        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let _ = far.wait_for(FrameType::Open);
            cancel.store(true, Ordering::Release);
            let _ = far.wait_for(FrameType::Cancel);
            // Close stream without sending RESULT.
            let _ = far.stream.shutdown_both();
        });

        let res = run_cp_put(&connector, src.to_str().unwrap(), "/guest/drop.bin", &options);
        far_handle.join().unwrap();

        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        let msg = res.message.as_deref().unwrap_or("");
        assert!(
            msg.contains("connection was lost")
                && msg.contains("Guest cleanup was not confirmed")
                && msg.contains(".gh-cp-"),
            "missing guest leftover warning on cancel disconnect: {res:?}"
        );
    }
}
