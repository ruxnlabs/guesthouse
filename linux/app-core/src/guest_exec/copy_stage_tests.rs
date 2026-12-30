//! Regression tests for unnamed `O_TMPFILE` primary staging and synchronized exclusive-ownership
//! named fallback staging (late-creation race, `EEXIST` collision safety, and read-only `0555`
//! destination behavior).

use super::Timing;
use super::copy::{CpOptions, run_cp_get_to_sink};
use super::copy_fs::{
    AnchoredDir, AnchoredFileSink, CommitError, CommitGate, CommitHooks, CpSink, StageHooks,
    StagedFileCleanup, create_temp_in_dir,
};
use super::copy_stage::STAGING_CREATION_IN_PROGRESS_WARNING;
use super::mock::{OneStream, stream_pair};
use super::tests::{FarEnd, broker_and_guest};
use crate::testing::Scratch;
use guesthouse_guest_exec::{CpResultPayload, ExecError, FrameType, ResultPayload, encode_frame};
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const STAGE_MODE_ENV: &str = "GUESTHOUSE_CP_STAGE_TEST_MODE";
const STAGE_DIR_ENV: &str = "GUESTHOUSE_CP_STAGE_TEST_DIR";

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

type ReleaseSignal = Arc<(Mutex<bool>, Condvar)>;

/// Sink wrapper that reports when `target_bytes` have been written to the underlying
/// [`AnchoredFileSink`] and optionally blocks at that point or in `commit`.
struct InspectingSink {
    inner: AnchoredFileSink,
    target_bytes: usize,
    written: usize,
    reached: Option<std::sync::mpsc::Sender<bool>>,
    release_after_write: Option<ReleaseSignal>,
    commit_entered: Option<std::sync::mpsc::Sender<()>>,
    release_in_commit: Option<ReleaseSignal>,
}

