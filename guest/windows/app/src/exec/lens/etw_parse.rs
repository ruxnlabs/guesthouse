//! Portable Windows ETW binary payload parsers and DxgKrnl allocation classification/deduplication.
//!
//! Compiled unconditionally (including on Linux) so every binary decoder is unit-tested outside
//! `#[cfg(windows)]`.

use super::clock::qpc_to_unix_ns;
use super::correlate::RawCapture;
use super::gpu_pids::choose;
use crate::exec::control::lock;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_capture::{FrameName, Leaves, VramSummary, VramTracker};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// Upper exclusive bound for canonical x64/ARM64 Windows user-mode virtual addresses.
/// Kernel addresses (`>= 0x0000_8000_0000_0000`) are stripped from ETW stacks so kernel frames
/// do not crowd out calling application frames.
pub const USER_MODE_ADDR_LIMIT: u64 = 0x0000_8000_0000_0000;

/// Maximum sane single-allocation byte size (16 TiB) used to guard against corrupt ETW payloads.
pub const MAX_SANE_ALLOC_BYTES: u64 = 1u64 << 44;

/// Maximum stack frames retained per ETW stack event after kernel-frame filtering.
pub const MAX_STACK_FRAMES: usize = 64;

/// Maximum raw stack entries scanned per ETW stack event to bound callback work.
const MAX_RAW_STACK_SCAN: usize = 256;

/// Cumulative ETW loss and raw-buffer drop counts captured during one Lens run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EtwDropStats {
    /// Lost by Windows, which had no free buffer for them.
    pub etw_events_lost: u32,
    pub etw_buffers_lost: u32,
    /// Came, but the run had as many of their kind as it keeps.
    pub raw_cap_drops: u32,
}

impl EtwDropStats {
    pub fn total(self) -> u32 {
        self.etw_events_lost.saturating_add(self.etw_buffers_lost).saturating_add(self.raw_cap_drops)
    }
}

/// The memory Windows has for a session's events until the agent took them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionBuffers {
    /// The size of one, in KB.
    pub size_kb: u32,
    pub at_least: u32,
    pub at_most: u32,
    /// How many seconds an event waits at most in a buffer that isn't full.
    pub flush_secs: u32,
}

impl SessionBuffers {
    /// Graphics' events are only of the command's processes, a few thousand a second.
    pub const GPU: Self = Self { size_kb: 64, at_least: 8, at_most: 64, flush_secs: 1 };

    /// The kernel's events are every switch of threads in Windows, each with its stack. Each processor fills
    /// buffers of its own, so it needs one to fill while another is taken.
    pub fn kernel(processors: usize) -> Self {
        let at_least = u32::try_from(processors).unwrap_or(u32::MAX).saturating_mul(2).clamp(16, 256);
        Self { size_kb: 256, at_least, at_most: 256, flush_secs: 1 }
    }
}

/// Raw `Thread/CSwitch` MOF payload fields extracted from a 64-bit kernel ETW event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedCSwitch {
    pub new_tid: u32,
    pub old_tid: u32,
    /// What became of the old thread.
    pub old_leaves: Leaves,
}

/// Parses a Windows kernel `Thread/CSwitch` (opcode 36) user-data payload: `NewThreadId` (`bytes[0..4]`),
/// `OldThreadId` (`bytes[4..8]`) and `OldThreadState` (`bytes[14]`, after the priorities, `PreviousCState`,
/// a spare byte, `OldThreadWaitReason` and `OldThreadWaitMode`). Without the state the thread counts as
/// waiting, which is what most threads leave for.
pub fn parse_cswitch_payload(bytes: &[u8]) -> Option<ParsedCSwitch> {
    if bytes.len() < 8 {
        return None;
    }
    let new_tid = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let old_tid = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    // The scheduler's `KTHREAD_STATE`, as `ThreadState` of the `CSwitch` class documents it.
    let old_leaves = match bytes.get(14) {
        Some(1 | 7) => Leaves::Ready, // Ready, DeferredReady
        Some(4) => Leaves::Ends,      // Terminated
        _ => Leaves::Waits,
    };
    Some(ParsedCSwitch { new_tid, old_tid, old_leaves })
}

