//! The capture of Windows' events, which all runs with Lens share: the sessions start with the first run and
//! stop with the last, and each run holds a lease on them.
//!
//! What the events say is worked out in [`correlate`](super::correlate), and no file is opened here.

use super::ask::MAX_MODULES;
use super::clock::{query_qpc, query_qpc_freq};
use super::correlate::{RawCapture, RawModule};
use super::etw_drain::{Drain, Stream};
use super::etw_events::{Consumer, MAX_TID_MAP, Subscriber, Subscribers, read, spawn_consumer, write};
use super::etw_marker::Marker;
use super::etw_parse::{
    SessionLostQuery, apply_gpu_filter_update, combine_session_lost, ensure_hub_unless_shutting_down,
    refresh_gpu_filter_serialized, shutting_down_error, snapshot_gpu_filter_targets, stop_leftovers_if_idle,
};
use super::etw_session::{
    GPU_SESSION_NAME, KERNEL_SESSION_NAME, MAX_PIDS_FILTER, RENDER_SESSION_NAME, enable_kosm_provider,
    enable_render_provider, flush_session, lost_by, refresh_gpu_pid_filter, start_gpu_session,
    start_kernel_session, start_render_session, stop_leftover, stop_session,
};
use super::gpu_pids::update_alive;
use super::processes::{birth_or_arrival, creation, each_thread, image_path_of, modules_of};
use super::symbols::normalize_local_pe_path;
use crate::broker::windows::sys::join_within;
use crate::exec::control::{lock, try_lock_until};
use guesthouse_lens_capture::FrameFolder;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Diagnostics::Etw::{CONTROLTRACE_HANDLE, CloseTrace};

struct SharedHub {
    kernel_handle: CONTROLTRACE_HANDLE,
    gpu_handle: CONTROLTRACE_HANDLE,
    cpu_profiling: bool,
    stack_tracing_note: Option<String>,
    kernel_consumer: Consumer,
    gpu_consumer: Consumer,
    stopping: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    subscribers: Arc<Subscribers>,
    /// Active [`EtwLease`] count for this hub; mutated only under `SESSION_LIFECYCLE` + `HUB`
    /// and never touched by ETW consumer callbacks.
    active_leases: usize,
    /// The processes that graphics' events are captured of now (`None` forces a full re-apply).
    gpu_pids: Option<Vec<u32>>,
    render: io::Result<(CONTROLTRACE_HANDLE, Consumer)>,
    render_deep: Option<bool>,
    marker: Arc<Marker>,
}

// SAFETY: the handles are Windows' numbers for the sessions, which any thread may use.
unsafe impl Send for SharedHub {}

// Lock hierarchy (strict DAG, no cycles):
// - `SESSION_LIFECYCLE` -> `HUB` (never locks `GPU_FILTER`, `subscribers`, or per-run `RawCapture`,
//   so a stalled ETW callback holding `subscribers` can never block session startup, teardown, or shutdown).
// - `GPU_FILTER` -> `subscribers` -> per-run `RawCapture` (all dropped before `HUB`);
//   `GPU_FILTER` -> `HUB` (dropped before recording faults directly on snapshotted `RawCapture` handles);
//   `GPU_FILTER` -> per-run `RawCapture`.
// - ETW consumer callback threads only ever read-lock `subscribers`, and under it lock per-run `RawCapture` ->
//   the run's `tid_to_pid`, `live_vram_handles` or `live_kosm_handles`. Whoever holds one of those three locks
//   nothing else.
static SESSION_LIFECYCLE: Mutex<()> = Mutex::new(());
static HUB: Mutex<Option<SharedHub>> = Mutex::new(None);
static GPU_FILTER: Mutex<()> = Mutex::new(());
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// Short upper bound for joining consumer threads torn down after an aborted hub startup during shutdown.
const ABORT_CONSUMER_JOIN_BUDGET: Duration = Duration::from_millis(500);

fn stop_leftovers_by_name() {
    [KERNEL_SESSION_NAME, GPU_SESSION_NAME, RENDER_SESSION_NAME].into_iter().for_each(stop_leftover);
}

