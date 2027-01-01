// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! L0 host-GPU telemetry for `guesthouse-pvg-host`, turned on either permanently (`lens-events on` /
//! `GUESTHOUSE_LENS_EVENTS=1`) or on demand by `exec --lens` through `<run_dir>/lens-ask`.
//!
//! `lens-events.jsonl`, `lens-events.1.jsonl`, `lens-ask`, and `lens-gpu.bin` are opened strictly
//! before Seatbelt locks down file opens, while the single background flusher thread
//! (`"pvg-lens-log"`) is spawned strictly after Seatbelt entry. When neither `lens-events on` nor
//! an active `lens-ask` lease is present, the session stays quiet: every instrumentation call is a
//! single relaxed atomic load with no clock read, lock, or allocation, and the flusher only polls
//! `lens-ask` via one 544-byte `pread` every 100 ms.

mod kosm_log;
mod monitor;

use crate::display::ShownSurface;
use crate::guest_memory::GuestMemory;
use crate::own::{self, MetalMemoryStats};
use guesthouse_helper_mac::environment;
use guesthouse_helper_mac::lens_ask::{AskDepth, LensAskHost, LensGpuWriter};
use guesthouse_helper_mac::lens_log::{
    DEFAULT_MAX_FILE_BYTES, LensEvent, LensLog, PipelineCounts, StampedEvent, monotonic_raw_ns,
};
use kosm_log::{
    is_kosm_host_fault_error, parse_ctx_id, parse_paren_code, parse_refused_error_code,
    parse_refused_pipeline,
};
pub(crate) use monitor::KOSM_CTX_HEADER_SIZE;
use monitor::KosmFaultMonitor;
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Maximum buffered events retained in memory between flushes; oldest entries are dropped when full.
pub const LENS_EVENT_BUFFER_CAP: usize = 2048;

const VRAM_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// Poll `<run_dir>/lens-ask` at most 10 times a second while idle, and faster while a lease is
/// active so end-of-command flush handshakes complete promptly.
const ASK_POLL_INTERVAL: Duration = Duration::from_millis(100);
const ASK_POLL_INTERVAL_ACTIVE: Duration = Duration::from_millis(25);
const FLUSH_BATCH_BUDGET: Duration = Duration::from_millis(250);
const SHUTDOWN_DRAIN_BUDGET: Duration = Duration::from_millis(500);
const KOSM_HOST_LOG_ERROR: i32 = 0;
const KOSM_HOST_LOG_WARN: i32 = 1;

/// Asks the Kosmodrom dylib what became of the guest's pipelines so far.
type PipelineReader = Box<dyn Fn() -> PipelineCounts + Send>;

/// What is known of the guest's pipelines, and who to ask while the dylib runs.
#[derive(Default)]
struct Pipelines {
    reader: Option<PipelineReader>,
    last: PipelineCounts,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AskTarget {
    depth: AskDepth,
    pid: u32,
    seq: u64,
}

struct RingState {
    queue: VecDeque<StampedEvent>,
    stop: bool,
}

struct LensInner {
    state: Mutex<RingState>,
    wake: Condvar,
    /// True whenever events should be recorded (`always_on` or an active `lens-ask` lease).
    recording: AtomicBool,
    /// True while Kosmodrom's `LensDrainer` owns GPU row draining and `ack_ask_seq` updates.
    drainer_attached: AtomicBool,
    active: AtomicBool,
    hostmem_bytes: AtomicU64,
    counter_offset: AtomicI64,
    counter_offset_known: AtomicBool,
    kosm_attached: AtomicBool,
    kosm_monitor: Mutex<KosmFaultMonitor>,
    pipelines: Mutex<Pipelines>,
    ask_state: Mutex<AskTarget>,
    ask_wake: Condvar,
    gpu_ring: Option<Arc<Mutex<LensGpuWriter>>>,
}

impl LensInner {
    fn new(always_on: bool, gpu_ring: Option<LensGpuWriter>) -> Self {
        Self {
            state: Mutex::new(RingState {
                queue: VecDeque::with_capacity(LENS_EVENT_BUFFER_CAP),
                stop: false,
            }),
            wake: Condvar::new(),
            recording: AtomicBool::new(always_on),
            drainer_attached: AtomicBool::new(false),
            active: AtomicBool::new(false),
            hostmem_bytes: AtomicU64::new(0),
            counter_offset: AtomicI64::new(0),
            counter_offset_known: AtomicBool::new(false),
            kosm_attached: AtomicBool::new(false),
            kosm_monitor: Mutex::new(KosmFaultMonitor::new()),
            pipelines: Mutex::new(Pipelines::default()),
            ask_state: Mutex::new(AskTarget::default()),
            ask_wake: Condvar::new(),
            gpu_ring: gpu_ring.map(|w| Arc::new(Mutex::new(w))),
        }
    }