/// Raw `Thread/Start`, `Thread/DCStart`, or `Thread/End` MOF header (`ProcessId`, `TThreadId`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedThreadLifecycle {
    pub pid: u32,
    pub tid: u32,
}

/// Parses the leading `ProcessId: u32, TThreadId: u32` fields of kernel `Thread` Start/End/DCStart
/// events (opcodes 1, 2, 3) across Thread V1..V4 layouts.
pub fn parse_thread_lifecycle(bytes: &[u8]) -> Option<ParsedThreadLifecycle> {
    if bytes.len() < 8 {
        return None;
    }
    let pid = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let tid = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    (pid != 0 && tid != 0).then_some(ParsedThreadLifecycle { pid, tid })
}

/// Raw `Image/Load` MOF payload fields extracted from a 64-bit kernel ETW event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedImageLoad {
    pub image_base: u64,
    pub image_size: u64,
    pub pid: u32,
    pub file_name: String,
}

/// Parses a 64-bit Windows kernel `Image/Load` (opcode 10 / 3 / 4) payload.
/// Layout (64-bit): `ImageBase(u64)`, `ImageSize(u64)`, `ProcessId(u32)`, `ImageChecksum(u32)`,
/// `TimeDateStamp(u32)`, `Reserved0(u32)`, `DefaultBase(u64)`, `Reserved1..4(4*u32)`,
/// followed by NUL-terminated UTF-16 `FileName`.
pub fn parse_image_load_64(bytes: &[u8]) -> Option<ParsedImageLoad> {
    const HEADER: usize = 8 + 8 + 4 + 4 + 4 + 4 + 8 + 16;
    if bytes.len() < HEADER + 2 {
        return None;
    }
    let image_base = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let image_size = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    let pid = u32::from_le_bytes(bytes[16..20].try_into().ok()?);
    let tail = &bytes[HEADER..];
    let mut u16s = Vec::new();
    for &pair in tail.as_chunks().0 {
        let code = u16::from_le_bytes(pair);
        if code == 0 {
            break;
        }
        u16s.push(code);
    }
    let file_name = String::from_utf16_lossy(&u16s);
    Some(ParsedImageLoad { image_base, image_size, pid, file_name })
}

/// `Microsoft-Windows-DxgKrnl` allocation family used to prevent double-counting across
/// `AdapterAllocation`, `DeviceAllocation`, and `ProcessAllocation` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DxgAllocKind {
    /// `AdapterAllocation` (33 create / 34 free) + `TerminateAllocation` (39 / 40 free).
    Adapter,
    /// `DeviceAllocation` (36 create / 37 free).
    Device,
    /// `ProcessAllocation` (225 create / 226 free).
    Process,
}

/// Raw `DxgKrnl` VidMm allocation create/terminate record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedVramAlloc {
    pub kind: DxgAllocKind,
    pub event_id: u16,
    pub handle: u64,
    pub bytes: u64,
    pub is_create: bool,
}

/// Classifies real Win11 26100 `Microsoft-Windows-DxgKrnl` allocation event IDs into
/// `(family, is_create)`.
pub fn dxgkrnl_alloc_event_kind(event_id: u16) -> Option<(DxgAllocKind, bool)> {
    match event_id {
        33 => Some((DxgAllocKind::Adapter, true)),
        34 | 39 | 40 => Some((DxgAllocKind::Adapter, false)),
        36 => Some((DxgAllocKind::Device, true)),
        37 => Some((DxgAllocKind::Device, false)),
        225 => Some((DxgAllocKind::Process, true)),
        226 => Some((DxgAllocKind::Process, false)),
        _ => None,
    }
}

