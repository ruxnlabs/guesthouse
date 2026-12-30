//! Portable Windows ETW binary payload parsers, DxgKrnl allocation classification/deduplication,
//! and `O(log N)` nearest-stack correlation.
//!
//! Compiled unconditionally (including on Linux) so every binary decoder is unit-tested outside
//! `#[cfg(windows)]`.

use super::clock::qpc_to_unix_ns;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_capture::{FrameName, VramSummary, VramTracker};
use std::collections::{HashMap, HashSet};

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
    pub etw_events_lost: u32,
    pub etw_buffers_lost: u32,
    pub raw_cap_drops: u32,
}

impl EtwDropStats {
    pub fn total(self) -> u32 {
        self.etw_events_lost.saturating_add(self.etw_buffers_lost).saturating_add(self.raw_cap_drops)
    }
}

/// Raw `Thread/CSwitch` MOF payload fields extracted from a 64-bit kernel ETW event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedCSwitch {
    pub new_tid: u32,
    pub old_tid: u32,
}

/// Parses a Windows kernel `Thread/CSwitch` (opcode 36) user-data payload (`NewThreadId`, `OldThreadId`).
pub fn parse_cswitch_payload(bytes: &[u8]) -> Option<ParsedCSwitch> {
    if bytes.len() < 8 {
        return None;
    }
    let new_tid = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let old_tid = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    Some(ParsedCSwitch { new_tid, old_tid })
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

/// Selects the callstack addresses for a `SampleProfile` event: prefers inline extended stacks,
/// then correlated `StackWalk` frames, falling back to `[ip]` when `ip` is a user-mode PC so
/// On-CPU samples resolve even if a `StackWalk` event dropped.
pub fn select_sample_addrs(extended: &[u64], stackwalk: Option<&[u64]>, ip: u64) -> Vec<u64> {
    if !extended.is_empty() {
        return extended.to_vec();
    }
    if let Some(sw) = stackwalk
        && !sw.is_empty()
    {
        return sw.to_vec();
    }
    if ip != 0 && ip < USER_MODE_ADDR_LIMIT { vec![ip] } else { Vec::new() }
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

/// Binary-searches a timestamp-sorted per-thread stack table for the closest stack within
/// `max_diff_ns` of `ts_ns` (`O(log N)`).
pub fn find_nearest_stack(sorted: &[(u64, Vec<u64>)], ts_ns: u64, max_diff_ns: u64) -> Option<&[u64]> {
    if sorted.is_empty() {
        return None;
    }
    let idx = sorted.partition_point(|(s_ts, _)| *s_ts < ts_ns);
    let mut best: Option<(u64, &[u64])> = None;
    for cand_idx in [idx.checked_sub(1), (idx < sorted.len()).then_some(idx)].into_iter().flatten() {
        let (s_ts, addrs) = &sorted[cand_idx];
        let diff = s_ts.abs_diff(ts_ns);
        if diff <= max_diff_ns && best.is_none_or(|(b_diff, _)| diff < b_diff) {
            best = Some((diff, addrs.as_slice()));
        }
    }
    best.map(|(_, addrs)| addrs)
}

#[cfg(test)]
#[path = "etw_parse_tests.rs"]
mod tests;
