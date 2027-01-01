//! Kosmodrom kernel-region memory tracking for Lens:
//!
//! 1. Adapter-wide `RUXNWDDM_ESCAPE_KOSM_INFO` polling (`region_bytes`, `pool_used_bytes`,
//!    `region_fails`) via `D3DKMTEscape` on `gdi32.dll`, working with existing installed drivers
//!    and degrading cleanly when no `ruxnwddm` adapter is present.
//! 2. Per-process TraceLogging ETW decoding for the `Guesthouse.Ruxnwddm.Kosm` kernel provider
//!    (`KosmRegionCreate` / `KosmRegionFree`), filtered by payload PID in the consumer and
//!    replayed into a dedicated [`VramTracker`] instance.
//!
//! Scope and visibility notes:
//! - Kernel regions cover only guest-visible shared memory (`GUEST`, `WINDOW`, `PAGES`) and
//!   display `SURFACE` imports. Helper-owned private Metal heaps, buffers, and optimal textures
//!   created over the user-mode context ring (`KOSM_OP_CREATE_HEAP`, `KOSM_OP_CREATE_BUFFER`,
//!   `KOSM_OP_CREATE_TEXTURE`) never enter the guest kernel and are invisible here.
//! - User-mode drivers (Mesa/KosmicKrisp and winemetal/DXMT) suballocate smaller objects out of
//!   large shared arenas (commonly 64 MiB), so a region-create callstack names whichever caller
//!   triggered growing the arena.
//! - `SURFACE` regions (`kind == 3`) are excluded from `VramTracker` bytes because their backing
//!   is not counted in `KOSM_INFO.region_bytes` and swapchain/surface allocations are already
//!   tracked by DxgKrnl `vram.alloc`.
//! - In an x64 program that Windows emulates, the kernel's walk finds no user frames below
//!   `D3DKMTEscape`, so those regions have bytes but no caller; `allocs_without_stack` counts them.
//! - Regions created before a process's PID enters `RawCapture::pids` are missed by consumer-side
//!   PID filtering.

use super::clock::qpc_to_unix_ns;
use super::etw_parse::MAX_SANE_ALLOC_BYTES;
use super::names::Names;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_capture::{FrameName, UNKNOWN_FRAME, VramSummary, VramTracker, is_system_frame};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::mem::{offset_of, size_of};

const MIB: u64 = 1024 * 1024;
const MAX_KEPT_FRAMES: usize = 65_536;

/// Event kind emitted for Kosmodrom kernel-region accounting (separate from DxgKrnl `vram.alloc`).
pub const KOSM_REGIONS_EVENT_KIND: &str = "vram.kosm_regions";

/// TraceLogging v5 GUID for kernel provider `Guesthouse.Ruxnwddm.Kosm`:
/// `{BE858204-B66A-560D-6764-0A25CB3FFF8D}`.
pub const KOSM_ETW_PROVIDER_UUID: u128 = 0xBE858204_B66A_560D_6764_0A25CB3FFF8D;

#[cfg(windows)]
pub const GUID_RUXNWDDM_KOSM: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(KOSM_ETW_PROVIDER_UUID);

pub const KOSM_ETW_OPCODE_CREATE: u8 = 1;
pub const KOSM_ETW_OPCODE_FREE: u8 = 2;
pub const KOSM_ETW_KEYWORD_REGION: u64 = 0x1;

/// Minimum packed byte length of a `KosmRegionCreate` / `KosmRegionFree` TraceLogging payload:
/// `pid(u32) + open_serial(u32) + serial(u32) + size(u64) + kind(u32) + flags(u32)`.
pub const KOSM_REGION_EVENT_BYTES: usize = 28;

pub const KOSM_REGION_KIND_GUEST: u32 = 1;
pub const KOSM_REGION_KIND_WINDOW: u32 = 2;
pub const KOSM_REGION_KIND_SURFACE: u32 = 3;
pub const KOSM_REGION_KIND_PAGES: u32 = 4;

