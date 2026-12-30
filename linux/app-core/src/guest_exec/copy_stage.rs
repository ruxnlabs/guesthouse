//! Atomic Linux file staging for single-file guest `cp`.
//!
//! ## Primary path — Unnamed `O_TMPFILE` staging
//! - Creates an unnamed inode directly inside the anchored destination directory via
//!   `openat2(&*dir, ".", O_TMPFILE | O_WRONLY | O_CLOEXEC, 0o600, RESOLVE_BENEATH |
//!   RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS)`.
//! - While streaming bytes and running `sync_all()`, ZERO directory entry exists on disk.
//!   Cancellation, crashes, or a directory becoming read-only (`0555`) leave zero staging files
//!   and cannot collide on `EEXIST`.
//! - Only after `sync_all()`, final destination verification, and crossing [`CommitGate`]
//!   (`OPEN -> COMMITTING`) is the unnamed inode materialized via
//!   `linkat(CWD, "/proc/self/fd/<fd>", &*dir, ".gh-cp-<hex>.tmp", AT_SYMLINK_FOLLOW)` (retrying
//!   on `EEXIST` without touching existing entries) and immediately published with `renameat`.
//!
//! ## Fallback path — Synchronized exclusive-ownership named staging
//! - Used transparently when `O_TMPFILE` is unsupported (`EOPNOTSUPP`, `EISDIR`, `EINVAL`,
//!   `ENOENT`) or `/proc/self/fd` is unavailable.
//! - NEVER pre-registers unowned names. Every `openat2(O_CREAT | O_EXCL | O_NOFOLLOW)` runs while
//!   holding [`StagedFileCleanup`]'s mutex: `EEXIST` leaves `staged` as `None` (making it
//!   impossible for cancellation to unlink a pre-existing colliding file), and a successful create
//!   re-checks `cancel_requested` / `CommitGate` before releasing the mutex and immediately unlinks
//!   if cancellation won.

use crate::guest_exec::copy_dir_fs::remove_confined_dir_tree;
use crate::guest_exec::copy_fs::{AnchoredDir, CpSink, RESOLVE_CONFINED, check_target_entry, walk};
use crate::random::random_hex;
use rustix::fs::{AtFlags, CWD, Mode, OFlags, linkat, openat2, renameat, statat, unlinkat};
use rustix::io::Errno;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

const GATE_OPEN: u8 = 0;
const GATE_COMMITTING: u8 = 1;
const GATE_CANCELLED: u8 = 2;

const TEMP_FILE_MODE: Mode = Mode::from_raw_mode(0o600);
const TEMP_CREATE_ATTEMPTS: usize = 16;
/// Bounded wait when cancellation contends with an in-flight named `openat2`.
const CLEANUP_LOCK_WAIT: Duration = Duration::from_millis(100);
const CLEANUP_LOCK_POLL: Duration = Duration::from_millis(1);

pub(crate) const STAGING_CREATION_IN_PROGRESS_WARNING: &str = "Staging file creation was still in progress when cancelled; an unfinished staging file (whose name starts with .gh-cp-) may still be there.";

#[cfg(test)]
static FORCE_NAMED_STAGING: AtomicBool = AtomicBool::new(false);

/// Forces the named staging fallback for `run_cp_get` calls in isolated test subprocesses.
#[cfg(test)]
pub(crate) fn set_force_named_staging(force: bool) {
    FORCE_NAMED_STAGING.store(force, Ordering::Release);
}

/// Failure modes for [`TempFile::commit`] and [`CpSink::commit`].
#[derive(Debug)]
pub(crate) enum CommitError {
    /// Cancellation triggered before the commit point of no return; destination is untouched.
    Cancelled,
    Io(io::Error),
}

/// Atomic point-of-no-return gate synchronizing final commit with host cancellation.
///
/// Only one side can win the transition out of `OPEN`:
/// - Worker wins `OPEN -> COMMITTING` via [`claim_commit`](Self::claim_commit) right before
///   materializing/renaming; once claimed, cancellation waits for the truthful commit outcome.
/// - Caller wins `OPEN -> CANCELLED` via [`try_cancel`](Self::try_cancel); once cancelled, the
///   worker cannot publish the file and the caller may unlink any named staged file immediately.
#[derive(Clone, Debug)]
pub(crate) struct CommitGate {
    state: Arc<AtomicU8>,
    #[cfg(test)]
    on_wait_after_claim: Arc<Mutex<Option<mpsc::Sender<()>>>>,
}

