// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Optional, off-by-default L0 host-GPU telemetry for `guesthouse-pvg-host`.
//!
//! When `GUESTHOUSE_LENS_EVENTS` is unset or `0` (default), [`LensSession::open_if_enabled`]
//! returns `Ok(None)` without opening any file or spawning any thread, and [`LensHandle::disabled`]
//! reduces every instrumentation call to a single `Option` branch with no clock read, lock, or
//! allocation.
//!
//! When enabled, `<run_dir>/lens-events.jsonl` is opened strictly before Seatbelt locks down file
//! opens, while the single background flusher thread (`"pvg-lens-log"`) is spawned strictly after
//! Seatbelt entry. Producers only push stamped events into a bounded in-memory ring buffer so no
//! Metal completion handler, export thread, or Kosmodrom ring thread ever performs disk I/O.

mod monitor;

use crate::display::ShownSurface;
use crate::guest_memory::GuestMemory;
use crate::own::{self, MetalMemoryStats};
use guesthouse_helper_mac::environment;
use guesthouse_helper_mac::lens_log::{
    DEFAULT_MAX_FILE_BYTES, LensEvent, LensLog, PipelineCounts, StampedEvent, monotonic_raw_ns,
};
pub(crate) use monitor::KOSM_CTX_HEADER_SIZE;
use monitor::KosmFaultMonitor;
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Maximum buffered events retained in memory between flushes; oldest entries are dropped when full.
pub const LENS_EVENT_BUFFER_CAP: usize = 2048;

const VRAM_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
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

struct RingState {
    queue: VecDeque<StampedEvent>,
    stop: bool,
}

struct LensInner {
    state: Mutex<RingState>,
    wake: Condvar,
    active: AtomicBool,
    hostmem_bytes: AtomicU64,
    kosm_attached: AtomicBool,
    kosm_monitor: Mutex<KosmFaultMonitor>,
    pipelines: Mutex<Pipelines>,
}