/// `"RXWD"` magic in `struct ruxnwddm_escape_header`.
pub const RUXNWDDM_ESCAPE_MAGIC: u32 = 0x4457_5852;
pub const RUXNWDDM_ESCAPE_VERSION: u32 = 1;
pub const RUXNWDDM_ESCAPE_KOSM_INFO: u32 = 13;
/// Sentinel written into `header.status` before `D3DKMTEscape` so a foreign driver that returns
/// success without writing the buffer is not mistaken for `ruxnwddm`.
pub const RUXNWDDM_STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;

/// Kosmodrom user-mode driver DLL stems skipped when attributing a region-create callstack to the
/// calling application frame. Kept local to Kosm region attribution so global `is_system_frame`
/// (CPU hotspots, crash dumps, hang stacks) stays unchanged.
const KOSM_DRIVER_MODULES: &[&str] = &[
    "winemetal",
    "winemetal32",
    "ruxnumd",
    "ruxnumd32",
    "ruxnd3d11",
    "ruxnd3d11_32",
    "ruxnd3d12",
    "ruxnd3d12_32",
    "ruxndxgi",
    "ruxndxgi32",
    "ruxnvk",
    "ruxnvk32",
    "ruxngl",
    "ruxngl32",
];

/// Region backing kind from `kosm_kernel_records.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KosmRegionKind {
    Guest,
    Window,
    Surface,
    Pages,
}

impl KosmRegionKind {
    pub fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            KOSM_REGION_KIND_GUEST => Some(Self::Guest),
            KOSM_REGION_KIND_WINDOW => Some(Self::Window),
            KOSM_REGION_KIND_SURFACE => Some(Self::Surface),
            KOSM_REGION_KIND_PAGES => Some(Self::Pages),
            _ => None,
        }
    }

    /// Returns `true` for shared memory regions whose bytes are counted in `KOSM_INFO.region_bytes`.
    /// `Surface` regions lie over `pvg_surface` / WDDM display allocations already tracked via
    /// DxgKrnl `vram.alloc` and are excluded here to avoid double counting.
    pub const fn is_counted_in_region_bytes(self) -> bool {
        !matches!(self, Self::Surface)
    }
}

/// Decoded payload of a `Guesthouse.Ruxnwddm.Kosm` `KosmRegionCreate` or `KosmRegionFree` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedKosmRegionEvent {
    pub is_create: bool,
    pub pid: u32,
    pub open_serial: u32,
    pub serial: u32,
    pub size: u64,
    pub kind: KosmRegionKind,
    pub flags: u32,
}

/// Parses a `KosmRegionCreate` (opcode 1) or `KosmRegionFree` (opcode 2) TraceLogging payload.
/// Accepts trailing bytes beyond [`KOSM_REGION_EVENT_BYTES`] for forward compatibility with newer drivers.
pub fn parse_kosm_region_event(opcode: u8, user_data: &[u8]) -> Option<ParsedKosmRegionEvent> {
    let is_create = match opcode {
        KOSM_ETW_OPCODE_CREATE => true,
        KOSM_ETW_OPCODE_FREE => false,
        _ => return None,
    };
    if user_data.len() < KOSM_REGION_EVENT_BYTES {
        return None;
    }
    let pid = u32::from_le_bytes(user_data[0..4].try_into().ok()?);
    let open_serial = u32::from_le_bytes(user_data[4..8].try_into().ok()?);
    let serial = u32::from_le_bytes(user_data[8..12].try_into().ok()?);
    let size = u64::from_le_bytes(user_data[12..20].try_into().ok()?);
    let kind_raw = u32::from_le_bytes(user_data[20..24].try_into().ok()?);
    let flags = u32::from_le_bytes(user_data[24..28].try_into().ok()?);

    let kind = KosmRegionKind::from_raw(kind_raw)?;
    if open_serial == 0 || serial == 0 || size > MAX_SANE_ALLOC_BYTES {
        return None;
    }
    if is_create && size == 0 {
        return None;
    }
    Some(ParsedKosmRegionEvent { is_create, pid, open_serial, serial, size, kind, flags })
}