/// Priority rank (lower is preferred) for TDH handle field names across DxgKrnl versions.
/// `hDxgGlobalAlloc` takes top priority because GPU-PV emits zero `hVidMmGlobalAlloc` while
/// `hDxgGlobalAlloc` is populated across `AdapterAllocation` Start/Stop (33/34) pairs.
pub fn alloc_handle_field_priority(name: &str) -> Option<u8> {
    if name.eq_ignore_ascii_case("hDxgGlobalAlloc") {
        Some(0)
    } else if name.eq_ignore_ascii_case("hGlobalAlloc") {
        Some(1)
    } else if name.eq_ignore_ascii_case("hAllocation") {
        Some(2)
    } else if name.eq_ignore_ascii_case("pDxgAllocation") {
        Some(3)
    } else if name.eq_ignore_ascii_case("hVidMmAlloc") {
        Some(4)
    } else {
        None
    }
}

/// Priority rank (lower is preferred) for TDH byte-size field names across DxgKrnl versions.
pub fn alloc_size_field_priority(name: &str) -> Option<u8> {
    if name.eq_ignore_ascii_case("allocSize") {
        Some(0)
    } else if name.eq_ignore_ascii_case("AllocationSize") {
        Some(1)
    } else if name == "Size" {
        Some(2)
    } else if name.eq_ignore_ascii_case("size") {
        Some(3)
    } else if name.eq_ignore_ascii_case("ulSize") {
        Some(4)
    } else {
        None
    }
}

/// Selects the active DxgKrnl allocation family for replay so `AdapterAllocation` (33/34) and
/// `DeviceAllocation` (36/37) never double-count the same allocation under distinct handles.
///
/// Prefers [`DxgAllocKind::Adapter`] whenever any Adapter create was observed; otherwise falls
/// back to [`DxgAllocKind::Device`], then [`DxgAllocKind::Process`].
pub fn select_vram_alloc_tier(has_adapter_creates: bool, has_device_creates: bool) -> DxgAllocKind {
    if has_adapter_creates {
        DxgAllocKind::Adapter
    } else if has_device_creates {
        DxgAllocKind::Device
    } else {
        DxgAllocKind::Process
    }
}

/// Returns `true` when an event with `(kind, event_id, is_create)` should be replayed under
/// `active_tier`. `TerminateAllocation` (39/40) frees are always eligible as harmless/matching
/// termination signals.
pub fn should_replay_vram_event(
    active_tier: DxgAllocKind,
    kind: DxgAllocKind,
    event_id: u16,
    is_create: bool,
) -> bool {
    kind == active_tier || (!is_create && matches!(event_id, 39 | 40))
}

/// Decodes a little-endian unsigned integer of width 1, 2, 4, or 8 bytes from `slice`.
pub fn read_le_uint(slice: &[u8]) -> Option<u64> {
    match slice.len() {
        1 => Some(u64::from(slice[0])),
        2 => Some(u64::from(u16::from_le_bytes(slice.try_into().ok()?))),
        4 => Some(u64::from(u32::from_le_bytes(slice.try_into().ok()?))),
        8 => Some(u64::from_le_bytes(slice.try_into().ok()?)),
        _ => None,
    }
}

/// Fallback byte-offset parser for `Microsoft-Windows-DxgKrnl` allocation events when dynamic
/// `tdh.dll` metadata lookup is unavailable.
///
/// Supports Win11 DxgKrnl versions `0..=4` and real allocation IDs (`33/36/225` create;
/// `34/37/39/40/226` free). Only for events of `GUID_DXGKRNL`, never of `GUID_D3D11`.
/// `AdapterAllocation` Start (`id=33`) is accepted even with `size == 0` so its user-mode stack
/// is preserved for deferred backfill from `AdapterAllocation` Stop (`id=34`).
pub fn parse_dxgkrnl_alloc(event_id: u16, version: u8, bytes: &[u8]) -> Option<ParsedVramAlloc> {
    if version > 4 {
        return None;
    }
    let (kind, is_create) = dxgkrnl_alloc_event_kind(event_id)?;
    if is_create {
        if bytes.len() < 24 {
            return None;
        }
        let handle = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
        let size = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
        let size_ok = if event_id == 33 {
            size <= MAX_SANE_ALLOC_BYTES
        } else {
            size > 0 && size <= MAX_SANE_ALLOC_BYTES
        };
        (handle != 0 && size_ok).then_some(ParsedVramAlloc {
            kind,
            event_id,
            handle,
            bytes: size,
            is_create: true,
        })
    } else {
        if bytes.len() < 16 {
            return None;
        }
        let handle = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
        let size = if event_id == 34 && bytes.len() >= 24 {
            let raw = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
            if raw <= MAX_SANE_ALLOC_BYTES { raw } else { 0 }
        } else {
            0
        };
        (handle != 0).then_some(ParsedVramAlloc { kind, event_id, handle, bytes: size, is_create: false })
    }
}