    fn is_recording(&self) -> bool {
        self.recording.load(Ordering::Relaxed)
    }

    fn counter_offset(&self) -> Option<i64> {
        self.counter_offset_known.load(Ordering::Acquire).then(|| self.counter_offset.load(Ordering::Relaxed))
    }

    fn write_gpu_batch_with_ack(
        &self,
        depth: u32,
        lost_total: u64,
        rows: &[guesthouse_helper_mac::lens_ask::KosmLensRow],
        ack_ask_seq: u64,
    ) {
        let Some(ring) = &self.gpu_ring else { return };
        let (mach_ns, wall_ns) = guesthouse_helper_mac::lens_ask::mach_and_wall_now_ns();
        let (timebase_numer, timebase_denom) = guesthouse_helper_mac::lens_ask::mach_timebase();
        let (counter_offset, flags) = match self.counter_offset() {
            Some(off) => (off, guesthouse_helper_mac::lens_ask::CLOCK_FLAG_HAS_COUNTER_OFFSET),
            None => (0, 0),
        };
        let clock = guesthouse_helper_mac::lens_ask::ClockLine {
            mach_ns,
            wall_ns,
            counter_offset,
            lost_total,
            helper_pid: std::process::id(),
            timebase_numer,
            timebase_denom,
            depth,
            flags,
        };
        let mut writer = ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = writer.write_batch_with_ack(clock, rows, ack_ask_seq);
    }

    fn set_drainer_attached(&self, ready: bool) {
        self.drainer_attached.store(ready, Ordering::Release);
        if let Some(ring) = &self.gpu_ring {
            let mut writer = ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = writer.set_kosm_ready(ready);
        }
    }

    fn publish_ask_target(&self, depth: AskDepth, pid: u32, seq: u64) {
        let target = AskTarget { depth, pid, seq };
        let mut guard = self.ask_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if *guard != target {
            *guard = target;
            self.ask_wake.notify_all();
        }
    }

    fn sync_kosm_baseline(&self) {
        if !self.kosm_attached.load(Ordering::Acquire) {
            return;
        }
        let mut monitor = self.kosm_monitor.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        monitor.sync_baseline();
    }

    /// Captures the current pipeline counts as the pre-command baseline (updating `last` so
    /// subsequent polls emit only changes) and returns it for immediate baseline logging.
    fn baseline_pipelines(&self) -> Option<PipelineCounts> {
        let mut pipelines = self.pipelines.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let reader = pipelines.reader.as_ref()?;
        let counts = reader();
        pipelines.last = counts;
        Some(counts)
    }

    fn push(&self, stamped: StampedEvent) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.queue.len() >= LENS_EVENT_BUFFER_CAP {
            let _ = state.queue.pop_front();
        }
        state.queue.push_back(stamped);
        self.active.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    fn drain_all(&self) -> Vec<StampedEvent> {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.queue.drain(..).collect()
    }

    fn poll_kosm_faults(&self) {
        if !self.is_recording() || !self.kosm_attached.load(Ordering::Acquire) {
            return;
        }
        let mut events = Vec::new();
        {
            let mut monitor = self.kosm_monitor.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            monitor.poll(|event| events.push(event));
        }
        for event in events {
            self.push(StampedEvent::now(event));
        }
    }

    /// Records the guest's pipelines if anything became of one since the last time.
    fn poll_pipelines(&self) {
        if !self.is_recording() {
            return;
        }
        let counts = {
            let mut pipelines = self.pipelines.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(reader) = &pipelines.reader else { return };
            let counts = reader();
            if counts == pipelines.last {
                return;
            }
            pipelines.last = counts;
            counts
        };
        self.push(StampedEvent::now(LensEvent::GpuPipelines(counts)));
    }
}

/// Cheaply cloneable producer handle for recording L0 Lens telemetry events.
#[derive(Clone, Default)]
pub struct LensHandle(Option<Arc<LensInner>>);

impl LensHandle {
    pub fn disabled() -> Self {
        Self(None)
    }

    /// True whenever a pre-opened Lens session exists (even while currently quiet), so rare setup
    /// hooks stay attached and work immediately when `lens-ask` activates Lens without a restart.
    pub fn has_session(&self) -> bool {
        self.0.is_some()
    }