/// Builds a 64-bit key for a Kosmodrom region from `(open_serial, serial)`.
///
/// Kept in its own `live_kosm_handles` set and dedicated [`VramTracker`] apart from DxgKrnl
/// allocation handles; combining `open_serial` and `serial` also separates equal 32-bit serials
/// across distinct context generations (and keeps all valid keys `>= 1 << 32`, disjoint from
/// 32-bit WDDM handles).
pub const fn kosm_region_key(open_serial: u32, serial: u32) -> u64 {
    ((open_serial as u64) << 32) | (serial as u64)
}

/// Raw buffered `Guesthouse.Ruxnwddm.Kosm` event stored per Lens capture run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawKosmRegionEvent {
    pub qpc: u64,
    pub pid: u32,
    pub open_serial: u32,
    pub serial: u32,
    pub size: u64,
    pub kind: KosmRegionKind,
    pub flags: u32,
    pub is_create: bool,
    pub addrs: Vec<u64>,
}

/// Filters a parsed Kosmodrom region event against a capture's `tracked_pids` using the payload
/// `ev.pid` (not the ETW header PID, since kernel-mode providers are not filtered by
/// `EVENT_FILTER_TYPE_PID` and teardown/D3 frees can run outside the owning process).
pub fn accept_kosm_region_event(
    ev: &ParsedKosmRegionEvent,
    tracked_pids: &HashSet<u32>,
    live_kosm_handles: &mut HashSet<u64>,
    max_live: usize,
) -> bool {
    if !ev.kind.is_counted_in_region_bytes() {
        return false;
    }
    let key = kosm_region_key(ev.open_serial, ev.serial);
    let pid_matches = tracked_pids.contains(&ev.pid);
    if ev.is_create {
        if !pid_matches {
            return false;
        }
        if live_kosm_handles.len() < max_live {
            live_kosm_handles.insert(key);
        }
        true
    } else if pid_matches || live_kosm_handles.contains(&key) {
        live_kosm_handles.remove(&key);
        true
    } else {
        false
    }
}

/// Dispatches a `GUID_RUXNWDDM_KOSM` ETW record into matching capture subscribers.
#[cfg(windows)]
pub fn handle_kosm_region_event(
    opcode: u8,
    qpc: u64,
    hdr_pid: u32,
    tid: u32,
    user_data: &[u8],
    extract_stack: impl FnOnce() -> Vec<u64>,
    runs: &HashMap<String, super::etw_events::Subscriber>,
) {
    use super::correlate::MAX_RAW_SAMPLES;
    use crate::exec::control::lock;

    let Some(ev) = parse_kosm_region_event(opcode, user_data) else {
        return;
    };
    if !ev.kind.is_counted_in_region_bytes() {
        return;
    }
    let mut stack_loaded = false;
    let mut extract = Some(extract_stack);
    let mut addrs = Vec::new();

    for sub in runs.values() {
        if !sub.track_vram {
            continue;
        }
        let mut raw = lock(&sub.raw);
        if ev.is_create && !raw.owns(ev.pid, qpc) {
            continue;
        }
        let accepted = {
            let mut live = lock(&sub.live_kosm_handles);
            accept_kosm_region_event(&ev, &raw.pids, &mut live, MAX_RAW_SAMPLES)
        };
        if !accepted {
            continue;
        }
        if ev.is_create && !stack_loaded {
            if let Some(f) = extract.take() {
                addrs = f();
            }
            stack_loaded = true;
        }
        if ev.is_create && hdr_pid == ev.pid && tid != 0 {
            sub.add_thread(tid, ev.pid);
        }
        if raw.kosm_region_events.len() < MAX_RAW_SAMPLES {
            raw.kosm_region_events.push(RawKosmRegionEvent {
                qpc,
                pid: ev.pid,
                open_serial: ev.open_serial,
                serial: ev.serial,
                size: ev.size,
                kind: ev.kind,
                flags: ev.flags,
                is_create: ev.is_create,
                addrs: if ev.is_create { addrs.clone() } else { Vec::new() },
            });
        } else {
            raw.drops.raw_cap_drops = raw.drops.raw_cap_drops.saturating_add(1);
        }
    }
}

/// Returns `true` when `frame` belongs to one of Kosmodrom's own user-mode driver DLLs.
pub fn is_kosm_driver_frame(frame: &str) -> bool {
    let module = frame.trim().split(['!', '+']).next().unwrap_or("").trim().to_ascii_lowercase();
    let stem = module.strip_suffix(".dll").unwrap_or(&module);
    KOSM_DRIVER_MODULES.contains(&stem)
}