/// Raw `Microsoft-Windows-DxgKrnl` allocation create/stop event buffered during ETW capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawVramEvent {
    pub qpc: u64,
    pub pid: u32,
    pub kind: DxgAllocKind,
    pub event_id: u16,
    pub handle: u64,
    pub bytes: u64,
    pub is_create: bool,
    pub addrs: Vec<u64>,
}

/// Backfills deferred `AdapterAllocation` Stop (`id=34`) byte sizes onto zero-sized Start (`id=33`)
/// records, stably sorts by `(qpc, !is_create)`, chooses the active allocation tier, and replays
/// into [`VramTracker`].
pub fn replay_vram_events<F>(
    mut vram_events: Vec<RawVramEvent>,
    tracked_pids: &HashSet<u32>,
    sync: &ClockSync,
    mut name_stack: F,
) -> VramSummary
where
    F: FnMut(&[u64]) -> FrameName,
{
    let mut size_by_handle: HashMap<u64, u64> = HashMap::new();
    for ev in &vram_events {
        if !ev.is_create && ev.event_id == 34 && ev.bytes > 0 {
            size_by_handle.entry(ev.handle).or_insert(ev.bytes);
        }
    }
    for ev in &mut vram_events {
        if ev.is_create
            && ev.event_id == 33
            && ev.bytes == 0
            && let Some(&size) = size_by_handle.get(&ev.handle)
        {
            ev.bytes = size;
        }
    }
    vram_events.sort_by_key(|ev| (ev.qpc, !ev.is_create));

    let has_adapter_creates =
        vram_events.iter().any(|ev| ev.is_create && ev.kind == DxgAllocKind::Adapter && ev.bytes > 0);
    let has_device_creates =
        vram_events.iter().any(|ev| ev.is_create && ev.kind == DxgAllocKind::Device && ev.bytes > 0);
    let active_tier = select_vram_alloc_tier(has_adapter_creates, has_device_creates);
    let mut tracker = VramTracker::new(None);
    for ev in vram_events {
        if !should_replay_vram_event(active_tier, ev.kind, ev.event_id, ev.is_create) {
            continue;
        }
        let ts_ns = qpc_to_unix_ns(ev.qpc, sync);
        if ev.is_create {
            if ev.bytes > 0 {
                tracker.on_alloc(ev.pid, ev.handle, ev.bytes, ts_ns, name_stack(&ev.addrs));
            }
        } else {
            let _ = tracker.on_free_matching_pids(ev.pid, ev.handle, tracked_pids);
        }
    }
    tracker.summary()
}

/// Parses a 64-bit Windows kernel `PerfInfo/SampleProfile` (opcode 46) payload:
/// `InstructionPointer: u64` (`bytes[0..8]`), `ThreadId: u32` (`bytes[8..12]`).
pub fn parse_sample_profile_64(bytes: &[u8]) -> Option<(u64, u32)> {
    if bytes.len() < 12 {
        return None;
    }
    let ip = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let tid = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    Some((ip, tid))
}

/// Resolves the tracked PID for a classic `PerfInfo/SampleProfile` event whose header `ProcessId`
/// is commonly `u32::MAX` (`0xFFFFFFFF`).
pub fn resolve_sample_profile_pid(
    hdr_pid: u32,
    sample_tid: u32,
    pids: &HashSet<u32>,
    tid_to_pid: &HashMap<u32, u32>,
) -> Option<u32> {
    if sample_tid != 0
        && sample_tid != u32::MAX
        && let Some(&mapped) = tid_to_pid.get(&sample_tid)
        && pids.contains(&mapped)
    {
        return Some(mapped);
    }
    (hdr_pid != u32::MAX && pids.contains(&hdr_pid)).then_some(hdr_pid)
}