/// Synchronously stops what an agent left running that was ended by force, as Windows keeps ETW
/// sessions alive across process exit. Caller must hold the single-instance agent guard so these
/// session names belong exclusively to this process while cleanup runs.
pub fn stop_leftovers() {
    let _ = stop_leftovers_if_idle(
        &SESSION_LIFECYCLE,
        &HUB,
        || SHUTTING_DOWN.load(Ordering::SeqCst),
        stop_leftovers_by_name,
    );
}

/// Synchronously stops this agent's ETW sessions during shutdown fallback when detached Lens
/// captures did not finish draining before the process exits. Coordinates through `SESSION_LIFECYCLE`
/// and `HUB` so regular teardown and shutdown fallback never race on the same handles or session names.
/// Starts a single shared deadline immediately for both lock acquisition and consumer thread joins;
/// if `SESSION_LIFECYCLE` or `HUB` does not become free within `join_budget`, falls back directly to
/// stopping all sessions by name so shutdown never exceeds the caller's budget.
/// Caller must still hold the single-instance agent guard and retain it until process exit when
/// drain timed out, so no stalled capture thread can outlive guard release and stop a successor's
/// ETW sessions by name.
pub fn force_stop_sessions_sync(join_budget: Duration) {
    let deadline = Instant::now().checked_add(join_budget);
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    let consumers = if let Some(_lifecycle) = try_lock_until(&SESSION_LIFECYCLE, deadline) {
        if let Some(mut hub_guard) = try_lock_until(&HUB, deadline) {
            let hub = hub_guard.take();
            drop(hub_guard);
            let consumers = hub.map_or_else(Vec::new, |hub| hub.stop_sessions().1);
            // Safe while `SHUTTING_DOWN` is true: no new `EtwLease::acquire` can start another session.
            stop_leftovers_by_name();
            consumers
        } else {
            drop(_lifecycle);
            stop_leftovers_by_name();
            Vec::new()
        }
    } else {
        stop_leftovers_by_name();
        Vec::new()
    };
    join_consumers_until(consumers, deadline, join_budget);
}

fn join_consumers_until(
    consumers: Vec<JoinHandle<()>>,
    deadline: Option<Instant>,
    fallback_budget: Duration,
) {
    for handle in consumers {
        let remaining =
            deadline.map_or(fallback_budget, |until| until.saturating_duration_since(Instant::now()));
        let _ = join_within(handle, remaining);
    }
}

/// One run's part of the capture.
pub struct EtwLease {
    run_id: String,
    subscribers: Arc<Subscribers>,
    /// What the sessions had lost before this run.
    lost_before: (u32, u32),
    cpu_profiling: bool,
    stack_tracing_note: Option<String>,
    is_over: bool,
}