/// Stack-frame selector for Kosmodrom region creations: skips Windows/system frames and Kosmodrom
/// user-mode driver DLLs to name the calling application frame that grew the region/arena, falling
/// back to the innermost Kosmodrom driver frame (then system frame) when no application frame exists.
pub struct KosmStackNames<'a> {
    names: &'a Names,
    kept: HashMap<u64, (FrameName, bool, bool)>,
}

impl<'a> KosmStackNames<'a> {
    pub fn of(names: &'a Names) -> Self {
        Self { names, kept: HashMap::new() }
    }

    pub fn frame_of(&mut self, addrs: &[u64]) -> FrameName {
        let mut driver_fallback = None;
        let mut system_fallback = None;
        for &addr in addrs {
            let (name, is_system, is_driver) = self.look_up(addr);
            if !is_system && !is_driver {
                return name;
            }
            if is_driver {
                driver_fallback.get_or_insert(name);
            } else {
                system_fallback.get_or_insert(name);
            }
        }
        driver_fallback.or(system_fallback).unwrap_or_else(|| UNKNOWN_FRAME.into())
    }

    fn look_up(&mut self, addr: u64) -> (FrameName, bool, bool) {
        if let Some(kept) = self.kept.get(&addr) {
            return kept.clone();
        }
        let name = self.names.name_of(addr);
        let found = (FrameName::from(name.as_str()), is_system_frame(&name), is_kosm_driver_frame(&name));
        if self.kept.len() < MAX_KEPT_FRAMES {
            self.kept.insert(addr, found.clone());
        }
        found
    }
}

/// Replays captured Kosmodrom region create/free events in `(qpc, !is_create)` order into a
/// dedicated [`VramTracker`] instance.
pub fn replay_kosm_region_events<F>(
    mut events: Vec<RawKosmRegionEvent>,
    sync: &ClockSync,
    mut name_stack: F,
) -> VramSummary
where
    F: FnMut(&[u64]) -> FrameName,
{
    events.sort_by_key(|ev| (ev.qpc, !ev.is_create));
    let mut tracker = VramTracker::new(None);
    for ev in events {
        if !ev.kind.is_counted_in_region_bytes() {
            continue;
        }
        let key = kosm_region_key(ev.open_serial, ev.serial);
        let ts_ns = qpc_to_unix_ns(ev.qpc, sync);
        if ev.is_create {
            if ev.size > 0 {
                tracker.on_alloc(ev.pid, key, ev.size, ts_ns, name_stack(&ev.addrs));
            }
        } else {
            tracker.on_free(ev.pid, key);
        }
    }
    tracker.summary()
}

/// How many counted region creations came without any user-mode frame.
pub fn count_without_stack(events: &[RawKosmRegionEvent]) -> u64 {
    let blind = |ev: &&RawKosmRegionEvent| {
        ev.is_create && ev.kind.is_counted_in_region_bytes() && ev.addrs.is_empty()
    };
    events.iter().filter(blind).count() as u64
}

/// Replays Kosmodrom region events using [`KosmStackNames`] so region hotspots skip past
/// `winemetal.dll` / `ruxn*.dll` to the calling application frame.
pub fn replay_kosm_region_events_named(
    events: Vec<RawKosmRegionEvent>,
    names: &Names,
    sync: &ClockSync,
) -> VramSummary {
    let mut stack_names = KosmStackNames::of(names);
    replay_kosm_region_events(events, sync, |addrs| stack_names.frame_of(addrs))
}

/// Matches `struct ruxnwddm_escape_header` in `guest/drivers/windows-pvg/ruxnwddm/ruxnwddm_escape.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuxnwddmEscapeHeader {
    pub magic: u32,
    pub version: u32,
    pub command: u32,
    pub status: u32,
}

