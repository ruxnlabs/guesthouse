// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Optional, off-by-default L0 Lens telemetry emission from `guesthouse-host-mac`.
//!
//! Writes VM lifecycle (`vm.pause`) and graphics-helper exit (`gpu.fault`) rows into the shared
//! `<run_dir>/lens-events.jsonl` log via `guesthouse_helper_mac::lens_log::LensLog`. All emit
//! entry points check [`Agent::lens_enabled_for`] first, so nothing is clocked, allocated, or opened when
//! neither `GUESTHOUSE_LENS_EVENTS` is `"1"` nor the machine was started with `lens-events` on.
//!
//! Writes run on a lazy per-run background thread (`"agent-lens-log"`) backed by a bounded queue
//! so `reset_lens` and VM state transitions never block on disk I/O or `flock` while holding the
//! global `slots` mutex. A per-slot [`FileGenGate`] coordinates fresh-start rotation and
//! sequence-ID handoff across overlapping writers strictly outside `slots`. Every emit method
//! validates `slot.run == expected_run` so stale watchers from previous runs can never contaminate
//! a replacement run.

use super::{Agent, Slot, lock};
use crate::environment;
use crate::store;
use guesthouse_helper_mac::lens_ask::{AskSummary, LENS_ASK_FILE, LENS_GPU_FILE, inspect_lens_ask};
use guesthouse_helper_mac::lens_log::{
    DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, LensEvent, LensLog, StampedEvent,
    is_unsafe_path_error, monotonic_raw_ms,
};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
#[cfg(test)]
use std::time::{Duration, Instant};

/// Run-folder marker carrying a detached CLI pause's `CLOCK_MONOTONIC_RAW` start timestamp in ms.
pub(crate) const LENS_PAUSE_STAMP_FILE: &str = "lens-pause.ts";
const QUEUE_CAP: usize = 512;
const MAX_RETIRED_WRITERS: usize = 8;
const MAX_STAMP_FILE_BYTES: u64 = 64;
const OWNER_ONLY: u32 = 0o600;

#[cfg(test)]
type BeforeIoHook = Arc<dyn Fn(u64) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PauseMark {
    #[default]
    NotPaused,
    PausedAt(u64),
    AdoptedPaused,
}

struct FileGenState {
    file_gen: u64,
    next_seq: u64,
}

struct FileGenGate {
    /// Lock-free generation counter bumped atomically inside `reset_lens(slot, true)`.
    active_gen: AtomicU64,
    /// Serializes disk open/write/rotation and sequence allocation for this VM's `run_dir`
    /// strictly outside the global `slots` mutex.
    io: Mutex<FileGenState>,
}