impl LensInner {
    fn new() -> Self {
        Self {
            state: Mutex::new(RingState {
                queue: VecDeque::with_capacity(LENS_EVENT_BUFFER_CAP),
                stop: false,
            }),
            wake: Condvar::new(),
            active: AtomicBool::new(false),
            hostmem_bytes: AtomicU64::new(0),
            kosm_attached: AtomicBool::new(false),
            kosm_monitor: Mutex::new(KosmFaultMonitor::new()),
            pipelines: Mutex::new(Pipelines::default()),
        }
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
        if !self.kosm_attached.load(Ordering::Acquire) {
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

    pub fn is_enabled(&self) -> bool {
        self.0.is_some()
    }

    /// Stamps and buffers `make_event()` if telemetry is enabled.
    /// Zero-overhead when disabled: a single branch, with no clock read, allocation, or lock.
    pub fn record(&self, make_event: impl FnOnce() -> LensEvent) {
        let Some(inner) = &self.0 else {
            return;
        };
        inner.push(StampedEvent::now(make_event()));
    }

    /// Updates the reported BAR 2 hostmem aperture size in bytes and marks the session active.
    pub fn set_hostmem_bytes(&self, bytes: u64) {
        let Some(inner) = &self.0 else {
            return;
        };
        inner.hostmem_bytes.store(bytes, Ordering::Relaxed);
        inner.active.store(true, Ordering::Release);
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

    /// From now on `reader` is asked once a second. It may only be called until [`Self::detach_pipelines`].
    pub(crate) fn attach_pipelines(&self, reader: impl Fn() -> PipelineCounts + Send + 'static) {
        let Some(inner) = &self.0 else {
            return;
        };
        let fresh = Pipelines { reader: Some(Box::new(reader)), last: PipelineCounts::default() };
        *inner.pipelines.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = fresh;
    }

    /// Asks the reader once more and lets go of it, so the dylib may stop after this.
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

/// Owns the pre-opened `LensLog` descriptor and background flusher thread for one VM session.
///
/// Dropping `LensSession` signals the flusher thread to drain and exit (or drains directly if
/// [`Self::start_flusher`] was never called) so all buffered events are flushed cleanly.
pub struct LensSession {
    inner: Arc<LensInner>,
    log: Arc<Mutex<Option<LensLog>>>,
    flusher: Option<JoinHandle<()>>,
}

impl LensSession {
    /// Opens `<run_dir>/lens-events.jsonl` if `GUESTHOUSE_LENS_EVENTS=1`.
    /// Must be called strictly before Seatbelt entry; returns `Ok(None)` without creating any
    /// file or thread when disabled.
    pub fn open_if_enabled(run_dir: &Path, vm_name: &str) -> io::Result<Option<Self>> {
        if !environment::lens_events_enabled() {
            return Ok(None);
        }
        Self::open_with_limit(run_dir, vm_name, DEFAULT_MAX_FILE_BYTES).map(Some)
    }

    /// Unconditionally opens `<run_dir>/lens-events.jsonl` with an explicit size cap.
    pub fn open_with_limit(run_dir: &Path, vm_name: &str, max_bytes: u64) -> io::Result<Self> {
        let log = LensLog::open(run_dir, vm_name, max_bytes)?;
        Ok(Self { inner: Arc::new(LensInner::new()), log: Arc::new(Mutex::new(Some(log))), flusher: None })
    }

    /// Like [`Self::open_with_limit`], with raw per-frame `gpu.present` emission (no 1-second rollup).
    pub fn open_raw_with_limit(run_dir: &Path, vm_name: &str, max_bytes: u64) -> io::Result<Self> {
        let log = LensLog::open(run_dir, vm_name, max_bytes)?.with_present_rollup(false);
        Ok(Self { inner: Arc::new(LensInner::new()), log: Arc::new(Mutex::new(Some(log))), flusher: None })
    }

    pub fn handle(&self) -> LensHandle {
        LensHandle(Some(Arc::clone(&self.inner)))
    }

    /// Spawns the background `"pvg-lens-log"` flusher and VRAM sampler thread.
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
        match std::thread::Builder::new().name("pvg-lens-log".to_owned()).spawn(move || {
            let Some(log) = log_slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() else {
                return;
            };
            run_flusher(inner, log, sample_interval);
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

fn run_flusher(inner: Arc<LensInner>, mut log: LensLog, sample_interval: Duration) {
    // SAFETY: sets QoS class of this background telemetry thread only; no invariants affected.
    unsafe {
        let _ = libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    let mut batch = Vec::new();
    let mut sampler = VramSampler::new();
    let mut next_sample = Instant::now() + sample_interval;

    loop {
        let (stopped, now) = {
            let mut state = inner.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if !state.queue.is_empty() || state.stop {
                    break;
                }
                let now = Instant::now();
                if now >= next_sample {
                    break;
                }
                let wait = next_sample.saturating_duration_since(now);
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

        if now >= next_sample {
            next_sample = now + sample_interval;
            log.flush_rollup_if_over(monotonic_raw_ns());
            inner.poll_kosm_faults();
            inner.poll_pipelines();
            let was_active = inner.active.swap(false, Ordering::AcqRel);
            let hostmem_bytes = inner.hostmem_bytes.load(Ordering::Relaxed);
            sampler.sample(
                was_active,
                hostmem_bytes,
                own::metal_memory_stats,
                process_phys_footprint,
                |event| {
                    let _ = log.write_event(StampedEvent::now(event));
                },
            );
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

fn parse_ctx_id(line: &str) -> Option<u64> {
    let rest = line.trim_start().strip_prefix("ctx ")?;
    let digits_end = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 {
        return None;
    }
    if rest.as_bytes().get(digits_end).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') {
        return None;
    }
    rest[..digits_end].parse().ok()
}

/// The kind of the pipeline and Metal's reason, in `mesh pipeline refused: Fragment input(s) ...`. A library is
/// what its pipelines are made of, so it is one of the kinds: `library 7 (9 bytes, kind 1) refused: ...`.
fn parse_refused_pipeline(line: &str) -> Option<(&str, &str)> {
    const KINDS: &[&str] = &["render", "mesh", "compute", "logic render", "logic mesh"];
    let (before, detail) = line.split_once(" refused: ")?;
    let what = match before.strip_suffix(" pipeline") {
        Some(what) => *KINDS.iter().find(|&&kind| kind == what)?,
        None if before.starts_with("library ") && before.ends_with(')') => "library",
        None => return None,
    };
    Some((what, detail.trim()))
}

fn parse_refused_error_code(line: &str) -> Option<i64> {
    let (_, after) = line.split_once("): refused, error ")?;
    let digits_end = after.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 {
        return None;
    }
    after[..digits_end].parse::<u32>().ok().map(i64::from)
}

fn parse_paren_code(line: &str, marker: &str) -> Option<i64> {
    let (_, after) = line.split_once(marker)?;
    let (inside, _) = after.split_once(')')?;
    inside.parse::<i64>().ok()
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.as_bytes().windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn is_kosm_host_fault_error(line: &str) -> bool {
    if contains_ignore_ascii_case(line, "dump:")
        || contains_ignore_ascii_case(line, "archive")
        || contains_ignore_ascii_case(line, "not offered")
    {
        return false;
    }
    const FAULT_PATTERNS: &[&str] =
        &["cannot map or allocate", "command buffer", "command queue", "device lost", "metal", "failed"];
    FAULT_PATTERNS.iter().any(|pat| contains_ignore_ascii_case(line, pat))
}

#[cfg(test)]
mod pipeline_tests;
#[cfg(test)]
mod tests;