impl EtwLease {
    pub fn acquire(
        run_id: &str,
        started: u64,
        slow_frame_ms: f64,
        track_vram: bool,
        deep: bool,
        pids: &[u32],
    ) -> io::Result<Self> {
        // Prepare initial per-run state outside `SESSION_LIFECYCLE` and `HUB` so slow Win32 process
        // inspection never contends with lifecycle or shutdown paths.
        let mut run = Subscriber { track_vram, deep, ..Subscriber::default() };
        {
            let mut raw = lock(&run.raw);
            raw.started = started;
            for &pid in pids {
                raw.admit(pid, birth_or_arrival(pid), query_qpc(), query_qpc_freq());
            }
            if !pids.is_empty() {
                add_threads(&run.tid_to_pid, threads_of(&raw.pids));
            }
        }
        update_alive(&mut run.alive, pids);
        run.polled.extend(pids);
        if !pids.is_empty() {
            Looked::at(pids).add_to(&mut run);
        }

        let acquired = {
            let _lifecycle = lock(&SESSION_LIFECYCLE);
            ensure_hub_unless_shutting_down(
                &HUB,
                || SHUTTING_DOWN.load(Ordering::SeqCst),
                start_hub,
                |started| started.stop_sessions().1,
                |hub| {
                    let lost_before = hub.lost();
                    let cpu_profiling = hub.cpu_profiling;
                    let stack_tracing_note = hub.stack_tracing_note.clone();
                    let subscribers = Arc::clone(&hub.subscribers);
                    hub.active_leases += 1;
                    (subscribers, lost_before, cpu_profiling, stack_tracing_note)
                },
            )
        };
        let (subscribers, lost_before, cpu_profiling, stack_tracing_note) = match acquired {
            Ok(ready) => ready,
            Err((err, consumers, aborted_for_shutdown)) => {
                if !consumers.is_empty() {
                    if aborted_for_shutdown || SHUTTING_DOWN.load(Ordering::SeqCst) {
                        let deadline = Instant::now().checked_add(ABORT_CONSUMER_JOIN_BUDGET);
                        join_consumers_until(consumers, deadline, ABORT_CONSUMER_JOIN_BUDGET);
                    } else {
                        for thread in consumers {
                            let _ = thread.join();
                        }
                    }
                }
                return Err(err);
            }
        };
        // Build `Self` immediately after reserving `active_leases` so unwinding releases it via `Drop`.
        let lease = Self {
            run_id: run_id.to_owned(),
            subscribers,
            lost_before: (lost_before.events_lost, lost_before.buffers_lost),
            cpu_profiling,
            stack_tracing_note,
            is_over: false,
        };
        {
            let mut raw = lock(&run.raw);
            let freq = query_qpc_freq();
            raw.folder = FrameFolder::new(freq, slow_frame_ms, !cpu_profiling);
            raw.ways = super::etw_render::Ways::new(freq);
            if let Some(note) = &lease.stack_tracing_note {
                raw.record_etw_fault(note);
            }
            lost_before.report(&mut raw);
        }
        {
            let mut state = write(&lease.subscribers);
            if !state.faults.is_empty() {
                let mut raw = lock(&run.raw);
                for fault in &state.faults {
                    raw.record_etw_fault(fault);
                }
            }
            if let Some(error) = &state.render_error {
                lock(&run.raw).record_etw_note(error);
            }
            state.runs.insert(lease.run_id.clone(), run);
        }
        watch_render_for(&lease.subscribers);
        watch_gpu_for(&lease.subscribers);
        Ok(lease)
    }

    /// Whether CPU sample profiling (`EVENT_TRACE_FLAG_PROFILE`) is active on the shared kernel session.
    pub fn cpu_profiling(&self) -> bool {
        self.cpu_profiling
    }

    /// Optional note if `TraceSetInformation(TraceStackTracingInfo)` failed on session startup.
    pub fn stack_tracing_note(&self) -> Option<&str> {
        self.stack_tracing_note.as_deref()
    }

    /// Records a newly arrived process PID immediately so consumer-filtered kernel providers
    /// (`Guesthouse.Ruxnwddm.Kosm`) can capture early startup regions before the first periodic
    /// `update_pids` poll.
    pub fn note_new_pid(&mut self, pid: u32, born: u64) {
        // As in `update_pids`: no event waits for Windows, and the process gets known with its threads.
        let threads = threads_of(&HashSet::from([pid]));
        if let Some(run) = write(&self.subscribers).runs.get_mut(&self.run_id)
            && lock(&run.raw).admit(pid, born, query_qpc(), query_qpc_freq())
        {
            add_threads(&run.tid_to_pid, threads);
            if !run.alive.contains(&pid) {
                run.alive.push(pid);
            }
        }
        watch_gpu_for(&self.subscribers);
    }

    pub fn note_exit(&mut self, pid: u32, at: u64) {
        if let Some(run) = write(&self.subscribers).runs.get_mut(&self.run_id) {
            lock(&run.raw).retire(pid, at);
            run.alive.retain(|&p| p != pid);
        }
        watch_gpu_for(&self.subscribers);
    }