impl Default for CommitGate {
    fn default() -> Self {
        Self::new()
    }
}

impl CommitGate {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(GATE_OPEN)),
            #[cfg(test)]
            on_wait_after_claim: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_on_wait_after_claim(&self, tx: mpsc::Sender<()>) {
        *self.on_wait_after_claim.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
    }

    #[cfg(test)]
    pub(crate) fn notify_wait_after_claim(&self) {
        if let Some(tx) = self.on_wait_after_claim.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = tx.send(());
        }
    }

    /// Atomically transitions `OPEN -> COMMITTING`. Returns `true` iff the worker won the gate.
    pub(crate) fn claim_commit(&self) -> bool {
        self.state.compare_exchange(GATE_OPEN, GATE_COMMITTING, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    /// Atomically transitions `OPEN -> CANCELLED`. Returns `true` iff cancellation won (or was
    /// already cancelled); returns `false` if the worker already entered `COMMITTING`.
    pub(crate) fn try_cancel(&self) -> bool {
        match self.state.compare_exchange(GATE_OPEN, GATE_CANCELLED, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) | Err(GATE_CANCELLED) => true,
            Err(_) => false,
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == GATE_CANCELLED
    }
}

#[derive(Default)]
struct StagedCleanupState {
    cancelled: bool,
    staged: Option<(Arc<OwnedFd>, String, bool)>,
    cleanup_error: Option<String>,
}

struct StagedCleanupInner {
    cancel_requested: AtomicBool,
    state: Mutex<StagedCleanupState>,
}

fn format_cleanup_error(temp_name: &str, errno: Errno) -> String {
    let err = io::Error::from(errno);
    format!("Unfinished staging file {temp_name} could not be removed ({err}) and may still be there.")
}

/// Shared handle coordinating cancellation cleanup of a fallback named staging file even while
/// the sink worker is blocked inside `openat2()`, `write()`, or `sync_all()`.
///
/// Ownership invariant: `staged` is populated ONLY after `openat2(O_CREAT | O_EXCL)` succeeds while
/// holding `state`'s mutex, so cancellation can never unlink a pre-existing colliding file and
/// never clears an unowned name before creation completes.
#[derive(Clone)]
pub(crate) struct StagedFileCleanup {
    inner: Arc<StagedCleanupInner>,
}

impl Default for StagedFileCleanup {
    fn default() -> Self {
        Self::new()
    }
}

impl StagedFileCleanup {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(StagedCleanupInner {
                cancel_requested: AtomicBool::new(false),
                state: Mutex::new(StagedCleanupState::default()),
            }),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.inner.cancel_requested.load(Ordering::Acquire)
    }

    fn lock_state(&self) -> MutexGuard<'_, StagedCleanupState> {
        self.inner.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_state_bounded(&self, timeout: Duration) -> Option<MutexGuard<'_, StagedCleanupState>> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.inner.state.try_lock() {
                Ok(guard) => return Some(guard),
                Err(TryLockError::Poisoned(err)) => return Some(err.into_inner()),
                Err(TryLockError::WouldBlock) => {
                    let remaining =
                        deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
                    thread::sleep(remaining.min(CLEANUP_LOCK_POLL));
                }
            }
        }
    }

    /// Clears the registered entry once the worker crosses into `COMMITTING`.
    pub(crate) fn disarm(&self) {
        self.lock_state().staged = None;
    }

    fn record_unlink_failure(&self, temp_name: &str, errno: Errno) {
        let msg = format_cleanup_error(temp_name, errno);
        self.lock_state().cleanup_error.get_or_insert(msg);
    }

    pub(crate) fn last_error(&self) -> Option<String> {
        match self.inner.state.try_lock() {
            Ok(guard) => guard.cleanup_error.clone(),
            Err(TryLockError::Poisoned(err)) => err.into_inner().cleanup_error.clone(),
            Err(TryLockError::WouldBlock) => Some(STAGING_CREATION_IN_PROGRESS_WARNING.to_owned()),
        }
    }

    pub(crate) fn record_dir_cleanup_error(&self, temp_name: &str, err: &io::Error) {
        let msg = format!(
            "Unfinished staging directory {temp_name} could not be removed ({err}) and may still be there."
        );
        self.lock_state().cleanup_error.get_or_insert(msg);
    }

    /// Creates a staged directory inside `dir` while holding the cleanup mutex so ownership is
    /// recorded atomically and cancellation cannot collide with pre-existing entries.
    pub(crate) fn create_owned_dir<F>(
        &self,
        dir: &Arc<OwnedFd>,
        gate: Option<&CommitGate>,
        mut try_create: F,
    ) -> io::Result<String>
    where
        F: FnMut(&str) -> Result<(), Errno>,
    {
        for _ in 0..TEMP_CREATE_ATTEMPTS {
            let temp_name = next_temp_name();
            let mut guard = self.lock_state();
            if is_cancelled_locked(Some(self), Some(&guard), gate) {
                return Err(cancelled_io_error());
            }
            match try_create(&temp_name) {
                Ok(()) => {
                    if is_cancelled_locked(Some(self), Some(&guard), gate) {
                        guard.cancelled = true;
                        if let Err(err) = remove_confined_dir_tree(dir, &temp_name) {
                            guard.staged = Some((dir.clone(), temp_name.clone(), true));
                            guard.cleanup_error = Some(format!(
                                "Unfinished staging directory {temp_name} could not be removed ({err}) and may still be there."
                            ));
                        }
                        drop(guard);
                        return Err(cancelled_io_error());
                    }
                    guard.staged = Some((dir.clone(), temp_name.clone(), true));
                    return Ok(temp_name);
                }
                Err(Errno::EXIST) => {
                    let cancelled = is_cancelled_locked(Some(self), Some(&guard), gate);
                    drop(guard);
                    if cancelled || is_cancelled_now(Some(self), gate) {
                        return Err(cancelled_io_error());
                    }
                }
                Err(errno) => {
                    drop(guard);
                    return Err(io::Error::from(errno));
                }
            }
        }
        Err(io::Error::new(ErrorKind::AlreadyExists, "could not create a unique staging directory"))
    }

    fn unlink_locked(guard: &mut StagedCleanupState) -> Result<(), String> {
        let Some((dir, temp_name, is_dir)) = guard.staged.clone() else {
            return guard.cleanup_error.clone().map_or(Ok(()), Err);
        };
        if is_dir {
            match remove_confined_dir_tree(&dir, &temp_name) {
                Ok(()) => {
                    guard.staged = None;
                    guard.cleanup_error = None;
                    Ok(())
                }
                Err(err) => {
                    let msg = format!(
                        "Unfinished staging directory {temp_name} could not be removed ({err}) and may still be there."
                    );
                    guard.cleanup_error = Some(msg.clone());
                    Err(msg)
                }
            }
        } else {
            match unlinkat(&*dir, &temp_name, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {
                    guard.staged = None;
                    guard.cleanup_error = None;
                    Ok(())
                }
                Err(errno) => {
                    let msg = format_cleanup_error(&temp_name, errno);
                    guard.cleanup_error = Some(msg.clone());
                    Err(msg)
                }
            }
        }
    }

    /// Unlinks the staged file if still registered without marking the handle cancelled.
    pub(crate) fn unlink_if_registered(&self) -> Result<(), String> {
        let mut guard = self.lock_state();
        Self::unlink_locked(&mut guard)
    }

    /// Marks cancellation requested and synchronously unlinks any registered staging file.
    /// If a fallback named `openat2` still holds the mutex beyond [`CLEANUP_LOCK_WAIT`], returns
    /// an explicit warning rather than hanging forever or silently exiting.
    pub(crate) fn cleanup(&self) -> Result<(), String> {
        self.inner.cancel_requested.store(true, Ordering::Release);
        let Some(mut guard) = self.lock_state_bounded(CLEANUP_LOCK_WAIT) else {
            return Err(STAGING_CREATION_IN_PROGRESS_WARNING.to_owned());
        };
        guard.cancelled = true;
        Self::unlink_locked(&mut guard)
    }
}