impl Default for FileGenGate {
    fn default() -> Self {
        Self { active_gen: AtomicU64::new(1), io: Mutex::new(FileGenState { file_gen: 1, next_seq: 1 }) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum FileBinding {
    #[default]
    Unbound,
    Bound((u64, u64)),
    Denied,
}

pub(super) struct SlotLens {
    pause_mark: PauseMark,
    writer: Option<Arc<AsyncLensWriter>>,
    file_gen: u64,
    file_binding: FileBinding,
    /// Whether this run's events are written because the machine's own setting said so at its start. A change
    /// of the setting counts from the next start, as the graphics helper hears of it only then.
    is_wanted: bool,
    io_gate: Option<Arc<FileGenGate>>,
    retiring: Vec<Arc<AsyncLensWriter>>,
    #[cfg(test)]
    test_enabled: Option<bool>,
    #[cfg(test)]
    before_io_hook: Option<BeforeIoHook>,
}

impl Default for SlotLens {
    fn default() -> Self {
        Self {
            pause_mark: PauseMark::NotPaused,
            writer: None,
            file_gen: 1,
            file_binding: FileBinding::Unbound,
            is_wanted: false,
            io_gate: None,
            retiring: Vec::new(),
            #[cfg(test)]
            test_enabled: None,
            #[cfg(test)]
            before_io_hook: None,
        }
    }
}

struct WriterQueue {
    events: VecDeque<(u64, StampedEvent)>,
    enqueued: u64,
    processed: u64,
    stopped: bool,
    cancelled: bool,
    finished: bool,
}

struct AsyncLensWriter {
    file_gen: u64,
    expected_file_id: Option<(u64, u64)>,
    io_gate: Arc<FileGenGate>,
    queue: Mutex<WriterQueue>,
    cvar: Condvar,
    done_cvar: Condvar,
    #[cfg(test)]
    before_io_hook: Option<BeforeIoHook>,
}

impl AsyncLensWriter {
    fn spawn(
        run_dir: PathBuf,
        vm_id: String,
        file_gen: u64,
        expected_file_id: Option<(u64, u64)>,
        io_gate: Arc<FileGenGate>,
        #[cfg(test)] before_io_hook: Option<BeforeIoHook>,
    ) -> Option<Arc<Self>> {
        let writer = Arc::new(Self {
            file_gen,
            expected_file_id,
            io_gate,
            queue: Mutex::new(WriterQueue {
                events: VecDeque::new(),
                enqueued: 0,
                processed: 0,
                stopped: false,
                cancelled: false,
                finished: false,
            }),
            cvar: Condvar::new(),
            done_cvar: Condvar::new(),
            #[cfg(test)]
            before_io_hook,
        });
        let worker = Arc::clone(&writer);
        let spawned = thread::Builder::new().name("agent-lens-log".to_owned()).spawn(move || {
            worker.run(run_dir, vm_id);
        });
        if let Err(error) = spawned {
            eprintln!("guesthouse-agent: cannot start lens writer thread: {error}");
            return None;
        }
        Some(writer)
    }

    fn enqueue(&self, item: StampedEvent) {
        let mut q = lock(&self.queue);
        if q.stopped || q.cancelled || q.finished {
            return;
        }
        q.enqueued = q.enqueued.saturating_add(1);
        let seq = q.enqueued;
        if q.events.len() >= QUEUE_CAP {
            q.events.pop_front();
        }
        q.events.push_back((seq, item));
        self.cvar.notify_one();
    }

    /// Marks the writer to drain remaining queued events and exit without waiting or joining.
    fn retire(&self) {
        let mut q = lock(&self.queue);
        q.stopped = true;
        self.cvar.notify_one();
    }

    /// Marks the writer to discard queued events and exit promptly (used on fresh start).
    fn cancel(&self) {
        let mut q = lock(&self.queue);
        q.stopped = true;
        q.cancelled = true;
        q.events.clear();
        q.processed = q.enqueued;
        self.cvar.notify_one();
    }

    fn is_finished(&self) -> bool {
        lock(&self.queue).finished
    }

    fn mark_finished_and_clear(&self) {
        let mut q = lock(&self.queue);
        q.events.clear();
        q.processed = q.enqueued;
        q.finished = true;
        self.done_cvar.notify_all();
    }

    #[cfg(test)]
    fn wait_finished(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut q = lock(&self.queue);
        while !q.finished {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            q = self.done_cvar.wait_timeout(q, remaining).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }

    #[cfg(test)]
    fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut q = lock(&self.queue);
        let target = q.enqueued;
        while q.processed < target && !q.finished {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            q = self.done_cvar.wait_timeout(q, remaining).unwrap_or_else(|e| e.into_inner()).0;
        }
        q.processed >= target
    }

    fn run(&self, run_dir: PathBuf, vm_id: String) {
        let mut log: Option<LensLog> = None;
        let mut open_failed = false;

        loop {
            let next_item = {
                let mut q = lock(&self.queue);
                loop {
                    if q.cancelled || self.io_gate.active_gen.load(Ordering::Acquire) != self.file_gen {
                        q.events.clear();
                        q.processed = q.enqueued;
                        q.finished = true;
                        self.done_cvar.notify_all();
                        return;
                    }
                    if let Some(item) = q.events.pop_front() {
                        break item;
                    }
                    if q.stopped {
                        q.finished = true;
                        self.done_cvar.notify_all();
                        return;
                    }
                    q = self.cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            };
            let (seq, item) = next_item;
            #[cfg(test)]
            if let Some(hook) = self.before_io_hook.as_ref() {
                hook(seq);
            }
            if self.io_gate.active_gen.load(Ordering::Acquire) != self.file_gen {
                self.mark_finished_and_clear();
                return;
            }
            if !open_failed {
                let mut state = lock(&self.io_gate.io);
                let stale = self.io_gate.active_gen.load(Ordering::Acquire) != self.file_gen
                    || state.file_gen > self.file_gen
                    || lock(&self.queue).cancelled;
                if stale {
                    drop(state);
                    self.mark_finished_and_clear();
                    return;
                }
                if state.file_gen < self.file_gen {
                    state.file_gen = self.file_gen;
                    state.next_seq = 1;
                }
                if log.is_none() {
                    if let Some(expected) = self.expected_file_id {
                        let current = fs::symlink_metadata(run_dir.join(LENS_EVENTS_FILE))
                            .ok()
                            .filter(|meta| meta.file_type().is_file())
                            .map(|meta| (meta.dev(), meta.ino()));
                        if current != Some(expected) {
                            drop(state);
                            self.mark_finished_and_clear();
                            return;
                        }
                    }
                    match LensLog::open_from_seq(&run_dir, &vm_id, DEFAULT_MAX_FILE_BYTES, state.next_seq) {
                        Ok(opened) => {
                            if self
                                .expected_file_id
                                .is_some_and(|expected| opened.file_identity() != expected)
                            {
                                drop(opened);
                                drop(state);
                                self.mark_finished_and_clear();
                                return;
                            }
                            log = Some(opened);
                        }
                        Err(error) => {
                            let kind = if is_unsafe_path_error(&error) { " (unsafe path)" } else { "" };
                            eprintln!(
                                "guesthouse-agent: lens event log {}{kind}: {error}",
                                run_dir.display()
                            );
                            open_failed = true;
                        }
                    }
                } else if let Some(opened) = log.as_mut() {
                    opened.set_next_id(state.next_seq);
                }
                if let Some(opened) = log.as_mut() {
                    let _ = opened.write_event(item);
                    state.next_seq = opened.next_id();
                }
            }
            let mut q = lock(&self.queue);
            if seq > q.processed {
                q.processed = seq;
            }
            self.done_cvar.notify_all();
        }
    }
}

/// Forwards L0 Lens environment switches to a `guesthouse-pvg-host` command when enabled.
pub(super) fn apply_lens_env_for(cmd: &mut Command, enabled: bool, vm_id: &str) {
    if !enabled {
        return;
    }
    cmd.env(environment::LENS_EVENTS, "1").env(environment::LENS_VM_NAME, vm_id);
}

/// Clears cached Lens state for `slot` without acquiring `io_gate.io`, waiting, or touching disk.
/// Bumps the lock-free file generation atomically only for a fresh start (`fresh_run == true`).
pub(super) fn reset_lens(slot: &mut Slot, fresh_run: bool) {
    slot.lens.pause_mark = PauseMark::NotPaused;
    slot.lens.retiring.retain(|w| !w.is_finished());
    if let Some(writer) = slot.lens.writer.take() {
        if fresh_run {
            writer.cancel();
        } else {
            writer.retire();
        }
        slot.lens.retiring.push(writer);
        while slot.lens.retiring.len() > MAX_RETIRED_WRITERS {
            let oldest = slot.lens.retiring.remove(0);
            oldest.cancel();
        }
    }
    if fresh_run {
        slot.lens.file_binding = FileBinding::Unbound;
        for writer in &slot.lens.retiring {
            writer.cancel();
        }
        if let Some(gate) = slot.lens.io_gate.as_ref() {
            let new_gen = gate.active_gen.fetch_add(1, Ordering::AcqRel) + 1;
            slot.lens.file_gen = new_gen;
        } else {
            slot.lens.file_gen = slot.lens.file_gen.saturating_add(1);
        }
    }
}

/// Binds an adopted VM run to the run's `lens-events.jsonl` `(st_dev, st_ino)` identity,
/// creating the `0600` regular file if absent so an adopted writer can never later open a
/// replacement run's file. Call strictly outside `slots` and only when Lens is enabled.
pub(super) fn bind_adopted_file_id(id: &str, run_dir: &Path) -> FileBinding {
    if let Some(existing) = current_lens_file_id(run_dir) {
        return FileBinding::Bound(existing);
    }
    match LensLog::open(run_dir, id, DEFAULT_MAX_FILE_BYTES) {
        Ok(opened) => FileBinding::Bound(opened.file_identity()),
        Err(error) => {
            let kind = if is_unsafe_path_error(&error) { " (unsafe path)" } else { "" };
            eprintln!("guesthouse-agent: adopted lens event log {}{kind}: {error}", run_dir.display());
            FileBinding::Denied
        }
    }
}

/// Binds an adopted VM run to a concrete `(st_dev, st_ino)` file identity (or denies writing if
/// binding failed).
pub(super) fn set_adopted_file_binding(slot: &mut Slot, binding: FileBinding) {
    slot.lens.is_wanted = binding != FileBinding::Unbound;
    slot.lens.file_binding = binding;
}

/// Reads the `(st_dev, st_ino)` identity of an existing regular `lens-events.jsonl`, if present.
pub(super) fn current_lens_file_id(run_dir: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(run_dir.join(LENS_EVENTS_FILE))
        .ok()
        .filter(|meta| meta.file_type().is_file())
        .map(|meta| (meta.dev(), meta.ino()))
}

/// Whether the machine that runs in `run_dir` is currently writing Lens events.
///
/// A newer graphics helper pre-opens `lens-events.jsonl` and `lens-ask` unconditionally before
/// Seatbelt and stays quiet until `lens-ask` says `always_on` or holds a live CLI lease. An older
/// helper leaves no `lens-ask` file, so for it the log's existence still means on.
pub(crate) fn writes_lens_events(run_dir: &Path) -> bool {
    if environment::lens_events_enabled() {
        return true;
    }
    if fs::symlink_metadata(run_dir.join(LENS_ASK_FILE)).is_ok() {
        return inspect_lens_ask(run_dir).ok().flatten().is_some_and(AskSummary::wants_events);
    }
    current_lens_file_id(run_dir).is_some()
}

/// Whether the machine running in `run_dir` has always-on Lens events (`lens-events on` or
/// `GUESTHOUSE_LENS_EVENTS=1`). Distinct from [`writes_lens_events`] so adopting a VM during a
/// transient `exec --lens` lease does not permanently turn on always-on logging.
pub(super) fn has_always_on_lens_events(run_dir: &Path) -> bool {
    if environment::lens_events_enabled() {
        return true;
    }
    if fs::symlink_metadata(run_dir.join(LENS_ASK_FILE)).is_ok() {
        return inspect_lens_ask(run_dir).ok().flatten().is_some_and(|summary| summary.always_on);
    }
    current_lens_file_id(run_dir).is_some()
}

fn is_enabled(slot: &Slot) -> bool {
    environment::lens_events_enabled() || slot.lens.is_wanted
}

/// Records the pause state for an already-paused VMM adopted after agent restart.
/// Call `read_pause_stamp_if_enabled` outside `slots` before invoking this helper.
pub(super) fn mark_adopted_paused(slot: &mut Slot, pause_stamp: Option<u64>) {
    let enabled = {
        #[cfg(test)]
        {
            slot.lens.test_enabled.unwrap_or_else(|| is_enabled(slot))
        }
        #[cfg(not(test))]
        {
            is_enabled(slot)
        }
    };
    if !enabled {
        return;
    }
    mark_adopted_paused_with(slot, true, pause_stamp);
}

fn mark_adopted_paused_with(slot: &mut Slot, enabled: bool, pause_stamp: Option<u64>) {
    if !enabled || !matches!(slot.lens.pause_mark, PauseMark::NotPaused) {
        return;
    }
    slot.lens.pause_mark = match pause_stamp {
        Some(ts) => PauseMark::PausedAt(ts),
        None => PauseMark::AdoptedPaused,
    };
}

/// Atomically writes `start_ms` (`CLOCK_MONOTONIC_RAW`) into `<run_dir>/lens-pause.ts`
/// with mode `0600` and symlink/hardlink/FIFO rejection.
pub(crate) fn write_pause_stamp(run_dir: &Path, start_ms: u64) -> io::Result<()> {
    let target = run_dir.join(LENS_PAUSE_STAMP_FILE);
    if let Ok(meta) = fs::symlink_metadata(&target)
        && (!meta.file_type().is_file() || meta.nlink() != 1)
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "lens pause stamp path must be a regular file with a single link",
        ));
    }
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = run_dir.join(format!(".{LENS_PAUSE_STAMP_FILE}.tmp.{}.{seq}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(OWNER_ONLY)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let write_res = (|| -> io::Result<()> {
        file.set_permissions(Permissions::from_mode(OWNER_ONLY))?;
        file.write_all(format!("{start_ms}\n").as_bytes())
    })();
    drop(file);
    if let Err(error) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

/// Reads `<run_dir>/lens-pause.ts` if it is a safe regular single-link file containing a `u64`.
pub(crate) fn read_pause_stamp(run_dir: &Path) -> Option<u64> {
    let path = run_dir.join(LENS_PAUSE_STAMP_FILE);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.nlink() != 1 || meta.len() > MAX_STAMP_FILE_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_STAMP_FILE_BYTES + 1).read_to_string(&mut text).ok()?;
    text.trim().parse::<u64>().ok()
}

/// Removes `<run_dir>/lens-pause.ts` if it is a regular file, leaving symlinks/FIFOs untouched.
pub(crate) fn remove_pause_stamp(run_dir: &Path) {
    let path = run_dir.join(LENS_PAUSE_STAMP_FILE);
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file()) {
        let _ = fs::remove_file(path);
    }
}