    /// Takes in the processes the command has now.
    pub fn update_pids(&mut self, pids: &[u32]) {
        let new: HashSet<u32> = match read(&self.subscribers).runs.get(&self.run_id) {
            Some(run) => {
                let raw = lock(&run.raw);
                pids.iter()
                    .copied()
                    .filter(|&pid| raw.needs_admission(pid, run.polled.contains(&pid)))
                    .collect()
            }
            None => HashSet::new(),
        };
        // Windows takes a while for this and for the modules, so no event has to wait for it. The processes and
        // their threads get known together, as a switch of threads only names the threads.
        let births: Vec<_> = new.iter().map(|&pid| (pid, creation(pid))).collect();
        let threads = if new.is_empty() { Vec::new() } else { threads_of(&new) };
        let mut unknown = Vec::new();
        if let Some(run) = write(&self.subscribers).runs.get_mut(&self.run_id) {
            let (now, freq) = (query_qpc(), query_qpc_freq());
            let mut raw = lock(&run.raw);
            raw.expire(now, freq);
            // The job's completion port is optional. Polls also bound the lifetime
            // of processes when the port or a departure notification was missed.
            for pid in run.polled.drain().filter(|pid| !pids.contains(pid)) {
                raw.retire(pid, now);
            }
            run.polled.extend(pids);
            for (pid, born) in births {
                raw.admit_snapshot(pid, born, now, freq);
            }
            update_alive(&mut run.alive, pids);
            run.alive.retain(|&pid| raw.owns(pid, now));
            unknown.extend(run.alive.iter().copied().filter(|pid| !run.has_modules_of.contains(pid)));
            add_threads(
                &run.tid_to_pid,
                threads.into_iter().filter(|&(_, pid)| raw.owns(pid, now)).collect(),
            );
        }
        if !unknown.is_empty() {
            let looked = Looked::at(&unknown);
            if let Some(run) = write(&self.subscribers).runs.get_mut(&self.run_id) {
                looked.add_to(run);
            }
        }
        watch_gpu_for(&self.subscribers);
    }

    /// Ends this run's part, and gives all that was kept of it.
    pub fn finish(mut self) -> RawCapture {
        let (raw, lost) = self.end();
        let mut raw = raw.unwrap_or_default();
        raw.finish();
        raw.drops.etw_events_lost = lost.events_lost.saturating_sub(self.lost_before.0);
        raw.drops.etw_buffers_lost = lost.buffers_lost.saturating_sub(self.lost_before.1);
        lost.report(&mut raw);
        raw
    }

    fn end(&mut self) -> (Option<RawCapture>, SessionLostQuery) {
        self.is_over = true;
        // Decrement `active_leases` and stop sessions (if last) strictly under `SESSION_LIFECYCLE`
        // and `HUB`, never locking `subscribers`, so a stalled ETW callback holding `subscribers`
        // can never block lifecycle calls or shutdown fallback.
        let (mut lost, consumers, drain) = {
            let _lifecycle = lock(&SESSION_LIFECYCLE);
            let mut hub_guard = lock(&HUB);
            let should_stop = match hub_guard.as_mut() {
                Some(hub) if Arc::ptr_eq(&hub.subscribers, &self.subscribers) => {
                    hub.active_leases = hub.active_leases.saturating_sub(1);
                    Some(hub.active_leases == 0)
                }
                _ => None,
            };
            match should_stop {
                Some(true) => {
                    let hub = hub_guard.take();
                    drop(hub_guard);
                    let (lost, consumers) = hub
                        .map_or_else(|| (SessionLostQuery::default(), Vec::new()), SharedHub::stop_sessions);
                    (lost, consumers, None)
                }
                Some(false) => {
                    let hub = hub_guard.as_ref().unwrap();
                    let drain = hub.begin_drain();
                    (hub.lost(), Vec::new(), Some((drain, hub.marker.clone())))
                }
                None => (SessionLostQuery::default(), Vec::new(), None),
            }
        };
        // Join stopped consumer threads outside `SESSION_LIFECYCLE` before removing `self.run_id`
        // so events flushed by `ControlTraceW(STOP)` still land in this capture.
        for thread in consumers {
            let _ = thread.join();
        }
        let still_active = drain.is_some();
        if let Some((drain, marker)) = drain {
            // No lifecycle, filter, hub or subscriber lock during the wait
            // or while advancing the clocks on otherwise idle processors.
            drain.wait(&mut lost, |pending, every_cpu| {
                marker.write(pending, every_cpu);
                // The last other lease may already have stopped the hub.
                // Never use a saved handle against a successor session.
                if let Ok(guard) = HUB.try_lock()
                    && let Some(hub) = guard.as_ref()
                    && Arc::ptr_eq(&hub.subscribers, &self.subscribers)
                    && !SHUTTING_DOWN.load(Ordering::SeqCst)
                {
                    for &stream in pending {
                        if let Some((handle, _)) = hub.session(stream) {
                            let _ = flush_session(stream.name(), handle);
                        }
                    }
                }
            });
        }
        let run = write(&self.subscribers).runs.remove(&self.run_id);
        if still_active {
            watch_render_for(&self.subscribers);
            // The remaining active leases get the filter slots this run freed.
            watch_gpu_for(&self.subscribers);
        } else {
            // Synchronize with any in-flight `watch_gpu_for` that snapshotted this run's
            // `RawCapture` before `remove` so its fault attribution completes before unwrap.
            drop(lock(&GPU_FILTER));
        }
        (run.map(|run| take_raw_capture(run.raw)), lost)
    }
}