/// The process and the thread a 64-bit `StackWalk` event is of. Most are of other programs, so this is looked at
/// before [`parse_stackwalk_64`] makes a list of the addresses.
pub fn stackwalk_ids(bytes: &[u8]) -> Option<(u32, u32)> {
    let ids: [u8; 8] = bytes.get(8..16)?.try_into().ok()?;
    let [p0, p1, p2, p3, t0, t1, t2, t3] = ids;
    Some((u32::from_le_bytes([p0, p1, p2, p3]), u32::from_le_bytes([t0, t1, t2, t3])))
}

/// Parses a 64-bit `StackWalk` kernel event payload (`EventTimeStamp: u64`, `StackProcess: u32`,
/// `StackThread: u32`, `Stack1..N: u64`), filtering out kernel PCs (`>= USER_MODE_ADDR_LIMIT`)
/// before applying the frame cap so kernel frames never crowd out calling application frames.
pub fn parse_stackwalk_64(bytes: &[u8]) -> Option<(u64, u32, u32, Vec<u64>)> {
    if bytes.len() < 16 {
        return None;
    }
    let event_qpc = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let pid = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let tid = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    let addrs: Vec<u64> = bytes[16..]
        .as_chunks()
        .0
        .iter()
        .take(MAX_RAW_STACK_SCAN)
        .map(|&chunk| u64::from_le_bytes(chunk))
        .filter(|&a| a != 0 && a < USER_MODE_ADDR_LIMIT)
        .take(MAX_STACK_FRAMES)
        .collect();
    Some((event_qpc, pid, tid, addrs))
}

/// Decodes raw `EVENT_EXTENDED_ITEM_STACK_TRACE64` bytes (`MatchId: u64`, `Address[]: u64`) using
/// unaligned byte-slice reads so misaligned ETW extended-data pointers never cause UB, keeping
/// only user-mode PCs (`addr < USER_MODE_ADDR_LIMIT`) so kernel frames do not crowd out app frames.
pub fn parse_extended_stack64_bytes(bytes: &[u8]) -> Vec<u64> {
    const MATCH_ID_BYTES: usize = size_of::<u64>();
    if bytes.len() <= MATCH_ID_BYTES {
        return Vec::new();
    }
    bytes[MATCH_ID_BYTES..]
        .as_chunks()
        .0
        .iter()
        .take(MAX_RAW_STACK_SCAN)
        .map(|&chunk| u64::from_le_bytes(chunk))
        .filter(|&addr| addr != 0 && addr < USER_MODE_ADDR_LIMIT)
        .take(MAX_STACK_FRAMES)
        .collect()
}

/// Windows `ERROR_SUCCESS` (0).
pub const WIN_ERROR_SUCCESS: u32 = 0;

/// Windows `ERROR_NOT_SUPPORTED` (50): returned by `StartTraceW` when `EVENT_TRACE_FLAG_PROFILE`
/// is requested on a guest without virtual PMU hardware (such as Apple Silicon Hypervisor.framework).
pub const WIN_ERROR_NOT_SUPPORTED: i32 = 50;

/// Windows `ERROR_CANCELLED` (1223): returned by `ProcessTrace` when closed during expected shutdown.
pub const WIN_ERROR_CANCELLED: u32 = 1223;

/// Real Windows kernel ETW enable-flag bitmasks (asserted against `windows-sys` in `etw_session.rs`).
pub const WIN_EVENT_TRACE_FLAG_THREAD: u32 = 0x0000_0002;
pub const WIN_EVENT_TRACE_FLAG_IMAGE_LOAD: u32 = 0x0000_0004;
pub const WIN_EVENT_TRACE_FLAG_CSWITCH: u32 = 0x0000_0010;
pub const WIN_EVENT_TRACE_FLAG_PROFILE: u32 = 0x0100_0000;