    /// True only when telemetry should actually be recorded right now.
    /// Zero-overhead when disabled or quiet: at most one relaxed atomic load.
    pub fn is_enabled(&self) -> bool {
        self.0.as_ref().is_some_and(|inner| inner.is_recording())
    }

    /// Stamps and buffers `make_event()` if telemetry is currently recording.
    /// Zero-overhead when disabled or quiet: no clock read, allocation, or lock.
    pub fn record(&self, make_event: impl FnOnce() -> LensEvent) {
        let Some(inner) = &self.0 else {
            return;
        };
        if !inner.is_recording() {
            return;
        }
        inner.push(StampedEvent::now(make_event()));
    }

    /// Updates the reported BAR 2 hostmem aperture size in bytes and marks the session active.
    pub fn set_hostmem_bytes(&self, bytes: u64) {
        let Some(inner) = &self.0 else {
            return;
        };
        inner.hostmem_bytes.store(bytes, Ordering::Relaxed);
        if inner.is_recording() {
            inner.active.store(true, Ordering::Release);
        }
    }

    /// Records the latest host-to-guest counter offset (`Mac counter - guest CNTVCT_EL0`) from
    /// QEMU/VMM's `CLOCK` message for `lens-gpu.bin` clock lines.
    pub(crate) fn set_counter_offset(&self, counter_offset: i64) {
        let Some(inner) = &self.0 else {
            return;
        };
        inner.counter_offset.store(counter_offset, Ordering::Relaxed);
        inner.counter_offset_known.store(true, Ordering::Release);
        inner.ask_wake.notify_all();
    }

    /// Whether a `lens-gpu.bin` ring writer was pre-opened for this session.
    pub(crate) fn has_gpu_ring(&self) -> bool {
        self.0.as_ref().is_some_and(|inner| inner.gpu_ring.is_some())
    }

    pub(crate) fn counter_offset(&self) -> Option<i64> {
        self.0.as_ref().and_then(|inner| inner.counter_offset())
    }

    pub(crate) fn set_drainer_attached(&self, ready: bool) {
        if let Some(inner) = &self.0 {
            inner.set_drainer_attached(ready);
        }
    }

    pub(crate) fn current_ask(&self) -> (u32, u32, u64) {
        let Some(inner) = &self.0 else {
            return (0, 0, 0);
        };
        let guard = inner.ask_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (guard.depth.as_kosm_level(), guard.pid, guard.seq)
    }

    pub(crate) fn notify_ask_wake(&self) {
        let Some(inner) = &self.0 else {
            return;
        };
        let _guard = inner.ask_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.ask_wake.notify_all();
    }