impl CpSink for InspectingSink {
    fn prepare(&mut self) -> io::Result<()> {
        self.inner.prepare()
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_chunk(bytes)?;
        self.written += bytes.len();
        if self.written >= self.target_bytes {
            if let Some(tx) = self.reached.take() {
                let _ = tx.send(self.inner.is_temp_unnamed().unwrap_or(false));
            }
            if let Some(release) = self.release_after_write.take() {
                let (lock, cond) = &*release;
                let _guard = cond.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
            }
        }
        Ok(())
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        if let Some(tx) = self.commit_entered.take() {
            let _ = tx.send(());
        }
        if let Some(release) = self.release_in_commit.take() {
            let (lock, cond) = &*release;
            let _guard = cond.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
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

#[test]
fn o_tmpfile_staging_creates_zero_dir_entries_and_commits_new_and_replacement_atomically() {
    let scratch = Scratch::new();
    let dir = scratch.path("out");
    fs::create_dir_all(&dir).unwrap();
    let payload_new = vec![b'N'; 128 * 1024];
    let payload_replace = vec![b'R'; 128 * 1024];

    // 1. Brand-new file: ZERO `.gh-cp-*` entries during 128 KiB write, then atomic commit.
    {
        let (broker, guest, _port) = broker_and_guest(32);
        guest.add_file("/guest/new.bin", payload_new.clone());
        let (reached_tx, reached_rx) = channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let anchored = AnchoredDir::open(&dir).unwrap();
        let sink = InspectingSink {
            inner: AnchoredFileSink::new(anchored, "fresh.bin".into()),
            target_bytes: 128 * 1024,
            written: 0,
            reached: Some(reached_tx),
            release_after_write: Some(release.clone()),
            commit_entered: None,
            release_in_commit: None,
        };
        let handle = thread::spawn(move || {
            let (res, _) = run_cp_get_to_sink(&*broker, "/guest/new.bin", sink, &fast_cp());
            res
        });

        let unnamed = reached_rx.recv_timeout(Duration::from_secs(3)).expect("128 KiB written");
        assert!(unnamed, "expected primary unnamed O_TMPFILE staging");
        assert!(
            dir_entries(&dir).is_empty(),
            "destination dir must contain ZERO .gh-cp-* entries while streaming: {:?}",
            dir_entries(&dir)
        );

        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        let res = handle.join().unwrap();
        assert_eq!(res.error, None, "{res:?}");
        assert_eq!((res.files, res.bytes), (1, 128 * 1024));
        assert_eq!(dir_entries(&dir), vec!["fresh.bin"]);
        assert_eq!(fs::read(dir.join("fresh.bin")).unwrap(), payload_new);
    }

    // 2. Replacing existing file: ZERO `.gh-cp-*` entries during 128 KiB write, old content still
    //    visible until commit, then atomically replaced.
    {
        let (broker, guest, _port) = broker_and_guest(32);
        guest.add_file("/guest/replace.bin", payload_replace.clone());
        let (reached_tx, reached_rx) = channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let anchored = AnchoredDir::open(&dir).unwrap();
        let sink = InspectingSink {
            inner: AnchoredFileSink::new(anchored, "fresh.bin".into()),
            target_bytes: 128 * 1024,
            written: 0,
            reached: Some(reached_tx),
            release_after_write: Some(release.clone()),
            commit_entered: None,
            release_in_commit: None,
        };
        let handle = thread::spawn(move || {
            let (res, _) = run_cp_get_to_sink(&*broker, "/guest/replace.bin", sink, &fast_cp());
            res
        });

        let unnamed = reached_rx.recv_timeout(Duration::from_secs(3)).expect("128 KiB written");
        assert!(unnamed, "expected primary unnamed O_TMPFILE staging");
        assert_eq!(
            dir_entries(&dir),
            vec!["fresh.bin"],
            "zero .gh-cp-* entries may exist while streaming replacement"
        );
        assert_eq!(fs::read(dir.join("fresh.bin")).unwrap(), payload_new);

        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        let res = handle.join().unwrap();
        assert_eq!(res.error, None, "{res:?}");
        assert_eq!(dir_entries(&dir), vec!["fresh.bin"]);
        assert_eq!(fs::read(dir.join("fresh.bin")).unwrap(), payload_replace);
    }
}

#[test]
fn o_tmpfile_linkat_retries_on_forced_eexist_without_touching_colliding_sentinel() {
    let scratch = Scratch::new();
    let dir = scratch.path("linkat-eexist");
    fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join(".gh-cp-collide.tmp");
    fs::write(&sentinel, b"do-not-delete").unwrap();
    let existing = dir.join("target.txt");
    fs::write(&existing, b"old-target").unwrap();

    let anchored = AnchoredDir::open(&dir).unwrap();
    let mut temp = anchored.create_temp().unwrap();
    assert!(temp.is_unnamed(), "expected unnamed O_TMPFILE");
    temp.write_all(b"brand-new-data").unwrap();
    assert_eq!(dir_entries(&dir), vec![".gh-cp-collide.tmp", "target.txt"]);

    let attempts = Arc::new(Mutex::new(Vec::new()));
    let attempts_gen = attempts.clone();
    let hooks = CommitHooks {
        next_candidate: Some(Box::new(move |attempt| {
            attempts_gen.lock().unwrap().push(attempt);
            if attempt == 0 { ".gh-cp-collide.tmp".into() } else { ".gh-cp-fresh-ok.tmp".into() }
        })),
        ..CommitHooks::default()
    };

    temp.commit_with_hooks("target.txt", &|| false, &CommitGate::new(), hooks).unwrap();
    assert_eq!(*attempts.lock().unwrap(), vec![0, 1], "linkat must retry once on EEXIST");
    assert_eq!(fs::read(&existing).unwrap(), b"brand-new-data");
    assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-delete", "colliding sentinel must be untouched");
    assert_eq!(dir_entries(&dir), vec![".gh-cp-collide.tmp", "target.txt"]);
}

#[test]
fn o_tmpfile_renameat_failure_unlinks_materialized_temp_entry() {
    let scratch = Scratch::new();
    let dir = scratch.path("rename-fail");
    fs::create_dir_all(&dir).unwrap();
    let target = dir.join("target.txt");
    fs::write(&target, b"original").unwrap();

    let anchored = AnchoredDir::open(&dir).unwrap();
    let mut temp = anchored.create_temp().unwrap();
    assert!(temp.is_unnamed());
    temp.write_all(b"cannot-overwrite-dir").unwrap();

    let target_swap = target.clone();
    let hooks = CommitHooks {
        after_linkat_before_rename: Some(Box::new(move || {
            fs::remove_file(&target_swap).unwrap();
            fs::create_dir(&target_swap).unwrap();
        })),
        ..CommitHooks::default()
    };

    let err = match temp.commit_with_hooks("target.txt", &|| false, &CommitGate::new(), hooks) {
        Err(CommitError::Io(err)) => err,
        other => panic!("expected CommitError::Io on EISDIR renameat, got {other:?}"),
    };
    assert_eq!(err.kind(), ErrorKind::IsADirectory, "{err:?}");
    assert_eq!(
        dir_entries(&dir),
        vec!["target.txt"],
        "materialized .gh-cp-* temp entry must be unlinked immediately when renameat fails"
    );
}

#[test]
fn named_fallback_eexist_collision_with_concurrent_cancel_never_deletes_sentinel() {
    let scratch = Scratch::new();
    let dir = scratch.path("fallback-eexist");
    fs::create_dir_all(&dir).unwrap();
    let sentinel_name = ".gh-cp-sentinel.tmp";
    let sentinel = dir.join(sentinel_name);
    fs::write(&sentinel, b"do-not-delete").unwrap();

    // (a) Direct `create_temp_in_dir` + concurrent `StagedFileCleanup::cleanup()` racing across
    //     forced `EEXIST`: sentinel must stay 100% intact.
    {
        let anchored = AnchoredDir::open(&dir).unwrap();
        let cleanup = StagedFileCleanup::new();
        let gate = CommitGate::new();
        let cleanup_cancel = cleanup.clone();
        let gate_cancel = gate.clone();

        let hooks = StageHooks {
            force_named: true,
            next_candidate: Some(Box::new(move |attempt| {
                if attempt == 0 { sentinel_name.into() } else { ".gh-cp-never-created.tmp".into() }
            })),
            after_named_openat2_exist: Some(Box::new(move || {
                // Trigger concurrent cancel & synchronous cleanup immediately after EEXIST.
                assert!(gate_cancel.try_cancel());
                assert_eq!(cleanup_cancel.cleanup(), Ok(()));
            })),
            ..StageHooks::default()
        };

        let err = match create_temp_in_dir(anchored.fd(), Some(cleanup), Some(&gate), hooks) {
            Err(err) => err,
            Ok(_) => panic!("expected Cancelled error after concurrent cancel on EEXIST"),
        };
        assert_eq!(err.kind(), ErrorKind::Interrupted);
        assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-delete");
        assert_eq!(dir_entries(&dir), vec![sentinel_name]);
    }

    // (b) End-to-end `run_cp_get_to_sink` where attempt 0 hits `EEXIST` on the sentinel while a
    //     concurrent thread fires cancel right inside `before_named_openat2` (waiting on the
    //     mutex) AND right on `EEXIST`: sentinel stays 100% intact!
    {
        let (broker, guest, _port) = broker_and_guest(32);
        guest.add_file("/guest/collide.bin", vec![b'C'; 32 * 1024]);
        let options = fast_cp();
        let cancel = options.cancel.clone();
        let (hit_exist_tx, hit_exist_rx) = channel();
        let (cancel_done_tx, cancel_done_rx) = channel();

        let anchored = AnchoredDir::open(&dir).unwrap();
        let sink = AnchoredFileSink::new(anchored, "out.bin".into()).with_stage_hooks(StageHooks {
            force_named: true,
            next_candidate: Some(Box::new(move |attempt| {
                if attempt == 0 { sentinel_name.into() } else { ".gh-cp-second.tmp".into() }
            })),
            after_named_openat2_exist: Some(Box::new(move || {
                let _ = hit_exist_tx.send(());
                let _ = cancel_done_rx.recv_timeout(Duration::from_secs(3));
            })),
            ..StageHooks::default()
        });
        let cleanup = sink.staged_cleanup().unwrap();

        let trigger = thread::spawn(move || {
            hit_exist_rx.recv_timeout(Duration::from_secs(3)).expect("worker hit EEXIST");
            cancel.store(true, Ordering::Release);
            assert_eq!(cleanup.cleanup(), Ok(()));
            let _ = cancel_done_tx.send(());
        });

        let (res, _) = run_cp_get_to_sink(&*broker, "/guest/collide.bin", sink, &options);
        trigger.join().unwrap();

        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        assert_eq!(
            fs::read(&sentinel).unwrap(),
            b"do-not-delete",
            "concurrent cancel on EEXIST must NEVER unlink the colliding sentinel file"
        );
        assert_eq!(dir_entries(&dir), vec![sentinel_name]);
    }

    // (c) Without cancel, forced `EEXIST` on named fallback retries attempt 1 cleanly and commits
    //     while leaving the sentinel 100% untouched.
    {
        let (broker, guest, _port) = broker_and_guest(32);
        guest.add_file("/guest/ok.bin", b"named-fallback-ok".to_vec());
        let anchored = AnchoredDir::open(&dir).unwrap();
        let sink = AnchoredFileSink::new(anchored, "ok.bin".into()).with_stage_hooks(StageHooks {
            force_named: true,
            next_candidate: Some(Box::new(move |attempt| {
                if attempt == 0 { sentinel_name.into() } else { ".gh-cp-retry-ok.tmp".into() }
            })),
            ..StageHooks::default()
        });

        let (res, _) = run_cp_get_to_sink(&*broker, "/guest/ok.bin", sink, &fast_cp());
        assert_eq!(res.error, None, "{res:?}");
        assert_eq!(fs::read(dir.join("ok.bin")).unwrap(), b"named-fallback-ok");
        assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-delete");
        assert_eq!(dir_entries(&dir), vec![sentinel_name, "ok.bin"]);
    }
}

/// Subprocess worker for isolated `O_TMPFILE` `0555` / paused-exit-130 and named-fallback
/// late-creation race tests (including unprivileged `0555` enforcement when invoked as root).
#[test]
#[ignore = "a part of another test"]
fn cp_stage_subprocess_helper() {
    let Ok(mode) = std::env::var(STAGE_MODE_ENV) else {
        return;
    };
    let dir = PathBuf::from(std::env::var(STAGE_DIR_ENV).expect("stage dir env"));
    fs::create_dir_all(&dir).unwrap();

    match mode.as_str() {
        "otmpfile-ro-cancel" => {
            let _restore = RestoreDirMode(dir.clone());
            let existing = dir.join("keep.txt");
            fs::write(&existing, b"keep-original").unwrap();
            let chunk = vec![b'T'; 64 * 1024];

            // (a) 128 KiB written to O_TMPFILE, chmod 0555, cancel -> exit 130, ZERO leftovers!
            {
                let options = fast_cp();
                let cancel = options.cancel.clone();
                let (reached_tx, reached_rx) = channel();
                let (near, far) = stream_pair();
                let connector = OneStream::new(near);
                let anchored = AnchoredDir::open(&dir).unwrap();
                let sink = InspectingSink {
                    inner: AnchoredFileSink::new(anchored, "keep.txt".into()),
                    target_bytes: 128 * 1024,
                    written: 0,
                    reached: Some(reached_tx),
                    release_after_write: None,
                    commit_entered: None,
                    release_in_commit: None,
                };
                let dir_far = dir.clone();
                let chunk_far = chunk.clone();
                let far_handle = thread::spawn(move || {
                    let mut far = FarEnd::of(far);
                    far.answer_hello();
                    let _ = far.wait_for(FrameType::Open);
                    far.stream.write_all(&encode_frame(FrameType::Data, 1, &chunk_far).unwrap()).unwrap();
                    far.stream.write_all(&encode_frame(FrameType::Data, 1, &chunk_far).unwrap()).unwrap();
                    far.stream.flush().unwrap();
                    let unnamed = reached_rx.recv_timeout(Duration::from_secs(3)).expect("128 KiB written");
                    assert!(unnamed, "must use unnamed O_TMPFILE");
                    assert_eq!(dir_entries(&dir_far), vec!["keep.txt"]);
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

                let (res, _) = run_cp_get_to_sink(&connector, "/guest/ro-otmp.bin", sink, &options);
                far_handle.join().unwrap();
                assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
                assert_eq!(res.error.unwrap().cli_exit_code(), 130);
                assert_eq!(dir_entries(&dir), vec!["keep.txt"], "O_TMPFILE must leave ZERO files on 0555");
                assert_eq!(fs::read(&existing).unwrap(), b"keep-original");
                let msg = res.message.as_deref().unwrap_or("");
                assert!(
                    !msg.contains("could not be removed"),
                    "no leftover warning should fire when O_TMPFILE left zero files: {res:?}"
                );
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            }

            // (b) `after_linkat_before_rename` chmods dir `0555` -> renameat AND unlinkat fail
            //     with EACCES -> returned CommitError::Io records the unlinkat failure explicitly!
            {
                let anchored = AnchoredDir::open(&dir).unwrap();
                let mut temp = anchored.create_temp().unwrap();
                assert!(temp.is_unnamed());
                temp.write_all(b"ro-after-linkat").unwrap();
                let dir_hook = dir.clone();
                let hooks = CommitHooks {
                    after_linkat_before_rename: Some(Box::new(move || {
                        fs::set_permissions(&dir_hook, fs::Permissions::from_mode(0o555)).unwrap();
                    })),
                    ..CommitHooks::default()
                };
                let err = match temp.commit_with_hooks("keep.txt", &|| false, &CommitGate::new(), hooks) {
                    Err(CommitError::Io(err)) => err,
                    other => panic!("expected CommitError::Io on 0555 renameat, got {other:?}"),
                };
                let text = err.to_string();
                assert!(
                    text.contains(".gh-cp-")
                        && text.contains("could not be removed")
                        && text.contains("may still be there"),
                    "renameat failure must include unlinkat cleanup failure: {text:?}"
                );
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
                for name in dir_entries(&dir) {
                    if name.starts_with(".gh-cp-") {
                        fs::remove_file(dir.join(name)).unwrap();
                    }
                }
            }
        }
        "otmpfile-paused-write-exit130" | "otmpfile-paused-commit-exit130" => {
            let _restore = RestoreDirMode(dir.clone());
            let existing = dir.join("keep.txt");
            fs::write(&existing, b"keep-original").unwrap();
            let (broker, guest, _port) = broker_and_guest(32);
            guest.add_file("/guest/otmp-pause.bin", vec![b'P'; 128 * 1024]);

            let options = fast_cp();
            let cancel = options.cancel.clone();
            let (reached_tx, reached_rx) = channel();
            let never_release = Arc::new((Mutex::new(false), Condvar::new()));
            let pause_commit = mode == "otmpfile-paused-commit-exit130";
            let (commit_tx, commit_rx) = channel();
            let anchored = AnchoredDir::open(&dir).unwrap();
            let sink = InspectingSink {
                inner: AnchoredFileSink::new(anchored, "keep.txt".into()),
                target_bytes: 128 * 1024,
                written: 0,
                reached: Some(reached_tx),
                release_after_write: (!pause_commit).then_some(never_release.clone()),
                commit_entered: pause_commit.then_some(commit_tx),
                release_in_commit: pause_commit.then_some(never_release),
            };

            let dir_trigger = dir.clone();
            let trigger = thread::spawn(move || {
                let unnamed = reached_rx.recv_timeout(Duration::from_secs(3)).expect("128 KiB written");
                assert!(unnamed, "must use unnamed O_TMPFILE");
                if pause_commit {
                    commit_rx.recv_timeout(Duration::from_secs(3)).expect("entered commit");
                }
                assert_eq!(dir_entries(&dir_trigger), vec!["keep.txt"]);
                fs::set_permissions(&dir_trigger, fs::Permissions::from_mode(0o555)).unwrap();
                cancel.store(true, Ordering::Release);
            });

            let (res, _) = run_cp_get_to_sink(&*broker, "/guest/otmp-pause.bin", sink, &options);
            trigger.join().unwrap();
            assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
            let code = res.error.unwrap().cli_exit_code();
            assert_eq!(code, 130);
            std::process::exit(i32::from(code));
        }
        "named-late-create-clean" | "named-late-create-before" => {
            let existing = dir.join("keep.txt");
            fs::write(&existing, b"keep-original").unwrap();
            let (broker, guest, _port) = broker_and_guest(32);
            guest.add_file("/guest/late.bin", vec![b'L'; 16 * 1024]);

            let options = fast_cp();
            let cancel = options.cancel.clone();
            let (entered_tx, entered_rx) = channel();
            let release = Arc::new((Mutex::new(false), Condvar::new()));
            let hook_release = release.clone();
            let hook: Box<dyn FnOnce() + Send> = Box::new(move || {
                let _ = entered_tx.send(());
                let (lock, cond) = &*hook_release;
                let _guard = cond.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
            });
            let stage_hooks = if mode == "named-late-create-before" {
                StageHooks { force_named: true, before_named_openat2: Some(hook), ..StageHooks::default() }
            } else {
                StageHooks {
                    force_named: true,
                    after_named_openat2_locked: Some(hook),
                    ..StageHooks::default()
                }
            };

            let anchored = AnchoredDir::open(&dir).unwrap();
            let sink = AnchoredFileSink::new(anchored, "keep.txt".into()).with_stage_hooks(stage_hooks);
            let dir_check = dir.clone();
            let expect_file_mid_lock = mode == "named-late-create-clean";

            let trigger = thread::spawn(move || {
                entered_rx.recv_timeout(Duration::from_secs(3)).expect("worker entered locked hook");
                if expect_file_mid_lock {
                    let entries = dir_entries(&dir_check);
                    assert_eq!(entries.len(), 2, "openat2 just created empty file: {entries:?}");
                    assert!(entries.iter().any(|n| n.starts_with(".gh-cp-")));
                } else {
                    assert_eq!(dir_entries(&dir_check), vec!["keep.txt"]);
                }
                // Fire cancel while worker STILL holds the cleanup mutex; let cleanup() enter its
                // bounded wait, then release worker well within 100 ms so it sees cancel_requested
                // and unlinks its newly-created file synchronously before releasing the mutex!
                cancel.store(true, Ordering::Release);
                thread::sleep(Duration::from_millis(20));
                *release.0.lock().unwrap() = true;
                release.1.notify_all();
            });

            let (res, _) = run_cp_get_to_sink(&*broker, "/guest/late.bin", sink, &options);
            trigger.join().unwrap();
            assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
            let msg = res.message.as_deref().unwrap_or("");
            assert!(
                !msg.contains("may still be there"),
                "in-flight openat2 that cleaned up within wait must not emit bogus warning: {res:?}"
            );
            let code = res.error.unwrap().cli_exit_code();
            assert_eq!(code, 130);
            std::process::exit(i32::from(code));
        }
        "named-late-create-stalled" => {
            let existing = dir.join("keep.txt");
            fs::write(&existing, b"keep-original").unwrap();
            let (broker, guest, _port) = broker_and_guest(32);
            guest.add_file("/guest/stalled-open.bin", vec![b'S'; 16 * 1024]);

            let options = fast_cp();
            let cancel = options.cancel.clone();
            let (entered_tx, entered_rx) = channel();
            let never_release = Arc::new((Mutex::new(false), Condvar::new()));
            let anchored = AnchoredDir::open(&dir).unwrap();
            let sink = AnchoredFileSink::new(anchored, "keep.txt".into()).with_stage_hooks(StageHooks {
                force_named: true,
                after_named_openat2_locked: Some(Box::new(move || {
                    let _ = entered_tx.send(());
                    let (lock, cond) = &*never_release;
                    let _guard = cond.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
                })),
                ..StageHooks::default()
            });

            let trigger = thread::spawn(move || {
                entered_rx.recv_timeout(Duration::from_secs(3)).expect("worker stalled inside mutex");
                cancel.store(true, Ordering::Release);
            });

            let (res, _) = run_cp_get_to_sink(&*broker, "/guest/stalled-open.bin", sink, &options);
            trigger.join().unwrap();
            assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
            let msg = res.message.as_deref().unwrap_or("");
            assert!(
                msg.contains(STAGING_CREATION_IN_PROGRESS_WARNING),
                "stalled named openat2 must emit explicit in-progress warning: {res:?}"
            );
            let code = res.error.unwrap().cli_exit_code();
            assert_eq!(code, 130);
            std::process::exit(i32::from(code));
        }
        other => panic!("unknown cp_stage_subprocess_helper mode: {other}"),
    }
}

fn run_stage_subprocess(mode: &str, dir: &Path, drop_privs: bool) -> (std::process::Output, Duration) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--ignored",
        "--exact",
        "guest_exec::copy_stage_tests::cp_stage_subprocess_helper",
        "--nocapture",
    ])
    .env(STAGE_MODE_ENV, mode)
    .env(STAGE_DIR_ENV, dir)
    .stdin(Stdio::null());
    if drop_privs && rustix::process::geteuid().is_root() {
        cmd.uid(65534).gid(65534);
    }
    let started = Instant::now();
    let output = cmd.output().unwrap();
    (output, started.elapsed())
}

#[test]
fn o_tmpfile_readonly_0555_cancel_and_paused_exit130_leave_zero_staging_files() {
    // 1. 128 KiB + chmod 0555 + cancel AND renameat+unlinkat EACCES error reporting.
    {
        let scratch = Scratch::new();
        fs::set_permissions(scratch.root(), fs::Permissions::from_mode(0o777)).unwrap();
        let dir = scratch.path("otmp-ro");
        let (output, elapsed) = run_stage_subprocess("otmpfile-ro-cancel", &dir, true);
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        assert!(
            output.status.success(),
            "otmpfile-ro-cancel failed: {:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(elapsed < Duration::from_secs(3), "stalled: {elapsed:?}");
        assert_eq!(dir_entries(&dir), vec!["keep.txt"]);
    }

    // 2. Subprocess exiting 130 while paused during write or commit on a 0555 dir -> ZERO files!
    for mode in ["otmpfile-paused-write-exit130", "otmpfile-paused-commit-exit130"] {
        let scratch = Scratch::new();
        fs::set_permissions(scratch.root(), fs::Permissions::from_mode(0o777)).unwrap();
        let dir = scratch.path(mode);
        let (output, elapsed) = run_stage_subprocess(mode, &dir, true);
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        assert_eq!(
            output.status.code(),
            Some(130),
            "mode={mode} expected exit 130, got {:?}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(elapsed < Duration::from_secs(3), "mode={mode} stalled: {elapsed:?}");
        assert_eq!(fs::read(dir.join("keep.txt")).unwrap(), b"keep-original");
        assert_eq!(
            dir_entries(&dir),
            vec!["keep.txt"],
            "mode={mode} must leave ZERO staging files on 0555 dir after exit 130"
        );
    }
}

#[test]
fn named_fallback_late_creation_race_leaves_zero_files_or_warns_explicitly_on_stall() {
    // (a) Cancel while openat2 is about to run OR just ran and releases within 100 ms:
    //     exit 130 with ZERO empty staging files left behind!
    for mode in ["named-late-create-before", "named-late-create-clean"] {
        let scratch = Scratch::new();
        let dir = scratch.path(mode);
        let (output, elapsed) = run_stage_subprocess(mode, &dir, false);
        assert_eq!(
            output.status.code(),
            Some(130),
            "mode={mode} expected exit 130, got {:?}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(elapsed < Duration::from_secs(3), "mode={mode} stalled: {elapsed:?}");
        assert_eq!(fs::read(dir.join("keep.txt")).unwrap(), b"keep-original");
        assert_eq!(
            dir_entries(&dir),
            vec!["keep.txt"],
            "mode={mode} left an empty staging file behind after exit 130"
        );
    }

    // (b) Truly stalled openat2 holding mutex past 100 ms: returns promptly (exit 130) WITH the
    //     explicit `.gh-cp-` creation-in-progress warning (never silent)!
    {
        let scratch = Scratch::new();
        let dir = scratch.path("named-late-create-stalled");
        let (output, elapsed) = run_stage_subprocess("named-late-create-stalled", &dir, false);
        assert_eq!(
            output.status.code(),
            Some(130),
            "stalled mode expected exit 130, got {:?}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(elapsed < Duration::from_secs(3), "stalled mode hung: {elapsed:?}");
        assert_eq!(fs::read(dir.join("keep.txt")).unwrap(), b"keep-original");
    }
}