/// Matches `struct ruxnwddm_escape_kosm_info` in `guest/drivers/windows-pvg/ruxnwddm/ruxnwddm_escape.h`.
/// Fixed-width 32/64-bit fields only so ARM64, ARM64EC, x64, and x86 WoW64 layouts match.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuxnwddmEscapeKosmInfo {
    pub header: RuxnwddmEscapeHeader,
    pub ready: u32,
    pub helper_gone: u32,
    pub helper_version: u32,
    pub helper_epoch: u32,
    pub bar4_length: u32,
    pub interrupt_messages: u32,
    pub pool_bytes: u64,
    pub pool_used_bytes: u64,
    pub contexts_open: u32,
    pub kosm_only: u32,
    pub kring_head: u64,
    pub kring_tail: u64,
    pub irqs: u64,
    pub woken: u64,
    pub waits: u64,
    pub slept: u64,
    pub timeouts: u64,
    pub doorbells: u64,
    pub regions: u64,
    pub region_bytes: u64,
    pub region_fails: u64,
    pub kring_records: u64,
    pub kring_room_waits: u64,
    pub event_binds: u64,
    pub event_signalled: u64,
    pub surfaces_enabled: u32,
    pub surfaces_waiting: u32,
    pub surfaces_made: u64,
    pub surface_frees_sent: u64,
    pub surface_frees_acked: u64,
    pub owned_shows: u64,
    pub reserved_shows: u64,
    pub shown: u64,
    pub show_refused: u64,
    pub owned_regions: u64,
    pub reserved_regions: u64,
    pub owned_fp16_regions: u64,
    pub owned_fp16_shows: u64,
    pub standard_fp16_shows: u64,
    pub fp16_scanout: u32,
    pub pad_fp16: u32,
    pub shows_wait: u64,
}

impl RuxnwddmEscapeKosmInfo {
    /// Initializes a request buffer for `RUXNWDDM_ESCAPE_KOSM_INFO` with a non-zero sentinel status.
    pub fn new_request() -> Self {
        Self {
            header: RuxnwddmEscapeHeader {
                magic: RUXNWDDM_ESCAPE_MAGIC,
                version: RUXNWDDM_ESCAPE_VERSION,
                command: RUXNWDDM_ESCAPE_KOSM_INFO,
                status: RUXNWDDM_STATUS_NOT_SUPPORTED,
            },
            ..Self::default()
        }
    }

    /// Returns `true` when `D3DKMTEscape` answered as our `ruxnwddm` adapter.
    pub fn is_valid_reply(&self) -> bool {
        self.header.magic == RUXNWDDM_ESCAPE_MAGIC && self.header.status == 0
    }
}

const _: () = {
    assert!(size_of::<RuxnwddmEscapeHeader>() == 16);
    assert!(size_of::<RuxnwddmEscapeKosmInfo>() == 304);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, ready) == 16);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, pool_bytes) == 40);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, pool_used_bytes) == 48);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, contexts_open) == 56);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, regions) == 128);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, region_bytes) == 136);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, region_fails) == 144);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, event_signalled) == 176);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, surfaces_enabled) == 184);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, owned_fp16_regions) == 264);
    assert!(offset_of!(RuxnwddmEscapeKosmInfo, shows_wait) == 296);
};

/// Single adapter-wide snapshot read from `RUXNWDDM_ESCAPE_KOSM_INFO`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KosmInfoSample {
    pub region_bytes: u64,
    pub pool_used_bytes: u64,
    pub region_fails: u64,
}

/// Accumulates periodic adapter-wide `RUXNWDDM_ESCAPE_KOSM_INFO` samples across one Lens run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KosmAdapterAccumulator {
    samples: u64,
    first_region_fails: u64,
    last: KosmInfoSample,
    peak_region_bytes: u64,
    peak_pool_used_bytes: u64,
}

impl KosmAdapterAccumulator {
    pub fn record(&mut self, sample: KosmInfoSample) {
        if self.samples == 0 {
            self.first_region_fails = sample.region_fails;
        }
        self.samples = self.samples.saturating_add(1);
        self.last = sample;
        self.peak_region_bytes = self.peak_region_bytes.max(sample.region_bytes);
        self.peak_pool_used_bytes = self.peak_pool_used_bytes.max(sample.pool_used_bytes);
    }

    pub fn samples(&self) -> u64 {
        self.samples
    }