/// Status note recorded when the kernel ETW session falls back to running without CPU sample profiling.
pub const NO_CPU_PROFILING: &str = "this guest's processor can't sample, so on_ms is measured from thread switches and counts to the place where a thread stopped running";

/// Returns the standard `Interrupted` I/O error used when ETW startup aborts due to agent shutdown.
pub fn shutting_down_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "agent is shutting down")
}

/// Starts a kernel ETW session with `with_profile`, retrying once with `without_profile` when the
/// first call fails with `ERROR_NOT_SUPPORTED` (50). Checks `is_shutting_down` before the initial
/// attempt and again before the fallback retry so forced shutdown never triggers a restart.
/// Returns `(handle, cpu_profiling_enabled)`.
pub fn start_kernel_with_profile_fallback<H, F, A>(
    with_profile: u32,
    without_profile: u32,
    mut is_shutting_down: A,
    mut start: F,
) -> std::io::Result<(H, bool)>
where
    F: FnMut(u32) -> std::io::Result<H>,
    A: FnMut() -> bool,
{
    if is_shutting_down() {
        return Err(shutting_down_error());
    }
    match start(with_profile) {
        Ok(handle) => Ok((handle, true)),
        Err(err)
            if with_profile != without_profile && err.raw_os_error() == Some(WIN_ERROR_NOT_SUPPORTED) =>
        {
            if is_shutting_down() {
                return Err(shutting_down_error());
            }
            start(without_profile).map(|handle| (handle, false))
        }
        Err(err) => Err(err),
    }
}

/// Synchronously runs `stop_by_name` while holding `lifecycle` only when shutdown has not begun
/// and `hub_slot` has no live hub owned by this agent.
///
/// Executed synchronously under the caller's single-instance guard so no detached cleanup thread
/// can outlive guard release and stop a successor agent's ETW sessions by name.
pub fn stop_leftovers_if_idle<H>(
    lifecycle: &Mutex<()>,
    hub_slot: &Mutex<Option<H>>,
    is_shutting_down: impl Fn() -> bool,
    stop_by_name: impl FnOnce(),
) -> bool {
    let _lifecycle = lock(lifecycle);
    if is_shutting_down() {
        return false;
    }
    let is_idle = lock(hub_slot).is_none();
    if is_idle {
        stop_by_name();
        true
    } else {
        false
    }
}

/// Ensures `hub_slot` holds a live ETW hub while `is_shutting_down()` remains `false`, without
/// holding `hub_slot` across `start_hub` or `stop_hub`.
///
/// Caller must hold `SESSION_LIFECYCLE`. If shutdown begins while `start_hub` is in flight, the
/// newly started hub is not published into `hub_slot`; instead `stop_hub` stops its sessions
/// immediately under `SESSION_LIFECYCLE` and returns any consumer handles so the caller can join
/// them with a bounded wait outside `SESSION_LIFECYCLE`.
pub fn ensure_hub_unless_shutting_down<H, C, R>(
    hub_slot: &Mutex<Option<H>>,
    is_shutting_down: impl Fn() -> bool,
    start_hub: impl FnOnce() -> Result<H, (std::io::Error, Option<C>)>,
    stop_hub: impl FnOnce(H) -> Vec<C>,
    on_ready: impl FnOnce(&mut H) -> R,
) -> Result<R, (std::io::Error, Vec<C>, bool)> {
    if is_shutting_down() {
        return Err((shutting_down_error(), Vec::new(), true));
    }
    let mut hub_guard = lock(hub_slot);
    if hub_guard.is_none() {
        drop(hub_guard);
        let started = match start_hub() {
            Ok(started) => started,
            Err((err, consumer)) => {
                return Err((err, consumer.into_iter().collect(), is_shutting_down()));
            }
        };
        hub_guard = lock(hub_slot);
        if is_shutting_down() {
            drop(hub_guard);
            let consumers = stop_hub(started);
            return Err((shutting_down_error(), consumers, true));
        }
        *hub_guard = Some(started);
    } else if is_shutting_down() {
        return Err((shutting_down_error(), Vec::new(), true));
    }
    let hub = hub_guard.as_mut().expect("hub initialized under SESSION_LIFECYCLE");
    Ok(on_ready(hub))
}