fn take_raw_capture(raw: Arc<Mutex<RawCapture>>) -> RawCapture {
    match Arc::try_unwrap(raw) {
        Ok(mutex) => mutex.into_inner().unwrap_or_else(PoisonError::into_inner),
        Err(shared) => std::mem::take(&mut *lock(&shared)),
    }
}

impl Drop for EtwLease {
    fn drop(&mut self) {
        if !self.is_over {
            self.end();
        }
    }
}

/// The sessions are shared. Turn the frame keyword off again as soon as the
/// last deep run ends. An absent provider leaves DXGI and the kernel alone.
fn watch_render_for(subscribers: &Arc<Subscribers>) {
    let _filter = lock(&GPU_FILTER);
    let deep = read(subscribers).runs.values().any(|run| run.deep);
    let mut guard = lock(&HUB);
    if !SHUTTING_DOWN.load(Ordering::SeqCst)
        && let Some(hub) = guard.as_mut()
        && Arc::ptr_eq(&hub.subscribers, subscribers)
        && let Ok((handle, _)) = &hub.render
        && hub.render_deep != Some(deep)
    {
        if enable_render_provider(*handle, deep) {
            hub.render_deep = Some(deep);
        } else {
            hub.render_deep = None;
            drop(guard);
            drop(_filter);
            for run in read(subscribers).runs.values() {
                lock(&run.raw).record_etw_note("Windows could not enable the user-mode driver events");
            }
        }
    }
}

/// Has the graphics' events captured of the processes that run now, if those are others than before.
/// Serializes PID selection with GPU filter updates via `GPU_FILTER` without ever locking
/// `subscribers` while holding `SESSION_LIFECYCLE` or `HUB`, and attributes `EnableTraceEx2`
/// failures directly to the exact captures snapshotted for that update.
fn watch_gpu_for(subscribers: &Arc<Subscribers>) {
    refresh_gpu_filter_serialized(
        &GPU_FILTER,
        || {
            let state = read(subscribers);
            snapshot_gpu_filter_targets(
                state.runs.values().map(|run| (run.alive.as_slice(), &run.raw)),
                MAX_PIDS_FILTER,
            )
        },
        |chosen| {
            // Apply without holding `subscribers`, as Windows may wait for in-flight events.
            let mut hub = lock(&HUB);
            if SHUTTING_DOWN.load(Ordering::SeqCst) {
                return Ok(());
            }
            match hub.as_mut() {
                Some(hub) if Arc::ptr_eq(&hub.subscribers, subscribers) => {
                    apply_gpu_filter_update(&mut hub.gpu_pids, chosen, |pids| {
                        refresh_gpu_pid_filter(hub.gpu_handle, pids)
                    })
                    .map(|_| ())
                }
                _ => Ok(()),
            }
        },
    );
}