    pub fn summary(&self) -> Option<KosmAdapterSummary> {
        (self.samples > 0).then_some(KosmAdapterSummary {
            region_bytes: self.last.region_bytes,
            peak_region_bytes: self.peak_region_bytes,
            pool_used_bytes: self.last.pool_used_bytes,
            peak_pool_used_bytes: self.peak_pool_used_bytes,
            region_fails: self.last.region_fails,
            region_fails_delta: self.last.region_fails.saturating_sub(self.first_region_fails),
            samples: self.samples,
        })
    }
}

/// Adapter-wide summary attached under `vram.kosm_regions.data.adapter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KosmAdapterSummary {
    pub region_bytes: u64,
    pub peak_region_bytes: u64,
    pub pool_used_bytes: u64,
    pub peak_pool_used_bytes: u64,
    pub region_fails: u64,
    pub region_fails_delta: u64,
    pub samples: u64,
}

impl KosmAdapterSummary {
    pub fn to_json(self) -> Value {
        json!({
            "scope": "adapter",
            "region_bytes": self.region_bytes,
            "peak_region_bytes": self.peak_region_bytes,
            "pool_used_bytes": self.pool_used_bytes,
            "peak_pool_used_bytes": self.peak_pool_used_bytes,
            "region_fails": self.region_fails,
            "region_fails_delta": self.region_fails_delta,
            "samples": self.samples,
        })
    }
}

/// Combined Kosmodrom kernel-region report for one Lens run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KosmRegionsReport {
    pub process: VramSummary,
    /// How many of the process's regions came without a user-mode callstack.
    pub allocs_without_stack: u64,
    pub adapter: Option<KosmAdapterSummary>,
}

impl KosmRegionsReport {
    /// Returns `true` if either per-process ETW region activity or adapter-wide `KOSM_INFO`
    /// counters were observed during the run.
    pub fn has_data(&self) -> bool {
        self.has_process_data() || self.adapter.is_some()
    }

    fn has_process_data(&self) -> bool {
        self.process.total_allocs > 0
    }

    pub fn to_event_data(&self) -> Value {
        let mut obj = Map::new();
        if self.has_process_data() {
            self.add_process_data(&mut obj);
        } else {
            // An older driver tells nothing of single processes, and "0 bytes" would be wrong then.
            obj.insert("scope".into(), json!("adapter"));
        }
        if let Some(adapter) = &self.adapter {
            obj.insert("adapter".into(), adapter.to_json());
        }
        Value::Object(obj)
    }

    fn add_process_data(&self, obj: &mut Map<String, Value>) {
        obj.insert("scope".into(), json!("process"));
        obj.insert("live_allocs".into(), json!(self.process.live_allocs));
        obj.insert("live_bytes".into(), json!(self.process.live_bytes));
        obj.insert("peak_bytes".into(), json!(self.process.peak_bytes));
        obj.insert("total_allocs".into(), json!(self.process.total_allocs));
        obj.insert("allocs_without_stack".into(), json!(self.allocs_without_stack));
        obj.insert("total_frees".into(), json!(self.process.total_frees));
        obj.insert(
            "hotspots".into(),
            json!(
                self.process
                    .hotspots
                    .iter()
                    .take(10)
                    .map(|h| json!({
                        "frame": h.frame,
                        "live_bytes": h.live_bytes,
                        "mb": h.live_bytes / MIB,
                        "count": h.count,
                    }))
                    .collect::<Vec<_>>()
            ),
        );
    }
}

/// Low-level WDDM adapter enumeration and escape backend so polling state transitions and
/// "no adapter" behavior can be unit-tested on any host OS.
pub trait KosmEscapeBackend {
    fn enum_adapters(&mut self) -> Vec<u32>;
    fn query_kosm_info(&mut self, adapter: u32, info: &mut RuxnwddmEscapeKosmInfo) -> bool;
    fn close_adapter(&mut self, adapter: u32);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollerState {
    Unprobed,
    Open(u32),
    Absent,
}

/// Per-session `RUXNWDDM_ESCAPE_KOSM_INFO` poller. Probes once on first poll, keeps the adapter
/// handle open for the session if `ruxnwddm` answers, closes non-matching handles immediately, and
/// degrades to a zero-cost no-op when no `ruxnwddm` adapter is present.
pub struct KosmAdapterPoller<B: KosmEscapeBackend> {
    backend: B,
    state: PollerState,
}

impl<B: KosmEscapeBackend> KosmAdapterPoller<B> {
    pub fn new(backend: B) -> Self {
        Self { backend, state: PollerState::Unprobed }
    }