    pub(crate) fn wait_ask_change(&self, stop: &AtomicBool, cur_level: u32, cur_pid: u32, cur_seq: u64) {
        let Some(inner) = &self.0 else {
            return;
        };
        let mut guard = inner.ask_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while !stop.load(Ordering::Acquire)
            && (guard.depth.as_kosm_level(), guard.pid, guard.seq) == (cur_level, cur_pid, cur_seq)
        {
            guard = inner.ask_wake.wait(guard).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub(crate) fn wait_ask_timeout(
        &self,
        stop: &AtomicBool,
        cur_level: u32,
        cur_pid: u32,
        cur_seq: u64,
        timeout: Duration,
    ) {
        let Some(inner) = &self.0 else {
            return;
        };
        let guard = inner.ask_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if stop.load(Ordering::Acquire)
            || (guard.depth.as_kosm_level(), guard.pid, guard.seq) != (cur_level, cur_pid, cur_seq)
        {
            return;
        }
        let _ = inner.ask_wake.wait_timeout(guard, timeout);
    }

    pub(crate) fn write_gpu_batch_with_ack(
        &self,
        depth: u32,
        lost_total: u64,
        rows: &[guesthouse_helper_mac::lens_ask::KosmLensRow],
        ack_ask_seq: u64,
    ) {
        let Some(inner) = &self.0 else {
            return;
        };
        inner.write_gpu_batch_with_ack(depth, lost_total, rows, ack_ask_seq);
    }

    #[cfg(test)]
    pub(crate) fn set_ask_for_test(&self, depth: AskDepth, pid: u32) {
        if let Some(inner) = &self.0 {
            inner.recording.store(!matches!(depth, AskDepth::Off), Ordering::Release);
            let next_seq =
                inner.ask_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).seq.saturating_add(1);
            inner.publish_ask_target(depth, pid, next_seq);
        }
    }

    /// Attaches the Kosmodrom kernel block window for passive guest Metal fault monitoring.
    pub(crate) fn attach_kosm_kernel_block(&self, memory: &GuestMemory, gpa: u64, size: u64) {
        let Some(inner) = &self.0 else {
            return;
        };
        let attached = inner
            .kosm_monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .attach(memory, gpa, size);
        inner.kosm_attached.store(attached, Ordering::Release);
    }

    /// Observes a guest context-block mapping from `libkosm_host`'s `map` callback.
    pub(crate) fn observe_kosm_ctx_map(&self, memory: &GuestMemory, ctx: u32, gpa: u64, size: u64) {
        let Some(inner) = &self.0 else {
            return;
        };
        let mut monitor = inner.kosm_monitor.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = monitor.observe_ctx_map(memory, ctx, gpa, size);
    }

    /// Polls the attached Kosmodrom kernel block for newly lost guest contexts.
    pub(crate) fn poll_kosm_faults(&self) {
        let Some(inner) = &self.0 else {
            return;
        };
        inner.poll_kosm_faults();
    }

    /// From now on `reader` is asked once a second while recording. It may only be called until
    /// [`Self::detach_pipelines`].
    pub(crate) fn attach_pipelines(&self, reader: impl Fn() -> PipelineCounts + Send + 'static) {
        let Some(inner) = &self.0 else {
            return;
        };
        let fresh = Pipelines { reader: Some(Box::new(reader)), last: PipelineCounts::default() };
        *inner.pipelines.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = fresh;
    }

    /// Asks the reader once more (when recording) and lets go of it, so the dylib may stop after this.
    pub(crate) fn detach_pipelines(&self) {
        let Some(inner) = &self.0 else {
            return;
        };
        inner.poll_pipelines();
        inner.pipelines.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).reader = None;
    }

    /// Detaches the Kosmodrom kernel block and drops all cached context-header windows.
    pub(crate) fn detach_kosm(&self) {
        let Some(inner) = &self.0 else {
            return;
        };
        inner.kosm_attached.store(false, Ordering::Release);
        inner.kosm_monitor.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).detach();
    }

    /// Records a completed host scanout presentation (`gpu.present`, `layer = "frame_done"`).
    #[allow(clippy::too_many_arguments)]
    pub fn record_frame_done(
        &self,
        seq: u64,
        present_time: u64,
        slot: i32,
        width: u32,
        height: u32,
        zero_copy: bool,
        gpu_ns: Option<u64>,
    ) {
        self.record(|| LensEvent::GpuPresent {
            seq,
            present_time,
            slot: u32::try_from(slot).ok(),
            width,
            height,
            zero_copy,
            gpu_ns,
        });
    }

    /// Records a completed frame presentation at the current host monotonic timestamp
    /// (`CLOCK_MONOTONIC_RAW` nanoseconds). Does not read the clock when disabled.
    pub(crate) fn present_now(
        &self,
        seq: u64,
        slot: i32,
        surface: ShownSurface,
        zero_copy: bool,
        gpu_ns: Option<u64>,
    ) {
        if !self.is_enabled() {
            return;
        }
        self.record_frame_done(
            seq,
            monotonic_raw_ns(),
            slot,
            surface.width,
            surface.height,
            zero_copy,
            gpu_ns,
        );
    }

    pub(crate) fn record_fault(
        &self,
        space: Option<u64>,
        stopped: bool,
        reason: &'static str,
        code: Option<i64>,
    ) {
        self.record(|| LensEvent::GpuFault { space, stopped, reason, code });
    }

    pub(crate) fn record_queue_stall(
        &self,
        queue: Option<u32>,
        fence_value: Option<u64>,
        reason: &'static str,
        slot: Option<u32>,
        timeout_ms: Option<u64>,
    ) {
        self.record(|| LensEvent::GpuQueueStall {
            space: None,
            queue,
            fence_value,
            reason,
            slot,
            timeout_ms,
        });
    }