/// Rotates the previous run's non-empty regular `lens-events.jsonl` to `lens-events.1.jsonl`
/// (mode `0600`, aligning with Linux `#1675`) and removes any stale pause stamp, `lens-ask`, and
/// `lens-gpu.bin` on a fresh start.
/// Unlinks empty regular logs so the fresh run always gets a new inode without clobbering `.1.jsonl`.
/// Leaves non-regular or multi-link paths untouched so `pvg-host` and `LensLog::open` reject them
/// fail-closed.
/// When `lens_enabled` is true, a rotation/inspect failure aborts the fresh start so two runs
/// never silently mix into one unrotated log.
pub(super) fn rotate_lens_log(id: &str, run_dir: &Path, lens_enabled: bool) -> Result<(), String> {
    remove_pause_stamp(run_dir);
    for name in [LENS_ASK_FILE, LENS_GPU_FILE] {
        let path = run_dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() && meta.nlink() == 1 => {
                if let Err(error) = fs::remove_file(&path)
                    && error.kind() != ErrorKind::NotFound
                {
                    eprintln!("guesthouse-agent: {id}: cannot remove old {}: {error}", path.display());
                    if lens_enabled {
                        return Err(format!("Cannot reset old Lens file {name}: {error}"));
                    }
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!("guesthouse-agent: {id}: cannot inspect old {}: {error}", path.display());
                if lens_enabled {
                    return Err(format!("Cannot inspect old Lens file {name}: {error}"));
                }
            }
        }
    }
    let lens_path = run_dir.join(LENS_EVENTS_FILE);
    let prev_path = run_dir.join(LENS_EVENTS_PREVIOUS_FILE);
    match fs::symlink_metadata(&lens_path) {
        Ok(meta) if meta.file_type().is_file() && meta.nlink() == 1 => {
            if meta.len() == 0 {
                if let Err(error) = fs::remove_file(&lens_path)
                    && error.kind() != ErrorKind::NotFound
                {
                    eprintln!("guesthouse-agent: {id}: cannot remove old {}: {error}", lens_path.display());
                    if lens_enabled {
                        return Err(format!("Cannot rotate old Lens event log: {error}"));
                    }
                }
            } else {
                let _ = fs::set_permissions(&lens_path, Permissions::from_mode(OWNER_ONLY));
                if let Err(error) = fs::rename(&lens_path, &prev_path)
                    && error.kind() != ErrorKind::NotFound
                {
                    eprintln!(
                        "guesthouse-agent: {id}: cannot rotate {} to {}: {error}",
                        lens_path.display(),
                        prev_path.display()
                    );
                    if lens_enabled {
                        return Err(format!("Cannot rotate old Lens event log: {error}"));
                    }
                }
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            eprintln!("guesthouse-agent: {id}: cannot inspect old {}: {error}", lens_path.display());
            if lens_enabled {
                return Err(format!("Cannot inspect old Lens event log: {error}"));
            }
        }
    }
    Ok(())
}

fn ensure_io_gate(slot: &mut Slot) -> Arc<FileGenGate> {
    if let Some(gate) = slot.lens.io_gate.as_ref() {
        return Arc::clone(gate);
    }
    let gen_now = slot.lens.file_gen;
    let gate = Arc::new(FileGenGate {
        active_gen: AtomicU64::new(gen_now),
        io: Mutex::new(FileGenState { file_gen: gen_now, next_seq: 1 }),
    });
    slot.lens.io_gate = Some(Arc::clone(&gate));
    gate
}

fn ensure_writer(slot: &mut Slot, run_dir: &Path, vm_id: &str) -> Option<Arc<AsyncLensWriter>> {
    if let Some(writer) = slot.lens.writer.as_ref() {
        return Some(Arc::clone(writer));
    }
    let expected_file_id = match slot.lens.file_binding {
        FileBinding::Unbound => None,
        FileBinding::Bound(id) => Some(id),
        FileBinding::Denied => return None,
    };
    let io_gate = ensure_io_gate(slot);
    let writer = AsyncLensWriter::spawn(
        run_dir.to_path_buf(),
        vm_id.to_owned(),
        slot.lens.file_gen,
        expected_file_id,
        io_gate,
        #[cfg(test)]
        slot.lens.before_io_hook.clone(),
    )?;
    slot.lens.writer = Some(Arc::clone(&writer));
    Some(writer)
}

impl Agent {
    #[cfg(test)]
    pub(super) fn lens_enabled_for(&self, id: &str) -> bool {
        lock(&self.shared.slots).get(id).map_or_else(environment::lens_events_enabled, |slot| {
            slot.lens.test_enabled.unwrap_or_else(|| is_enabled(slot))
        })
    }

    #[cfg(not(test))]
    pub(super) fn lens_enabled_for(&self, id: &str) -> bool {
        environment::lens_events_enabled() || lock(&self.shared.slots).get(id).is_some_and(is_enabled)
    }

    /// Takes the machine's setting over for the run that starts now, and says whether its events are written.
    pub(super) fn settle_lens_for_start(&self, id: &str, is_wanted: bool) -> bool {
        lock(&self.shared.slots).entry(id.to_owned()).or_default().lens.is_wanted = is_wanted;
        self.lens_enabled_for(id)
    }

    /// The same for a machine that runs already.
    pub(super) fn lens_enabled_in(&self, id: &str, run_dir: &Path) -> bool {
        self.lens_enabled_for(id) || writes_lens_events(run_dir)
    }

    /// Whether a running machine being adopted has permanent (always-on) Lens logging.
    pub(super) fn lens_always_on_in(&self, id: &str, run_dir: &Path) -> bool {
        self.lens_enabled_for(id) || has_always_on_lens_events(run_dir)
    }

    #[cfg(test)]
    pub(super) fn set_lens_enabled_for_test(&self, id: &str, enabled: bool) {
        lock(&self.shared.slots).entry(id.to_owned()).or_default().lens.test_enabled = Some(enabled);
    }

    #[cfg(test)]
    pub(super) fn set_before_io_hook_for_test(&self, id: &str, hook: Option<BeforeIoHook>) {
        lock(&self.shared.slots).entry(id.to_owned()).or_default().lens.before_io_hook = hook;
    }

    pub(super) fn read_pause_stamp_if_enabled(&self, id: &str, run_dir: &Path) -> Option<u64> {
        self.lens_enabled_in(id, run_dir).then(|| read_pause_stamp(run_dir)).flatten()
    }

    /// Serializes fresh-start log rotation with `io_gate.io` strictly outside `slots`.
    /// Cancels retiring writers under `slots`, releases `slots`, and rotates only if this
    /// start's file generation is still active. When `lens_enabled` is true, pre-creates the new
    /// run's `0600` regular `lens-events.jsonl` and binds its `(st_dev, st_ino)` identity so a
    /// suspended writer from an independent agent or detached launcher cannot contaminate it.
    pub(super) fn prepare_fresh_lens_log(
        &self,
        id: &str,
        run_dir: &Path,
        lens_enabled: bool,
    ) -> Result<(), String> {
        let snapshot = {
            let mut slots = lock(&self.shared.slots);
            slots.get_mut(id).and_then(|slot| {
                slot.lens.retiring.retain(|w| !w.is_finished());
                for writer in &slot.lens.retiring {
                    writer.cancel();
                }
                if !lens_enabled && slot.lens.io_gate.is_none() {
                    return None;
                }
                let gate = ensure_io_gate(slot);
                Some((gate, slot.lens.file_gen))
            })
        };
        let Some((io_gate, expected_gen)) = snapshot else {
            return rotate_lens_log(id, run_dir, lens_enabled);
        };
        let mut state = lock(&io_gate.io);
        if io_gate.active_gen.load(Ordering::Acquire) != expected_gen {
            return Ok(());
        }
        state.file_gen = expected_gen;
        state.next_seq = 1;
        rotate_lens_log(id, run_dir, lens_enabled)?;
        let new_file_id = if lens_enabled {
            let opened = LensLog::open(run_dir, id, DEFAULT_MAX_FILE_BYTES)
                .map_err(|error| format!("Cannot create Lens event log: {error}"))?;
            Some(opened.file_identity())
        } else {
            None
        };
        drop(state);
        if let Some(file_id) = new_file_id {
            let mut slots = lock(&self.shared.slots);
            if let Some(slot) = slots.get_mut(id)
                && slot.lens.file_gen == expected_gen
            {
                slot.lens.file_binding = FileBinding::Bound(file_id);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn flush_lens_for_test(&self, id: &str) {
        let (retiring, current) = {
            let slots = lock(&self.shared.slots);
            let Some(slot) = slots.get(id) else { return };
            (slot.lens.retiring.clone(), slot.lens.writer.clone())
        };
        let timeout = Duration::from_secs(5);
        for writer in retiring {
            assert!(writer.wait_finished(timeout), "retiring lens writer did not finish in time");
        }
        if let Some(writer) = current {
            assert!(writer.flush(timeout), "active lens writer did not flush in time");
        }
    }

    pub(super) fn lens_note_paused(&self, id: &str, expected_run: u64) {
        if !self.lens_enabled_for(id) {
            return;
        }
        self.lens_note_paused_at(id, expected_run, monotonic_raw_ms());
    }

    fn lens_note_paused_at(&self, id: &str, expected_run: u64, now_ms: u64) {
        let run_dir = store::run_folder(&self.shared.config.machines, id);
        let mut slots = lock(&self.shared.slots);
        let Some(slot) = slots.get_mut(id).filter(|slot| slot.run == expected_run) else {
            return;
        };
        if !matches!(slot.lens.pause_mark, PauseMark::NotPaused) {
            return;
        }
        slot.lens.pause_mark = PauseMark::PausedAt(now_ms);
        if let Some(writer) = ensure_writer(slot, &run_dir, id) {
            writer.enqueue(StampedEvent::now(LensEvent::VmPaused));
        }
    }

    pub(super) fn lens_note_resumed(&self, id: &str, expected_run: u64) {
        if !self.lens_enabled_for(id) {
            return;
        }
        self.lens_note_resumed_at(id, expected_run, monotonic_raw_ms());
    }

    fn lens_note_resumed_at(&self, id: &str, expected_run: u64, now_ms: u64) {
        let run_dir = store::run_folder(&self.shared.config.machines, id);
        {
            let mut slots = lock(&self.shared.slots);
            let Some(slot) = slots.get_mut(id).filter(|slot| slot.run == expected_run) else {
                return;
            };
            let paused_ms = match slot.lens.pause_mark {
                PauseMark::NotPaused => return,
                PauseMark::PausedAt(start_ms) => Some(now_ms.saturating_sub(start_ms)),
                PauseMark::AdoptedPaused => None,
            };
            slot.lens.pause_mark = PauseMark::NotPaused;
            if let Some(writer) = ensure_writer(slot, &run_dir, id) {
                writer.enqueue(StampedEvent::now(LensEvent::VmResumed { paused_ms }));
            }
        }
        remove_pause_stamp(&run_dir);
    }

    pub(super) fn lens_note_host_exited_at(&self, id: &str, expected_run: u64, ts_ns: u64, lost: bool) {
        if !self.lens_enabled_for(id) {
            return;
        }
        let run_dir = store::run_folder(&self.shared.config.machines, id);
        let mut slots = lock(&self.shared.slots);
        let Some(slot) = slots.get_mut(id).filter(|slot| slot.run == expected_run) else {
            return;
        };
        if let Some(writer) = ensure_writer(slot, &run_dir, id) {
            writer.enqueue(StampedEvent {
                ts_ns,
                event: LensEvent::GpuFault {
                    space: None,
                    stopped: lost,
                    reason: "pvg_host_exited",
                    code: None,
                },
            });
        }
    }
}

#[cfg(test)]
mod tests;