    pub fn poll(&mut self) -> Option<KosmInfoSample> {
        match self.state {
            PollerState::Absent => None,
            PollerState::Open(adapter) => {
                let mut info = RuxnwddmEscapeKosmInfo::new_request();
                if self.backend.query_kosm_info(adapter, &mut info) && info.is_valid_reply() {
                    sample_if_ready(&info)
                } else {
                    self.backend.close_adapter(adapter);
                    self.state = PollerState::Absent;
                    None
                }
            }
            PollerState::Unprobed => self.probe_and_poll(),
        }
    }

    fn probe_and_poll(&mut self) -> Option<KosmInfoSample> {
        let adapters = self.backend.enum_adapters();
        let mut chosen: Option<(u32, Option<KosmInfoSample>)> = None;
        for adapter in adapters {
            if chosen.is_some() {
                self.backend.close_adapter(adapter);
                continue;
            }
            let mut info = RuxnwddmEscapeKosmInfo::new_request();
            if self.backend.query_kosm_info(adapter, &mut info) && info.is_valid_reply() {
                chosen = Some((adapter, sample_if_ready(&info)));
            } else {
                self.backend.close_adapter(adapter);
            }
        }
        match chosen {
            Some((adapter, sample)) => {
                self.state = PollerState::Open(adapter);
                sample
            }
            None => {
                self.state = PollerState::Absent;
                None
            }
        }
    }
}

impl<B: KosmEscapeBackend> Drop for KosmAdapterPoller<B> {
    fn drop(&mut self) {
        if let PollerState::Open(adapter) = self.state {
            self.state = PollerState::Absent;
            self.backend.close_adapter(adapter);
        }
    }
}

fn sample_if_ready(info: &RuxnwddmEscapeKosmInfo) -> Option<KosmInfoSample> {
    (info.ready != 0).then_some(KosmInfoSample {
        region_bytes: info.region_bytes,
        pool_used_bytes: info.pool_used_bytes,
        region_fails: info.region_fails,
    })
}

#[cfg(windows)]
mod win_kmt {
    use super::{KosmAdapterPoller, KosmEscapeBackend, RuxnwddmEscapeKosmInfo};
    use crate::broker::windows::sys::wide;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{HMODULE, LUID};
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };

    const MAX_ADAPTERS: usize = 32;
    const D3DKMT_ESCAPE_DRIVERPRIVATE: u32 = 0;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct D3dkmtAdapterInfo {
        h_adapter: u32,
        adapter_luid: LUID,
        num_of_sources: u32,
        precise_present_regions_preferred: i32,
    }

    #[repr(C)]
    struct D3dkmtEnumAdapters2 {
        num_adapters: u32,
        p_adapters: *mut D3dkmtAdapterInfo,
    }

    #[repr(C)]
    struct D3dkmtCloseAdapter {
        h_adapter: u32,
    }