    /// Classifies and records a failed Metal export command buffer completion.
    /// `wait_fence` is the producer shared-event wait value when the command buffer waited on one,
    /// or `None` when no producer wait fence was attached (distinct from display `show_seq`).
    pub fn record_metal_failure(&self, wait_fence: Option<u64>, slot: Option<i32>, error_code: i32) {
        if !self.is_enabled() {
            return;
        }
        match error_code {
            own::MTL_ERR_TIMEOUT => self.record(|| LensEvent::GpuQueueStall {
                space: None,
                queue: Some(0),
                fence_value: wait_fence.filter(|&v| v > 0),
                reason: "metal_command_buffer_timeout",
                slot: slot.and_then(|s| u32::try_from(s).ok()),
                timeout_ms: None,
            }),
            own::MTL_ERR_OUT_OF_MEMORY => self.record(|| LensEvent::GpuFault {
                space: None,
                stopped: false,
                reason: "metal_out_of_memory",
                code: Some(i64::from(error_code)),
            }),
            own::MTL_ERR_DEVICE_REMOVED => self.record(|| LensEvent::GpuFault {
                space: None,
                stopped: true,
                reason: "metal_device_removed",
                code: Some(i64::from(error_code)),
            }),
            own::MTL_ERR_PAGE_FAULT => self.record(|| LensEvent::GpuFault {
                space: None,
                stopped: false,
                reason: "metal_page_fault",
                code: Some(i64::from(error_code)),
            }),
            own::MTL_ERR_BLACKLISTED => self.record(|| LensEvent::GpuFault {
                space: None,
                stopped: true,
                reason: "metal_blacklisted",
                code: Some(i64::from(error_code)),
            }),
            _ => self.record(|| LensEvent::GpuFault {
                space: None,
                stopped: false,
                reason: "metal_command_buffer_error",
                code: Some(i64::from(error_code)),
            }),
        }
    }

    /// Records a failed export slot allocation as a `gpu.fault` event.
    pub fn record_slot_alloc_failed(&self) {
        self.record_fault(None, false, "export_slot_alloc_failed", None);
    }

    /// Classifies and records actionable error/warning lines emitted by `libkosm_host.dylib`.
    pub fn record_kosm_log(&self, level: i32, line: &str) {
        if !self.is_enabled() {
            return;
        }
        // First, as what follows is Metal's word on a shader, in which the guest can have any name.
        if level == KOSM_HOST_LOG_WARN
            && let Some((what, detail)) = parse_refused_pipeline(line)
        {
            self.record(|| LensEvent::GpuPipelineRefused {
                what: what.to_owned(),
                detail: detail.to_owned(),
            });
            return;
        }
        let space = parse_ctx_id(line);
        if matches!(level, KOSM_HOST_LOG_ERROR | KOSM_HOST_LOG_WARN) && line.contains("vkQueueSubmit failed")
        {
            let code = parse_paren_code(line, "vkQueueSubmit failed (");
            self.record_fault(space, false, "vk_queue_submit_failed", code);
            return;
        }
        match level {
            KOSM_HOST_LOG_ERROR => {
                if line.contains("out of memory") {
                    self.record(|| LensEvent::GpuFault {
                        space,
                        stopped: false,
                        reason: "kosm_out_of_memory",
                        code: None,
                    });
                } else if line.contains("no Metal") {
                    self.record(|| LensEvent::GpuFault {
                        space: None,
                        stopped: true,
                        reason: "metal_device_unavailable",
                        code: None,
                    });
                } else if is_kosm_host_fault_error(line) {
                    self.record(|| LensEvent::GpuFault {
                        space,
                        stopped: false,
                        reason: "kosm_host_error",
                        code: None,
                    });
                }
            }
            KOSM_HOST_LOG_WARN => {
                if line.contains("): refused, error ") {
                    let code = parse_refused_error_code(line);
                    self.record(|| LensEvent::GpuFault {
                        space,
                        stopped: false,
                        reason: "kosm_context_refused",
                        code,
                    });
                } else if line.contains("still running ")
                    && line.contains("after")
                    && (line.contains("close") || line.contains("callbacks") || line.contains("commits"))
                {
                    self.record(|| LensEvent::GpuQueueStall {
                        space,
                        queue: None,
                        fence_value: None,
                        reason: "kosm_close_timeout",
                        slot: None,
                        timeout_ms: None,
                    });
                }
            }
            _ => {}
        }
    }
}

/// Owns the pre-opened `LensLog`, `LensAskHost`, and `LensGpuWriter` descriptors and background
/// flusher thread for one VM session.
///
/// Dropping `LensSession` signals the flusher thread to drain and exit (or drains directly if
/// [`Self::start_flusher`] was never called) so all buffered events are flushed cleanly.
pub struct LensSession {
    inner: Arc<LensInner>,
    log: Arc<Mutex<Option<LensLog>>>,
    ask: Arc<Mutex<Option<LensAskHost>>>,
    always_on: bool,
    flusher: Option<JoinHandle<()>>,
}