impl SharedHub {
    fn session(&self, stream: Stream) -> Option<(CONTROLTRACE_HANDLE, &Consumer)> {
        match stream {
            Stream::Render => self.render.as_ref().ok().map(|(h, c)| (*h, c)),
            Stream::Gpu => Some((self.gpu_handle, &self.gpu_consumer)),
            Stream::Kernel => Some((self.kernel_handle, &self.kernel_consumer)),
        }
    }

    fn begin_drain(&self) -> Drain {
        let mut drain = Drain::new();
        for stream in [Stream::Render, Stream::Gpu, Stream::Kernel] {
            let Some((handle, consumer)) = self.session(stream) else { continue };
            // Move existing records to the consumer before stamping the
            // boundary. A later callback confirms delivery, even if a flush
            // has to be retried. The kernel supplies its own later events.
            let _ = flush_session(stream.name(), handle);
            let marked = self.marker.enabled(stream);
            drain.watch(stream, &consumer.progress, query_qpc(), marked);
            if marked {
                self.marker.write(&[stream], false);
            }
            let _ = flush_session(stream.name(), handle);
        }
        drain
    }

    fn lost(&self) -> SessionLostQuery {
        let mut lost = combine_session_lost(
            KERNEL_SESSION_NAME,
            lost_by(KERNEL_SESSION_NAME, self.kernel_handle),
            GPU_SESSION_NAME,
            lost_by(GPU_SESSION_NAME, self.gpu_handle),
            "query",
        );
        match &self.render {
            Ok((handle, _)) => {
                lost.include_optional(RENDER_SESSION_NAME, lost_by(RENDER_SESSION_NAME, *handle), "query")
            }
            Err(e) => lost.notes.push(format!("Windows could not capture driver events ({e})")),
        }
        lost
    }

    /// Stops the ETW sessions and closes their consumer trace handles without blocking on consumer
    /// thread teardown. Callers join the returned handles after releasing `SESSION_LIFECYCLE`.
    fn stop_sessions(self) -> (SessionLostQuery, Vec<JoinHandle<()>>) {
        self.stopping.store(true, Ordering::SeqCst);
        let mut lost = combine_session_lost(
            KERNEL_SESSION_NAME,
            stop_session(KERNEL_SESSION_NAME, self.kernel_handle),
            GPU_SESSION_NAME,
            stop_session(GPU_SESSION_NAME, self.gpu_handle),
            "stop",
        );
        if let Ok((handle, consumer)) = self.render {
            lost.include_optional(RENDER_SESSION_NAME, stop_session(RENDER_SESSION_NAME, handle), "stop");
            // SAFETY: this is the only close of this session's consumer.
            unsafe { CloseTrace(consumer.handle) };
        }
        // SAFETY: both were opened with the sessions and are closed once. That ends their threads.
        unsafe {
            CloseTrace(self.kernel_consumer.handle);
            CloseTrace(self.gpu_consumer.handle);
        }
        (lost, self.threads)
    }
}