#[cfg(test)]
pub(crate) type CommitHook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
pub(crate) type CandidateGenerator = Box<dyn FnMut(usize) -> String + Send>;

#[cfg(test)]
#[derive(Default)]
pub(crate) struct CommitHooks {
    /// Runs immediately before the final `is_cancelled()` re-check and `gate.claim_commit()`.
    pub(crate) before_claim: Option<CommitHook>,
    /// Runs immediately after `gate.claim_commit()` succeeds and before `linkat` / `renameat`.
    pub(crate) after_claim_before_rename: Option<CommitHook>,
    /// Runs on the unnamed `O_TMPFILE` path right after `linkat` succeeds and before `renameat`.
    pub(crate) after_linkat_before_rename: Option<CommitHook>,
    /// Overrides candidate temp names generated during unnamed `O_TMPFILE` `linkat` materialization.
    pub(crate) next_candidate: Option<CandidateGenerator>,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct StageHooks {
    /// Forces the named fallback path for this sink/call without affecting parallel tests.
    pub(crate) force_named: bool,
    /// Overrides candidate temp names generated during named `openat2(O_CREAT | O_EXCL)`.
    pub(crate) next_candidate: Option<CandidateGenerator>,
    /// Runs inside the cleanup mutex immediately before the first named `openat2` attempt.
    pub(crate) before_named_openat2: Option<CommitHook>,
    /// Runs inside the cleanup mutex immediately after named `openat2` succeeds, before checking
    /// cancellation or registering `staged`.
    pub(crate) after_named_openat2_locked: Option<CommitHook>,
    /// Runs immediately after a named `openat2` attempt fails with `EEXIST` and releases the mutex.
    pub(crate) after_named_openat2_exist: Option<CommitHook>,
    /// Runs after staging creation succeeds and any cleanup mutex is released, before writing.
    pub(crate) after_temp_created: Option<CommitHook>,
}

fn next_temp_name() -> String {
    format!(".gh-cp-{}.tmp", random_hex::<8>())
}

fn next_candidate_name(attempt: usize, #[cfg(test)] generator: Option<&mut CandidateGenerator>) -> String {
    #[cfg(test)]
    if let Some(make_name) = generator {
        return make_name(attempt);
    }
    let _ = attempt;
    next_temp_name()
}

fn proc_self_fd_path(fd: &impl AsRawFd) -> String {
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

fn cancelled_io_error() -> io::Error {
    io::Error::new(ErrorKind::Interrupted, "Cancelled")
}

fn is_cancelled_now(cleanup: Option<&StagedFileCleanup>, gate: Option<&CommitGate>) -> bool {
    cleanup.is_some_and(StagedFileCleanup::is_cancelled) || gate.is_some_and(CommitGate::is_cancelled)
}

fn is_cancelled_locked(
    cleanup: Option<&StagedFileCleanup>,
    state: Option<&StagedCleanupState>,
    gate: Option<&CommitGate>,
) -> bool {
    state.is_some_and(|s| s.cancelled) || is_cancelled_now(cleanup, gate)
}

/// Creates a staged temporary file inside `dir`, preferring an unnamed Linux `O_TMPFILE` inode
/// and transparently falling back to synchronized exclusive-ownership named staging when
/// `O_TMPFILE` or `/proc/self/fd` is unavailable.
pub(crate) fn create_temp_in_dir(
    dir: &Arc<OwnedFd>,
    cleanup: Option<StagedFileCleanup>,
    gate: Option<&CommitGate>,
    #[cfg(test)] mut hooks: StageHooks,
) -> io::Result<TempFile> {
    if is_cancelled_now(cleanup.as_ref(), gate) {
        return Err(cancelled_io_error());
    }
    #[cfg(test)]
    let force_named = hooks.force_named || FORCE_NAMED_STAGING.load(Ordering::Acquire);
    #[cfg(not(test))]
    let force_named = false;

    if !force_named {
        match try_create_unnamed_temp(dir, cleanup.as_ref(), gate) {
            Ok(Some(temp)) => {
                #[cfg(test)]
                if let Some(hook) = hooks.after_temp_created.take() {
                    hook();
                }
                if is_cancelled_now(temp.cleanup.as_ref(), gate) {
                    return Err(cancelled_io_error());
                }
                return Ok(temp);
            }
            Ok(None) => {}
            Err(error) => return Err(error),
        }
    }

    let temp = create_named_temp_in_dir(
        dir,
        cleanup,
        gate,
        #[cfg(test)]
        &mut hooks,
    )?;
    #[cfg(test)]
    if let Some(hook) = hooks.after_temp_created.take() {
        hook();
    }
    if is_cancelled_now(temp.cleanup.as_ref(), gate) {
        return Err(cancelled_io_error());
    }
    Ok(temp)
}

fn try_create_unnamed_temp(
    dir: &Arc<OwnedFd>,
    cleanup: Option<&StagedFileCleanup>,
    gate: Option<&CommitGate>,
) -> io::Result<Option<TempFile>> {
    // Do NOT pass `O_EXCL`: unnamed inodes need `linkat` at commit time to materialize a name.
    let flags = OFlags::TMPFILE | OFlags::WRONLY | OFlags::CLOEXEC;
    let fd = match walk(|| openat2(&**dir, ".", flags, TEMP_FILE_MODE, RESOLVE_CONFINED)) {
        Ok(fd) => fd,
        Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::INVAL | Errno::NOENT) => return Ok(None),
        Err(errno) => return Err(io::Error::from(errno)),
    };
    if is_cancelled_now(cleanup, gate) {
        drop(fd);
        return Err(cancelled_io_error());
    }
    let proc_path = proc_self_fd_path(&fd);
    match statat(CWD, &proc_path, AtFlags::empty()) {
        Ok(_) => {}
        Err(Errno::NOENT | Errno::ACCESS | Errno::PERM | Errno::NOTDIR) => {
            drop(fd);
            return Ok(None);
        }
        Err(errno) => return Err(io::Error::from(errno)),
    }
    Ok(Some(TempFile {
        dir: dir.clone(),
        file: File::from(fd),
        kind: TempFileKind::Unnamed,
        cleanup: cleanup.cloned(),
        committed: false,
    }))
}

fn create_named_temp_in_dir(
    dir: &Arc<OwnedFd>,
    cleanup: Option<StagedFileCleanup>,
    gate: Option<&CommitGate>,
    #[cfg(test)] hooks: &mut StageHooks,
) -> io::Result<TempFile> {
    let flags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NOCTTY;
    for attempt in 0..TEMP_CREATE_ATTEMPTS {
        let temp_name = next_candidate_name(
            attempt,
            #[cfg(test)]
            hooks.next_candidate.as_mut(),
        );
        let mut guard = cleanup.as_ref().map(StagedFileCleanup::lock_state);
        if is_cancelled_locked(cleanup.as_ref(), guard.as_deref(), gate) {
            return Err(cancelled_io_error());
        }
        #[cfg(test)]
        if let Some(hook) = hooks.before_named_openat2.take() {
            hook();
            if is_cancelled_locked(cleanup.as_ref(), guard.as_deref(), gate) {
                return Err(cancelled_io_error());
            }
        }
        match walk(|| openat2(&**dir, &temp_name, flags, TEMP_FILE_MODE, RESOLVE_CONFINED)) {
            Ok(fd) => {
                #[cfg(test)]
                if let Some(hook) = hooks.after_named_openat2_locked.take() {
                    hook();
                }
                if is_cancelled_locked(cleanup.as_ref(), guard.as_deref(), gate) {
                    if let Some(state) = guard.as_deref_mut() {
                        state.cancelled = true;
                    }
                    match unlinkat(&**dir, &temp_name, AtFlags::empty()) {
                        Ok(()) | Err(Errno::NOENT) => {}
                        Err(errno) => {
                            if let Some(state) = guard.as_deref_mut() {
                                state.staged = Some((dir.clone(), temp_name.clone(), false));
                                state.cleanup_error = Some(format_cleanup_error(&temp_name, errno));
                            }
                        }
                    }
                    drop(fd);
                    drop(guard);
                    return Err(cancelled_io_error());
                }
                if let Some(state) = guard.as_deref_mut() {
                    state.staged = Some((dir.clone(), temp_name.clone(), false));
                }
                drop(guard);
                return Ok(TempFile {
                    dir: dir.clone(),
                    file: File::from(fd),
                    kind: TempFileKind::Named { temp_name, disarmed: false },
                    cleanup,
                    committed: false,
                });
            }
            Err(Errno::EXIST) => {
                let cancelled = is_cancelled_locked(cleanup.as_ref(), guard.as_deref(), gate);
                drop(guard);
                #[cfg(test)]
                if let Some(hook) = hooks.after_named_openat2_exist.take() {
                    hook();
                }
                if cancelled || is_cancelled_now(cleanup.as_ref(), gate) {
                    return Err(cancelled_io_error());
                }
                continue;
            }
            Err(errno) => {
                drop(guard);
                return Err(io::Error::from(errno));
            }
        }
    }
    Err(io::Error::new(ErrorKind::AlreadyExists, "could not create a unique temporary file"))
}

fn materialize_unnamed(
    dir: &OwnedFd,
    proc_path: &str,
    #[cfg(test)] mut generator: Option<&mut CandidateGenerator>,
) -> io::Result<String> {
    for attempt in 0..TEMP_CREATE_ATTEMPTS {
        let candidate = next_candidate_name(
            attempt,
            #[cfg(test)]
            generator.as_deref_mut(),
        );
        match linkat(CWD, proc_path, dir, &candidate, AtFlags::SYMLINK_FOLLOW) {
            Ok(()) => return Ok(candidate),
            Err(Errno::EXIST) => continue,
            Err(errno) => return Err(io::Error::from(errno)),
        }
    }
    Err(io::Error::new(ErrorKind::AlreadyExists, "could not create a unique temporary file"))
}

fn rename_with_cleanup(
    dir: &OwnedFd,
    temp_name: &str,
    final_name: &str,
    cleanup: Option<&StagedFileCleanup>,
) -> Result<(), CommitError> {
    match renameat(dir, temp_name, dir, final_name) {
        Ok(()) => Ok(()),
        Err(rename_errno) => {
            let rename_err = io::Error::from(rename_errno);
            match unlinkat(dir, temp_name, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => Err(CommitError::Io(rename_err)),
                Err(unlink_errno) => {
                    let cleanup_msg = format_cleanup_error(temp_name, unlink_errno);
                    if let Some(cleanup) = cleanup {
                        cleanup.record_unlink_failure(temp_name, unlink_errno);
                    }
                    Err(CommitError::Io(io::Error::new(
                        rename_err.kind(),
                        format!("{rename_err}. {cleanup_msg}"),
                    )))
                }
            }
        }
    }
}

enum TempFileKind {
    Unnamed,
    Named { temp_name: String, disarmed: bool },
}

/// Exclusive temporary file inside an [`AnchoredDir`]. Leaves zero files behind on drop unless
/// [`commit`](Self::commit) atomically publishes it into place.
pub(crate) struct TempFile {
    dir: Arc<OwnedFd>,
    file: File,
    kind: TempFileKind,
    cleanup: Option<StagedFileCleanup>,
    committed: bool,
}

impl TempFile {
    pub(crate) fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)
    }

    #[cfg(test)]
    pub(crate) fn is_unnamed(&self) -> bool {
        matches!(self.kind, TempFileKind::Unnamed)
    }

    /// Flushes data and metadata, re-verifies cancellation and destination entry type, atomically
    /// claims [`CommitGate`], and publishes the temporary file over `final_name`.
    #[cfg(test)]
    pub(crate) fn commit(
        self,
        final_name: &str,
        is_cancelled: &dyn Fn() -> bool,
        gate: &CommitGate,
    ) -> Result<(), CommitError> {
        self.commit_inner(final_name, is_cancelled, gate, CommitHooks::default())
    }

    #[cfg(test)]
    pub(crate) fn commit_with_hooks(
        self,
        final_name: &str,
        is_cancelled: &dyn Fn() -> bool,
        gate: &CommitGate,
        hooks: CommitHooks,
    ) -> Result<(), CommitError> {
        self.commit_inner(final_name, is_cancelled, gate, hooks)
    }

    fn commit_inner(
        mut self,
        final_name: &str,
        is_cancelled: &dyn Fn() -> bool,
        gate: &CommitGate,
        #[cfg(test)] mut hooks: CommitHooks,
    ) -> Result<(), CommitError> {
        if is_cancelled() || gate.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        self.file.sync_all().map_err(CommitError::Io)?;
        if is_cancelled() || gate.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        check_target_entry(&self.dir, final_name)
            .map_err(|msg| CommitError::Io(io::Error::new(ErrorKind::PermissionDenied, msg)))?;
        if is_cancelled() || gate.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        #[cfg(test)]
        if let Some(hook) = hooks.before_claim.take() {
            hook();
        }
        if is_cancelled() {
            let _ = gate.try_cancel();
            return Err(CommitError::Cancelled);
        }
        if !gate.claim_commit() {
            return Err(CommitError::Cancelled);
        }
        // Point of no return crossed: caller can no longer cancel or unlink this staging file.
        if let Some(cleanup) = self.cleanup.as_ref() {
            cleanup.disarm();
        }
        if let TempFileKind::Named { disarmed, .. } = &mut self.kind {
            *disarmed = true;
        }
        #[cfg(test)]
        if let Some(hook) = hooks.after_claim_before_rename.take() {
            hook();
        }
        match &self.kind {
            TempFileKind::Unnamed => {
                let proc_path = proc_self_fd_path(&self.file);
                let temp_name = materialize_unnamed(
                    &self.dir,
                    &proc_path,
                    #[cfg(test)]
                    hooks.next_candidate.as_mut(),
                )
                .map_err(CommitError::Io)?;
                #[cfg(test)]
                if let Some(hook) = hooks.after_linkat_before_rename.take() {
                    hook();
                }
                rename_with_cleanup(&self.dir, &temp_name, final_name, self.cleanup.as_ref())?;
            }
            TempFileKind::Named { temp_name, .. } => {
                let res = rename_with_cleanup(&self.dir, temp_name, final_name, self.cleanup.as_ref());
                self.committed = true;
                res?;
            }
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let TempFileKind::Named { temp_name, disarmed } = &self.kind else {
            // Unnamed `O_TMPFILE`: closing `self.file` frees the unlinked inode immediately.
            return;
        };
        if !*disarmed && let Some(cleanup) = self.cleanup.as_ref() {
            let _ = cleanup.unlink_if_registered();
            return;
        }
        if let Err(errno) = unlinkat(&*self.dir, temp_name, AtFlags::empty())
            && errno != Errno::NOENT
            && let Some(cleanup) = self.cleanup.as_ref()
        {
            cleanup.record_unlink_failure(temp_name, errno);
        }
    }
}