impl LensSession {
    /// Opens `<run_dir>/lens-events.jsonl`, `lens-events.1.jsonl`, `lens-ask`, and `lens-gpu.bin`
    /// strictly before Seatbelt. When `always_on` is `false`, the session stays quiet until a CLI
    /// registers a lease in `lens-ask`.
    pub fn open_for_run(run_dir: &Path, vm_name: &str, always_on: bool) -> io::Result<Self> {
        let log = LensLog::open(run_dir, vm_name, DEFAULT_MAX_FILE_BYTES)?;
        let ask = LensAskHost::open(run_dir, always_on)?;
        let gpu_ring = LensGpuWriter::open(run_dir)?;
        let initial = ask.poll();
        let inner = Arc::new(LensInner::new(initial.wants_events(), Some(gpu_ring)));
        inner.publish_ask_target(initial.depth, initial.pid, initial.seq);
        Ok(Self {
            inner,
            log: Arc::new(Mutex::new(Some(log))),
            ask: Arc::new(Mutex::new(Some(ask))),
            always_on,
            flusher: None,
        })
    }

    /// Opens `<run_dir>/lens-events.jsonl`, `lens-events.1.jsonl`, `lens-ask`, and `lens-gpu.bin`
    /// with an explicit `lens-gpu.bin` ring capacity (for tests).
    #[cfg(test)]
    pub(crate) fn open_for_gpu_ring_test(
        run_dir: &Path,
        vm_name: &str,
        always_on: bool,
        ring_capacity: u64,
    ) -> io::Result<Self> {
        let log = LensLog::open(run_dir, vm_name, DEFAULT_MAX_FILE_BYTES)?;
        let ask = LensAskHost::open(run_dir, always_on)?;
        let gpu_ring = LensGpuWriter::open_with_capacity(run_dir, ring_capacity)?;
        let initial = ask.poll();
        let inner = Arc::new(LensInner::new(initial.wants_events(), Some(gpu_ring)));
        inner.publish_ask_target(initial.depth, initial.pid, initial.seq);
        Ok(Self {
            inner,
            log: Arc::new(Mutex::new(Some(log))),
            ask: Arc::new(Mutex::new(Some(ask))),
            always_on,
            flusher: None,
        })
    }

    /// Opens `<run_dir>/lens-events.jsonl` if `GUESTHOUSE_LENS_EVENTS=1`.
    /// Kept for tests that check explicit env-gated opening.
    pub fn open_if_enabled(run_dir: &Path, vm_name: &str) -> io::Result<Option<Self>> {
        if !environment::lens_events_enabled() {
            return Ok(None);
        }
        Self::open_with_limit(run_dir, vm_name, DEFAULT_MAX_FILE_BYTES).map(Some)
    }

    /// Unconditionally opens `<run_dir>/lens-events.jsonl` with an explicit size cap (always on).
    pub fn open_with_limit(run_dir: &Path, vm_name: &str, max_bytes: u64) -> io::Result<Self> {
        let log = LensLog::open(run_dir, vm_name, max_bytes)?;
        Ok(Self {
            inner: Arc::new(LensInner::new(true, None)),
            log: Arc::new(Mutex::new(Some(log))),
            ask: Arc::new(Mutex::new(None)),
            always_on: true,
            flusher: None,
        })
    }

    /// Like [`Self::open_with_limit`], with raw per-frame `gpu.present` emission (no 1-second rollup).
    pub fn open_raw_with_limit(run_dir: &Path, vm_name: &str, max_bytes: u64) -> io::Result<Self> {
        let log = LensLog::open(run_dir, vm_name, max_bytes)?.with_present_rollup(false);
        Ok(Self {
            inner: Arc::new(LensInner::new(true, None)),
            log: Arc::new(Mutex::new(Some(log))),
            ask: Arc::new(Mutex::new(None)),
            always_on: true,
            flusher: None,
        })
    }

    pub fn handle(&self) -> LensHandle {
        LensHandle(Some(Arc::clone(&self.inner)))
    }

    /// Spawns the background `"pvg-lens-log"` flusher, ask poller, and VRAM sampler thread.
    /// Call strictly after Seatbelt entry.
    pub fn start_flusher(&mut self) {
        self.start_flusher_with_interval(VRAM_SAMPLE_INTERVAL);
    }