fn start_hub() -> Result<SharedHub, (io::Error, Option<JoinHandle<()>>)> {
    let is_shutting_down = || SHUTTING_DOWN.load(Ordering::SeqCst);
    let kernel = start_kernel_session(is_shutting_down).map_err(|err| (err, None))?;
    let kernel_handle = kernel.handle;
    let stop_kernel = || {
        let _ = stop_session(KERNEL_SESSION_NAME, kernel_handle);
    };
    if is_shutting_down() {
        stop_kernel();
        return Err((shutting_down_error(), None));
    }
    let gpu_handle = start_gpu_session(is_shutting_down).map_err(|err| {
        stop_kernel();
        (err, None)
    })?;
    let stop_both = || {
        stop_kernel();
        let _ = stop_session(GPU_SESSION_NAME, gpu_handle);
    };
    if is_shutting_down() {
        stop_both();
        return Err((shutting_down_error(), None));
    }
    // Optional kernel provider for Kosmodrom shared regions; never fails or blinds a run when
    // absent or on machines without `ruxnwddm.sys`.
    let _ = enable_kosm_provider(gpu_handle);
    let subscribers = Arc::new(Subscribers::default());
    let stopping = Arc::new(AtomicBool::new(false));
    let (kernel_consumer, kernel_thread) =
        spawn_consumer(KERNEL_SESSION_NAME, Arc::clone(&subscribers), Arc::clone(&stopping)).map_err(
            |err| {
                stop_both();
                (err, None)
            },
        )?;
    if is_shutting_down() {
        stopping.store(true, Ordering::SeqCst);
        stop_both();
        // SAFETY: it was just opened, and is closed once. That ends its thread.
        unsafe { CloseTrace(kernel_consumer.handle) };
        return Err((shutting_down_error(), Some(kernel_thread)));
    }
    match spawn_consumer(GPU_SESSION_NAME, Arc::clone(&subscribers), Arc::clone(&stopping)) {
        Ok((gpu_consumer, gpu_thread)) => {
            let mut threads = vec![kernel_thread, gpu_thread];
            let render = start_render_session(is_shutting_down).and_then(|handle| {
                let consumer =
                    spawn_consumer(RENDER_SESSION_NAME, Arc::clone(&subscribers), Arc::clone(&stopping))
                        .inspect_err(|_| {
                            let _ = stop_session(RENDER_SESSION_NAME, handle);
                        })?;
                threads.push(consumer.1);
                Ok((handle, consumer.0))
            });
            let marker = Arc::new(Marker::new(render.as_ref().ok().map(|(h, _)| *h), gpu_handle));
            Ok(SharedHub {
                marker,
                render,
                kernel_handle,
                gpu_handle,
                cpu_profiling: kernel.cpu_profiling,
                stack_tracing_note: kernel.stack_tracing_note,
                kernel_consumer,
                gpu_consumer,
                stopping,
                threads,
                subscribers,
                active_leases: 0,
                gpu_pids: None,
                render_deep: None,
            })
        }
        Err(error) => {
            stopping.store(true, Ordering::SeqCst);
            stop_both();
            // SAFETY: it was just opened, and is closed once. That ends its thread.
            unsafe { CloseTrace(kernel_consumer.handle) };
            Err((error, Some(kernel_thread)))
        }
    }
}

/// What Windows says of the modules of some processes.
struct Looked {
    modules: Vec<RawModule>,
    /// Those whose modules have whole paths. The others are asked about again.
    known: Vec<u32>,
    images: Vec<(u32, String)>,
}

impl Looked {
    fn at(pids: &[u32]) -> Self {
        let mut looked = Self { modules: Vec::new(), known: Vec::new(), images: Vec::new() };
        for &pid in pids {
            let modules = modules_of(pid);
            if modules.iter().any(|(_, _, path)| normalize_local_pe_path(path).is_some()) {
                looked.known.push(pid);
            } else if let Some(path) = image_path_of(pid).and_then(|path| normalize_local_pe_path(&path)) {
                looked.images.push((pid, path));
            }
            let modules = modules.into_iter().map(|(base, size, path)| RawModule { pid, base, size, path });
            looked.modules.extend(modules);
        }
        looked
    }

    fn add_to(self, run: &mut Subscriber) {
        run.has_modules_of.extend(self.known);
        let mut raw = lock(&run.raw);
        for (pid, path) in self.images {
            raw.image_paths.entry(pid).or_insert(path);
        }
        let room = MAX_MODULES.saturating_sub(raw.modules.len());
        raw.modules.extend(self.modules.into_iter().take(room));
    }
}

/// The threads these processes have now, and whose each is, as Windows' events only say it of new ones.
fn threads_of(pids: &HashSet<u32>) -> Vec<(u32, u32)> {
    let mut threads = Vec::new();
    each_thread(|thread, process| {
        if thread != 0 && pids.contains(&process) && threads.len() < MAX_TID_MAP {
            threads.push((thread, process));
        }
    });
    threads
}

fn add_threads(tid_to_pid: &Mutex<HashMap<u32, u32>>, threads: Vec<(u32, u32)>) {
    let mut known = lock(tid_to_pid);
    let room = MAX_TID_MAP.saturating_sub(known.len());
    known.extend(threads.into_iter().take(room));
}