/// Evaluates the return code of `TraceSetInformation(..., TraceStackTracingInfo, ...)`.
/// Returns `None` on `ERROR_SUCCESS` and a status note on any failure.
pub fn trace_stack_tracing_note(err: u32) -> Option<String> {
    (err != WIN_ERROR_SUCCESS)
        .then(|| format!("ETW kernel stack tracing could not be configured (error {err})"))
}

/// Applies shared kernel ETW session startup diagnostics to a capture's notes and blindness flag.
/// Missing CPU sample profiling (`ERROR_NOT_SUPPORTED` fallback) makes hotspots coarser without making
/// the capture blind, whereas a `TraceSetInformation(TraceStackTracingInfo)` failure leaves both
/// initial and later-joining captures blind (`is_blind = true`).
pub fn apply_kernel_startup_status(
    cpu_profiling: bool,
    stack_tracing_note: Option<&str>,
    notes: &mut Vec<String>,
    is_blind: &mut bool,
) {
    if !cpu_profiling && !notes.iter().any(|note| note == NO_CPU_PROFILING) {
        notes.push(NO_CPU_PROFILING.to_owned());
    }
    if let Some(note) = stack_tracing_note {
        *is_blind = true;
        if !notes.iter().any(|existing| existing == note) {
            notes.push(note.to_owned());
        }
    }
}

/// Aggregated result of querying or stopping the ETW sessions (`ControlTraceW`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionLostQuery {
    pub events_lost: u32,
    pub buffers_lost: u32,
    pub errors: Vec<String>,
    pub notes: Vec<String>,
    pub timing: Option<String>,
}

impl SessionLostQuery {
    pub fn report(&self, raw: &mut RawCapture) {
        // How long it took says something only if not all of it came. Else each run that shares a session with
        // another would have a note on its data, as if they had a gap.
        let is_short = !(self.errors.is_empty() && self.notes.is_empty());
        if let Some(timing) = self.timing.as_ref().filter(|_| is_short) {
            raw.drain_timing = Some(timing.clone());
        }
        for error in &self.errors {
            raw.record_etw_fault(error);
        }
        for note in &self.notes {
            raw.record_etw_note(note);
        }
    }

    pub fn include_optional(&mut self, name: &str, result: Result<(u32, u32), u32>, operation: &str) {
        if let Err(err) = result {
            self.notes.push(control_trace_error_note(name, operation, err));
        } else {
            self.include(name, result, operation);
        }
    }

    pub fn include(&mut self, name: &str, result: Result<(u32, u32), u32>, operation: &str) {
        match result {
            Ok((events, buffers)) => {
                self.events_lost = self.events_lost.saturating_add(events);
                self.buffers_lost = self.buffers_lost.saturating_add(buffers);
            }
            Err(err) => self.errors.push(control_trace_error_note(name, operation, err)),
        }
    }
}

/// Formats a `ControlTraceW` query/stop failure into a clear status note.
pub fn control_trace_error_note(session_name: &str, operation: &str, err: u32) -> String {
    format!("Windows' {session_name} session {operation} failed (error {err})")
}

/// Combines `(events_lost, buffers_lost)` results from querying or stopping the kernel and GPU
/// ETW sessions. Successful counts are summed while any `ControlTraceW` failure is preserved in
/// `errors` so callers mark affected captures blind rather than assuming zero drops.
pub fn combine_session_lost(
    kernel_name: &str,
    kernel: Result<(u32, u32), u32>,
    gpu_name: &str,
    gpu: Result<(u32, u32), u32>,
    operation: &str,
) -> SessionLostQuery {
    let mut out = SessionLostQuery::default();
    out.include(kernel_name, kernel, operation);
    out.include(gpu_name, gpu, operation);
    out
}