    #[repr(C)]
    struct D3dkmtEscape {
        h_adapter: u32,
        h_device: u32,
        escape_type: u32,
        flags: u32,
        p_private_driver_data: *mut c_void,
        private_driver_data_size: u32,
        h_context: u32,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<D3dkmtAdapterInfo>() == 20);
        assert!(size_of::<D3dkmtEnumAdapters2>() == 16);
        assert!(size_of::<D3dkmtCloseAdapter>() == 4);
        assert!(size_of::<D3dkmtEscape>() == 32);
    };

    type FnEnumAdapters2 = unsafe extern "system" fn(*mut D3dkmtEnumAdapters2) -> i32;
    type FnCloseAdapter = unsafe extern "system" fn(*const D3dkmtCloseAdapter) -> i32;
    type FnEscape = unsafe extern "system" fn(*const D3dkmtEscape) -> i32;

    struct KmtApi {
        _module: HMODULE,
        enum_adapters2: FnEnumAdapters2,
        close_adapter: FnCloseAdapter,
        escape: FnEscape,
    }

    // SAFETY: `KmtApi` holds immutable process-lifetime DLL function pointers from `gdi32.dll`.
    unsafe impl Send for KmtApi {}
    unsafe impl Sync for KmtApi {}

    static KMT_API: OnceLock<Option<KmtApi>> = OnceLock::new();

    fn load_kmt_api() -> Option<KmtApi> {
        let name = wide("gdi32.dll");
        // SAFETY: loads strictly from `%SystemRoot%\System32`.
        let module =
            unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return None;
        }
        unsafe fn proc<T>(module: HMODULE, name: &[u8]) -> Option<T> {
            // SAFETY: `name` is NUL-terminated ASCII and `module` is a live HMODULE.
            let ptr = unsafe { GetProcAddress(module, name.as_ptr()) }?;
            // SAFETY: caller matches the exact Windows `gdi32.dll` D3DKMT ABI signature.
            Some(unsafe { std::mem::transmute_copy(&ptr) })
        }
        // SAFETY: symbol names match the exact `gdi32.dll` kernel-thunk signatures.
        unsafe {
            Some(KmtApi {
                _module: module,
                enum_adapters2: proc(module, b"D3DKMTEnumAdapters2\0")?,
                close_adapter: proc(module, b"D3DKMTCloseAdapter\0")?,
                escape: proc(module, b"D3DKMTEscape\0")?,
            })
        }
    }

    fn kmt_api() -> Option<&'static KmtApi> {
        KMT_API.get_or_init(load_kmt_api).as_ref()
    }

    pub struct WinKmtBackend;

    impl KosmEscapeBackend for WinKmtBackend {
        fn enum_adapters(&mut self) -> Vec<u32> {
            let Some(api) = kmt_api() else {
                return Vec::new();
            };
            let mut infos = [D3dkmtAdapterInfo::default(); MAX_ADAPTERS];
            let mut req =
                D3dkmtEnumAdapters2 { num_adapters: infos.len() as u32, p_adapters: infos.as_mut_ptr() };
            // SAFETY: `req.p_adapters` points to `MAX_ADAPTERS` writable `D3dkmtAdapterInfo` entries.
            let status = unsafe { (api.enum_adapters2)(&mut req) };
            if status < 0 {
                return Vec::new();
            }
            let count = (req.num_adapters as usize).min(infos.len());
            infos[..count].iter().map(|info| info.h_adapter).filter(|&h| h != 0).collect()
        }

        fn query_kosm_info(&mut self, adapter: u32, info: &mut RuxnwddmEscapeKosmInfo) -> bool {
            let Some(api) = kmt_api() else {
                return false;
            };
            let esc = D3dkmtEscape {
                h_adapter: adapter,
                h_device: 0,
                escape_type: D3DKMT_ESCAPE_DRIVERPRIVATE,
                flags: 0,
                p_private_driver_data: std::ptr::from_mut(info).cast::<c_void>(),
                private_driver_data_size: size_of::<RuxnwddmEscapeKosmInfo>() as u32,
                h_context: 0,
            };
            // SAFETY: `esc` and `info` remain valid across `D3DKMTEscape`.
            let status = unsafe { (api.escape)(&esc) };
            status >= 0
        }

        fn close_adapter(&mut self, adapter: u32) {
            if let Some(api) = kmt_api() {
                let close = D3dkmtCloseAdapter { h_adapter: adapter };
                // SAFETY: `adapter` is an open handle from `D3DKMTEnumAdapters2`.
                let _ = unsafe { (api.close_adapter)(&close) };
            }
        }
    }

    pub type KosmInfoPoller = KosmAdapterPoller<WinKmtBackend>;

    pub fn new_kosm_info_poller() -> KosmInfoPoller {
        KosmAdapterPoller::new(WinKmtBackend)
    }
}

#[cfg(windows)]
pub use win_kmt::{KosmInfoPoller, new_kosm_info_poller};

#[cfg(test)]
#[path = "etw_kosm_tests.rs"]
mod tests;