    fn start_flusher_with_interval(&mut self, sample_interval: Duration) {
        if self.flusher.is_some() {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let log_slot = Arc::clone(&self.log);
        let ask_slot = Arc::clone(&self.ask);
        let always_on = self.always_on;
        match std::thread::Builder::new().name("pvg-lens-log".to_owned()).spawn(move || {
            let Some(log) = log_slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() else {
                return;
            };
            let ask = ask_slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
            run_flusher(inner, log, ask, always_on, sample_interval);
        }) {
            Ok(thread) => self.flusher = Some(thread),
            Err(why) => eprintln!("pvg-host: lens: could not start flusher thread: {why}"),
        }
    }
}

impl Drop for LensSession {
    fn drop(&mut self) {
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.stop = true;
            self.inner.wake.notify_all();
        }
        self.inner.ask_wake.notify_all();
        if let Some(thread) = self.flusher.take() {
            let _ = thread.join();
        }
        if let Some(mut log) = self.log.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            let batch = self.inner.drain_all();
            if !batch.is_empty() {
                let _ = log.write_events_until(&batch, Instant::now() + SHUTDOWN_DRAIN_BUDGET);
            }
        }
    }
}

fn run_flusher(
    inner: Arc<LensInner>,
    mut log: LensLog,
    ask: Option<LensAskHost>,
    always_on: bool,
    sample_interval: Duration,
) {
    // SAFETY: sets QoS class of this background telemetry thread only; no invariants affected.
    unsafe {
        let _ = libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    let mut batch = Vec::new();
    let mut sampler = VramSampler::new();
    let ask_interval = ASK_POLL_INTERVAL.min(sample_interval);
    let mut next_sample = Instant::now() + sample_interval;
    let mut next_ask = Instant::now() + ask_interval;
    let mut last_ask_seq = 0u64;

    let sample_once = |sampler: &mut VramSampler, log: &mut LensLog| {
        log.flush_rollup_if_over(monotonic_raw_ns());
        inner.poll_kosm_faults();
        inner.poll_pipelines();
        let was_active = inner.active.swap(false, Ordering::AcqRel);
        let hostmem_bytes = inner.hostmem_bytes.load(Ordering::Relaxed);
        sampler.sample(was_active, hostmem_bytes, own::metal_memory_stats, process_phys_footprint, |event| {
            let _ = log.write_event(StampedEvent::now(event));
        });
    };

    loop {
        let (stopped, now) = {
            let mut state = inner.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if !state.queue.is_empty() || state.stop {
                    break;
                }
                let now = Instant::now();
                let next_tick = match (&ask, inner.is_recording()) {
                    (Some(_), true) => next_ask.min(next_sample),
                    (Some(_), false) => next_ask,
                    (None, _) => next_sample,
                };
                if now >= next_tick {
                    break;
                }
                let wait = next_tick.saturating_duration_since(now);
                let (guard, _) =
                    inner.wake.wait_timeout(state, wait).unwrap_or_else(|poisoned| poisoned.into_inner());
                state = guard;
            }
            batch.extend(state.queue.drain(..));
            (state.stop, Instant::now())
        };

        if stopped {
            let deadline = Instant::now() + SHUTDOWN_DRAIN_BUDGET;
            if !batch.is_empty() {
                let _ = log.write_events_until(&batch, deadline);
                batch.clear();
            }
            let tail = inner.drain_all();
            if !tail.is_empty() {
                let _ = log.write_events_until(&tail, deadline);
            }
            return;
        }

        if !batch.is_empty() {
            let _ = log.write_events_until(&batch, Instant::now() + FLUSH_BATCH_BUDGET);
            batch.clear();
        }

        if let Some(ask_host) = &ask
            && now >= next_ask
        {
            let summary = ask_host.poll();
            let want_recording = always_on || !matches!(summary.depth, AskDepth::Off);
            let was_recording = inner.is_recording();
            let poll_step =
                if want_recording { ASK_POLL_INTERVAL_ACTIVE.min(ask_interval) } else { ask_interval };
            next_ask = now + poll_step;

            if !was_recording && want_recording {
                // Establish clean baselines BEFORE enabling recording and before acknowledging
                // activation so pre-lease lost contexts, lifetime pipeline totals, and stale
                // present deltas are never blamed on the new command.
                inner.sync_kosm_baseline();
                log.reset_rollup();
                if let Some(counts) = inner.baseline_pipelines() {
                    let _ = log.write_event(StampedEvent::now(LensEvent::GpuPipelines(counts)));
                }
                sampler = VramSampler::new();
                let hostmem_bytes = inner.hostmem_bytes.load(Ordering::Relaxed);
                sampler.sample(
                    true,
                    hostmem_bytes,
                    own::metal_memory_stats,
                    process_phys_footprint,
                    |event| {
                        let _ = log.write_event(StampedEvent::now(event));
                    },
                );
                inner.recording.store(true, Ordering::Release);
                last_ask_seq = summary.seq;
                inner.publish_ask_target(summary.depth, summary.pid, summary.seq);
                if !inner.drainer_attached.load(Ordering::Acquire) {
                    inner.write_gpu_batch_with_ack(summary.depth.as_kosm_level(), 0, &[], summary.seq);
                }
                next_sample = now + sample_interval;
            } else if was_recording && !want_recording {
                // Stop recording and drain final state before returning to quiet mode.
                inner.recording.store(false, Ordering::Release);
                last_ask_seq = summary.seq;
                inner.publish_ask_target(summary.depth, summary.pid, summary.seq);
                log.flush_rollup();
                let flushed = inner.drain_all();
                if !flushed.is_empty() {
                    let _ = log.write_events_until(&flushed, Instant::now() + FLUSH_BATCH_BUDGET);
                }
            } else if was_recording && want_recording && summary.seq != last_ask_seq {
                // Explicit flush/renewal (e.g. end-of-command handshake or new concurrent lease):
                // emit final faults, pipeline count deltas, VRAM, and present rollup BEFORE waking
                // the GPU row drainer to publish `ack_ask_seq`.
                last_ask_seq = summary.seq;
                sample_once(&mut sampler, &mut log);
                log.flush_rollup();
                let flushed = inner.drain_all();
                if !flushed.is_empty() {
                    let _ = log.write_events_until(&flushed, Instant::now() + FLUSH_BATCH_BUDGET);
                }
                inner.publish_ask_target(summary.depth, summary.pid, summary.seq);
                if !inner.drainer_attached.load(Ordering::Acquire) {
                    inner.write_gpu_batch_with_ack(summary.depth.as_kosm_level(), 0, &[], summary.seq);
                }
            } else {
                inner.publish_ask_target(summary.depth, summary.pid, summary.seq);
            }
        }

        if inner.is_recording() && now >= next_sample {
            next_sample = now + sample_interval;
            sample_once(&mut sampler, &mut log);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct VramSample {
    used_bytes: Option<u64>,
    recommended_max_bytes: Option<u64>,
    footprint_bytes: Option<u64>,
    hostmem_bytes: u64,
}

struct VramSampler {
    first_sample: bool,
    last_sample: Option<VramSample>,
}

impl VramSampler {
    fn new() -> Self {
        Self { first_sample: true, last_sample: None }
    }

    fn sample(
        &mut self,
        was_active: bool,
        hostmem_bytes: u64,
        metal_stats: impl FnOnce() -> Option<MetalMemoryStats>,
        phys_footprint: impl FnOnce() -> Option<u64>,
        mut emit: impl FnMut(LensEvent),
    ) {
        let metal = metal_stats();
        let used_bytes = metal.map(|m| m.current_allocated_bytes);
        let recommended_max_bytes = metal.map(|m| m.recommended_max_working_set_bytes).filter(|&b| b > 0);
        let metal_or_hostmem_changed = self.last_sample.is_none_or(|prev| {
            prev.used_bytes != used_bytes
                || prev.recommended_max_bytes != recommended_max_bytes
                || prev.hostmem_bytes != hostmem_bytes
        });
        if !self.first_sample && !was_active && !metal_or_hostmem_changed {
            return;
        }
        let footprint_bytes = phys_footprint();
        let current = VramSample { used_bytes, recommended_max_bytes, footprint_bytes, hostmem_bytes };
        if self.first_sample || self.last_sample != Some(current) {
            emit(LensEvent::GpuVram {
                used_bytes,
                cap_bytes: None,
                recommended_max_bytes,
                footprint_bytes,
                hostmem_bytes,
            });
            self.last_sample = Some(current);
            self.first_sample = false;
        }
    }
}

fn process_phys_footprint() -> Option<u64> {
    // SAFETY: `rusage_info_v2` is a plain C struct; zero-initialization is valid.
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is valid writable storage for `RUSAGE_INFO_V2` for our own PID.
    let rc = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V2,
            (&raw mut info).cast::<libc::rusage_info_t>(),
        )
    };
    (rc == 0).then_some(info.ri_phys_footprint)
}

#[cfg(test)]
mod ask_tests;
#[cfg(test)]
mod pipeline_tests;
#[cfg(test)]
mod tests;