/// Applies a GPU PID filter update (`EnableTraceEx2`) only when `chosen` is non-empty and differs
/// from the last fully applied `current` filter. On any error (including a partial failure where
/// DXGI succeeded and DxgKrnl failed), `current` is invalidated to `None` so the next refresh
/// forces both providers to be re-applied even if `chosen` reverts to the previously cached PIDs.
pub fn apply_gpu_filter_update<E, F>(
    current: &mut Option<Vec<u32>>,
    chosen: &[u32],
    mut apply: F,
) -> Result<bool, E>
where
    F: FnMut(&[u32]) -> Result<(), E>,
{
    if chosen.is_empty() || current.as_deref() == Some(chosen) {
        return Ok(false);
    }
    if let Err(err) = apply(chosen) {
        *current = None;
        return Err(err);
    }
    *current = Some(chosen.to_vec());
    Ok(true)
}

/// Atomically snapshots the chosen GPU PIDs and the exact active capture handles participating in
/// that filter update from `runs`, updating `has_unwatched` on any capture with excluded alive PIDs.
///
/// Must be called while holding the `subscribers` lock so `chosen` and `targets` reflect one
/// consistent snapshot before `subscribers` is dropped for `EnableTraceEx2`.
pub fn snapshot_gpu_filter_targets<'a, I>(runs: I, max_pids: usize) -> (Vec<u32>, Vec<Arc<Mutex<RawCapture>>>)
where
    I: IntoIterator<Item = (&'a [u32], &'a Arc<Mutex<RawCapture>>)>,
{
    let items: Vec<(&[u32], &Arc<Mutex<RawCapture>>)> = runs.into_iter().collect();
    let alive: Vec<&[u32]> = items.iter().map(|&(pids, _)| pids).collect();
    let chosen = choose(&alive, max_pids);
    let mut targets = Vec::new();
    for (pids, raw) in items {
        if pids.iter().any(|pid| !chosen.contains(pid)) {
            lock(raw).has_unwatched = true;
        }
        if pids.iter().any(|pid| chosen.contains(pid)) {
            targets.push(Arc::clone(raw));
        }
    }
    (chosen, targets)
}

/// Serializes GPU PID filter updates under `gpu_filter`: atomically snapshots `chosen` PIDs and
/// their participating capture handles, runs `apply` without holding `subscribers`, and records
/// any `EnableTraceEx2` error directly onto those exact snapshotted capture handles without
/// re-scanning `subscribers`.
pub fn refresh_gpu_filter_serialized<S, A>(gpu_filter: &Mutex<()>, snapshot: S, apply: A)
where
    S: FnOnce() -> (Vec<u32>, Vec<Arc<Mutex<RawCapture>>>),
    A: FnOnce(&[u32]) -> Result<(), String>,
{
    let _filter = lock(gpu_filter);
    let (chosen, targets) = snapshot();
    if chosen.is_empty() {
        return;
    }
    if let Err(why) = apply(&chosen) {
        let note = format!("Windows' graphics events can't be enabled: {why}");
        for raw in targets {
            lock(&raw).record_etw_fault(&note);
        }
    }
}

/// Classifies the return code of `ProcessTrace` for a real-time ETW consumer thread.
///
/// Expected shutdown (`stopping == true`) accepts `ERROR_SUCCESS` and `ERROR_CANCELLED`; any other
/// return code or any exit while `stopping == false` produces a clear fault note so affected runs
/// are marked blind rather than falsely quiet.
pub fn classify_process_trace_exit(session_name: &str, err: u32, stopping: bool) -> Option<String> {
    if stopping {
        if matches!(err, WIN_ERROR_SUCCESS | WIN_ERROR_CANCELLED) {
            None
        } else {
            Some(format!("Windows' {session_name} event stream ended with error {err}"))
        }
    } else if err == WIN_ERROR_SUCCESS {
        Some(format!("Windows' {session_name} event stream stopped unexpectedly"))
    } else {
        Some(format!("Windows' {session_name} event stream failed with error {err}"))
    }
}

#[cfg(test)]
#[path = "etw_parse_tests.rs"]
mod tests;