pub(crate) struct AnchoredFileSink {
    dir: AnchoredDir,
    final_name: String,
    temp: Option<TempFile>,
    cleanup: StagedFileCleanup,
    gate: Option<CommitGate>,
    #[cfg(test)]
    commit_hooks: Option<CommitHooks>,
    #[cfg(test)]
    stage_hooks: Option<StageHooks>,
}

impl AnchoredFileSink {
    #[cfg(test)]
    pub(crate) fn new(dir: AnchoredDir, final_name: String) -> Self {
        Self::with_cleanup(dir, final_name, StagedFileCleanup::new(), None)
    }

    pub(crate) fn with_cleanup(
        dir: AnchoredDir,
        final_name: String,
        cleanup: StagedFileCleanup,
        gate: Option<CommitGate>,
    ) -> Self {
        Self {
            dir,
            final_name,
            temp: None,
            cleanup,
            gate,
            #[cfg(test)]
            commit_hooks: None,
            #[cfg(test)]
            stage_hooks: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_commit_hooks(mut self, hooks: CommitHooks) -> Self {
        self.commit_hooks = Some(hooks);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_stage_hooks(mut self, hooks: StageHooks) -> Self {
        self.stage_hooks = Some(hooks);
        self
    }

    #[cfg(test)]
    pub(crate) fn is_temp_unnamed(&self) -> Option<bool> {
        self.temp.as_ref().map(TempFile::is_unnamed)
    }

    fn ensure_temp(&mut self) -> io::Result<&mut TempFile> {
        if self.temp.is_none() {
            self.temp = Some(create_temp_in_dir(
                self.dir.fd(),
                Some(self.cleanup.clone()),
                self.gate.as_ref(),
                #[cfg(test)]
                self.stage_hooks.take().unwrap_or_default(),
            )?);
        }
        Ok(self.temp.as_mut().expect("temp file just created"))
    }
}

impl CpSink for AnchoredFileSink {
    fn prepare(&mut self) -> io::Result<()> {
        self.ensure_temp().map(|_| ())
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.ensure_temp()?.write_all(bytes)
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        if is_cancelled() || gate.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        let temp = match self.temp.take() {
            Some(temp) => temp,
            None => match create_temp_in_dir(
                self.dir.fd(),
                Some(self.cleanup.clone()),
                Some(gate),
                #[cfg(test)]
                self.stage_hooks.take().unwrap_or_default(),
            ) {
                Ok(temp) => temp,
                Err(_) if is_cancelled() || gate.is_cancelled() => return Err(CommitError::Cancelled),
                Err(error) => return Err(CommitError::Io(error)),
            },
        };
        #[cfg(test)]
        let hooks = self.commit_hooks.take().unwrap_or_default();
        temp.commit_inner(
            &self.final_name,
            is_cancelled,
            gate,
            #[cfg(test)]
            hooks,
        )
    }

    fn staged_cleanup(&self) -> Option<StagedFileCleanup> {
        Some(self.cleanup.clone())
    }

    fn set_gate(&mut self, gate: CommitGate) {
        self.gate = Some(gate);
    }
}
