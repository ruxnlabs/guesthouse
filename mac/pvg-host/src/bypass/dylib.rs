// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Kosmodrom's real consumer: `libkosm_host.dylib`, built from Mesa's
//! `src/kosmickrisp/bridge/remote/host/` (its C interface is `kosm_host.h` there, ABI 2, with the
//! display's `show` and `kosm_host_shown`, since protocol 1.8 `display` and `kosm_host_modes`, and
//! since 1.9 `kosm_host_own_surface_texture` for surfaces the dylib keeps itself, where the dylib
//! has them). A
//! `libkosm_host.dylib` beside this program (an app's `Contents/Helpers/`) is taken, since the
//! app's agent starts this program with launchd's environment, where no variable of ours can be
//! put for one machine; its pipeline archive is then
//! `kosm/machines/<vm_id>/kosm-pipelines.mtl4archive` in the app's support folder. `GUESTHOUSE_KOSM_HOST` names another path, and set but empty turns it off. It is
//! loaded with `dlopen` and its interface checked before READY ([`check`]), so a dylib that does not
//! fit is never offered to the guest.
//!
//! This side hands the dylib what it cannot get itself: the device page and the kernel block as
//! places in this process, the doorbell's file, a way from guest addresses to places
//! ([`memory::host_pointer`]) and one to raise vector 2. The dylib runs its own threads (one ring
//! thread, one encode thread a context queue) until [`Running`] is dropped.

mod stats;
mod vk_sibling;

use super::memory;
use super::transport::Setup;
use super::{Raise, Taken};
use crate::display::{Glyph, Mode, ShownSurface};
use crate::export::{Show, ShowTold, Shown};
use crate::guest_memory::GuestMemory;
use crate::guest_ram::HostMem;
use crate::lens::LensHandle;
use crate::own;
use guesthouse_helper_mac::lens_log::PipelineCounts;
#[cfg(test)]
use stats::Stats;
use stats::{StatsFn, report};
use std::collections::HashMap;
use std::ffi::{CStr, CString, OsString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use vk_sibling::preload_sibling_vk;
#[cfg(test)]
use vk_sibling::{SIBLING_VK, resolve_sibling_vk_path};

/// The environment variable that names the dylib.
pub const ENV: &str = "GUESTHOUSE_KOSM_HOST";
/// The pipeline archive's path for the dylib (empty: none); unset: the dylib's default.
pub const ENV_ARCHIVE: &str = "GUESTHOUSE_KOSM_ARCHIVE";
/// Milliseconds between two lines of the dylib's counters on stderr (only while they move);
/// unset or 0: none.
pub const ENV_STATS_MS: &str = "GUESTHOUSE_KOSM_STATS_MS";

const ABI: u32 = 2;
const KOSM_HOST_OWNED_SCANOUT_LINEAR_FP16: u64 = 1 << 0;
const KOSM_HOST_OWNED_SCANOUT_HDR10: u64 = 1 << 1;
const KOSM_HOST_OWNED_SCANOUT_ZERO_COPY: u64 = 1 << 2;
const KOSM_HOST_OWNED_SCANOUT_HDR10_V2: u64 = 1 << 3;
const HOST_PAGE: u64 = 16384;
const REGION_GUEST: u32 = 1;
const REGION_WINDOW: u32 = 2;

type MapFn = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u64, u64) -> *mut c_void;
type UnmapFn = unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_void, u64);
type IrqFn = unsafe extern "C" fn(*mut c_void);
type LogFn = unsafe extern "C" fn(*mut c_void, c_int, *const c_char);
type ShowFn = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u64);
type ShowWaitFn = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u64, *mut c_void, u64);
type DisplayFn = unsafe extern "C" fn(*mut c_void, *const DisplayEvent);

/// `struct kosm_host_display_event` of kosm_host.h: what the guest's kernel says of the display
/// besides its frames (protocol 1.8).
#[repr(C)]
struct DisplayEvent {
    kind: u32,
    flags: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    hot_x: u32,
    hot_y: u32,
    mapping_id: u32,
    pad: u32,
    glyph: *const u8,
}

const DISPLAY_TAKE: u32 = 1;
const DISPLAY_CURSOR: u32 = 2;
const DISPLAY_UNSHOW: u32 = 3;
const CURSOR_SHOWN: u32 = 1;
const CURSOR_GLYPH: u32 = 2;
/// `KOSM_CURSOR_MOST_SIDE` and `KOSM_MODES_MOST` of kosm_protocol.h.
const CURSOR_MOST_SIDE: u32 = 256;
const MODES_MOST: usize = 12;

/// `struct kosm_host_config` of kosm_host.h, field for field.
#[repr(C)]
struct Config {
    struct_size: u32,
    abi: u32,
    device_page: *mut c_void,
    kernel_block: *mut c_void,
    kernel_block_size: u64,
    doorbell_fd: i32,
    helper_epoch: u32,
    counter_offset: i64,
    user: *mut c_void,
    map: Option<MapFn>,
    unmap: Option<UnmapFn>,
    raise_irq: Option<IrqFn>,
    log: Option<LogFn>,
    log_level: i32,
    spin_us: u32,
    nap_us: u32,
    naps: u32,
    pad0: u32,
    archive_path: *const c_char,
    retain_surface: Option<unsafe extern "C" fn(*mut c_void, u32) -> *mut c_void>,
    /// The display (protocol 1.7). A dylib from before it reads the structure up to here.
    show: Option<ShowFn>,
    /// The rest of the display (protocol 1.8), for a dylib that has `kosm_host_modes`.
    display: Option<DisplayFn>,
    /// Host exporter formats for owned surfaces. Older dylibs read only their known prefix.
    owned_scanout_flags: u64,
    /// Optional K_SHOW callback carrying a retained `MTLSharedEvent` to wait on before reading the
    /// surface (`KOSM_FEATURE_SHOW_WAIT`). Older dylibs ignore fields past `owned_scanout_flags`.
    show_wait: Option<ShowWaitFn>,
    /// Size in bytes of BAR 2 shared hostmem (`0` if disabled). Older dylibs ignore fields past
    /// `show_wait`.
    pub hostmem_bytes: u64,
}

type AbiFn = unsafe extern "C" fn() -> u32;
/// `struct kosm_host_pipeline_counts`.
#[repr(C)]
#[derive(Default)]
struct HostPipelineCounts {
    queued: u64,
    built: u64,
    refused: u64,
    libraries_refused: u64,
    archive_hits: u64,
    build_ns: u64,
    build_max_ns: u64,
    waits: u64,
    wait_ns: u64,
    wait_max_ns: u64,
    archive_open_ns: u64,
}

type StartFn = unsafe extern "C" fn(*const Config) -> *mut c_void;
type StopFn = unsafe extern "C" fn(*mut c_void);
type PipelineCountsFn = unsafe extern "C" fn(*mut c_void, *mut HostPipelineCounts);
type GpuBusyFn = unsafe extern "C" fn(*const c_void) -> f64;
type ShownFn = unsafe extern "C" fn(*mut c_void, u64, c_int);
type ModesFn = unsafe extern "C" fn(*mut c_void, *const u64, u32);
type OwnTextureFn = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void;
type OwnIoSurfaceFn = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void;
type SetClockFn = unsafe extern "C" fn(*mut c_void, i64);
type VdecBindFn = unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32, u32, u32, u64) -> c_int;
type VdecUnbindFn = unsafe extern "C" fn(*mut c_void, u32) -> c_int;

struct OpenGate {
    told: ShownFn,
    texture: Option<OwnTextureFn>,
    iosurface: Option<OwnIoSurfaceFn>,
    host: Handle,
}

/// The way an answer to a shown surface takes to the dylib (`kosm_host_shown`), open while the
/// dylib runs. The export's thread answers through it, and may still hold it when the dylib has
/// been stopped: the answer then goes nowhere.
#[derive(Default)]
struct Gate(Mutex<Option<OpenGate>>);

impl Gate {
    fn tell(&self, seq: u64, shown: bool) {
        let open = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(gate) = &*open {
            // SAFETY: the host is live while the gate holds it: `Running` shuts the gate, under
            // this lock, before it stops the dylib.
            unsafe { (gate.told)(gate.host.0, seq, c_int::from(shown)) };
        }
    }

    /// Fetches the dylib's texture (protocol 1.9) and optional zero-copy helper-owned
    /// `IOSurfaceRef` for `surface` under a single gate lock acquisition.
    fn own_handles(
        &self,
        surface: ShownSurface,
        want_iosurface: bool,
    ) -> (Option<own::Texture>, Option<own::IoSurface>) {
        let open = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(gate) = open.as_ref() else {
            return (None, None);
        };
        // SAFETY: the host is live while the gate holds it, and each call hands back a retained
        // handle (+1) or null.
        let texture = gate.texture.and_then(|f| unsafe {
            own::Texture::from_retained(f(
                gate.host.0,
                surface.mapping,
                surface.width,
                surface.height,
                surface.pitch,
            ))
        });
        let iosurface = if want_iosurface {
            gate.iosurface.and_then(|f| unsafe {
                own::IoSurface::from_retained(f(
                    gate.host.0,
                    surface.mapping,
                    surface.width,
                    surface.height,
                    surface.pitch,
                ))
            })
        } else {
            None
        };
        (texture, iosurface)
    }
}

/// What the callbacks reach: kept in a box whose address the dylib holds until it stopped.
struct Shared {
    memory: GuestMemory,
    hostmem: Option<HostMem>,
    raise: Raise,
    /// The frame export's thread, which shows a surface, and the way back for its answer.
    export: Option<Mutex<Sender<Shown>>>,
    gate: Arc<Gate>,
    /// Cached flip acknowledgement closure pointing at `gate`, avoiding a per-frame `Arc` alloc.
    told: ShowTold,
    /// Cached `GUESTHOUSE_KOSM_ZERO_COPY_SCANOUT` flag so `show_inner` never probes the env.
    zero_copy_enabled: bool,
    /// Whether the guest has made Kosmodrom all of its display (protocol 1.8).
    taken: Arc<Taken>,
    lens: LensHandle,
}

fn gate_told(gate: &Arc<Gate>) -> ShowTold {
    let gate = Arc::clone(gate);
    Arc::new(move |seq, shown| gate.tell(seq, shown))
}

/// The dylib running; dropping it stops the dylib's threads first.
pub struct Running {
    host: *mut c_void,
    stop: StopFn,
    gpu_busy: Option<GpuBusyFn>,
    /// `kosm_host_modes`, if the dylib has it and the display is offered whole.
    modes: Option<ModesFn>,
    /// `kosm_host_set_clock`, optional for live clock updates after SETUP.
    set_clock: Option<SetClockFn>,
    _shared: Box<Shared>,
    _doorbell: Option<OwnedFd>,
    _archive: Option<CString>,
    reporter: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>,
    gate: Arc<Gate>,
}

/// The host handle for another thread: the reporter's, joined before the dylib stops, and the
/// gate's, shut before it does, and Lens's, which it lets go of before it does.
struct Handle(*mut c_void);
// SAFETY: kosm_host_stats and kosm_host_shown may be called from any thread while the host runs.
unsafe impl Send for Handle {}

// SAFETY: the dylib's handle may be used from any thread (kosm_host.h); the rest is owned.
unsafe impl Send for Running {}

impl Running {
    pub fn gpu_busy_percent(&self) -> Option<f64> {
        let measure = self.gpu_busy?;
        // SAFETY: this is the live host returned by this dylib's kosm_host_start.
        let percent = unsafe { measure(self.host) };
        (0.0..=100.0).contains(&percent).then_some(percent)
    }

    /// Writes the display's mode list where a guest that took the display reads it (the kernel
    /// block), the first mode the window's size. `false` if this dylib has no such display.
    pub fn modes(&self, list: &[Mode]) -> bool {
        let Some(modes) = self.modes else { return false };
        let words: Vec<u64> = list
            .iter()
            .take(MODES_MOST)
            .map(|mode| u64::from(mode.width) | u64::from(mode.height) << 16 | u64::from(mode.hertz) << 32)
            .collect();
        // SAFETY: the host is live until `self` drops, the words are as many as the count says,
        // and this is the one thread that calls it (the device's own).
        unsafe { modes(self.host, words.as_ptr(), words.len() as u32) };
        true
    }

    /// Updates the running dylib's clock calibration when a CLOCK message arrives after SETUP.
    /// Returns `true` if the dylib exports `kosm_host_set_clock` and was updated.
    pub fn set_clock(&self, counter_offset: u64) -> bool {
        let Some(set_clock) = self.set_clock else { return false };
        // SAFETY: the host is live until `self` drops; `kosm_host_set_clock` is thread-safe.
        unsafe { set_clock(self.host, counter_offset as i64) };
        true
    }

    #[cfg(test)]
    pub(super) fn for_clock_test(memory: GuestMemory, stop: StopFn, set_clock: Option<SetClockFn>) -> Self {
        let gate = Arc::new(Gate::default());
        let told = gate_told(&gate);
        let shared = Box::new(Shared {
            memory,
            hostmem: None,
            raise: Arc::new(|| {}),
            export: None,
            gate: Arc::clone(&gate),
            told,
            zero_copy_enabled: false,
            taken: Arc::new(Taken::new()),
            lens: LensHandle::disabled(),
        });
        Self {
            host: ptr::dangling_mut(),
            stop,
            gpu_busy: None,
            modes: None,
            set_clock,
            _shared: shared,
            _doorbell: None,
            _archive: None,
            reporter: None,
            gate,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.reporter.take() {
            stop.store(true, Ordering::Relaxed);
            let _ = thread.join();
        }
        // No answer reaches the dylib from here on.
        *self.gate.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        // Nor does Lens ask it for its counts.
        self._shared.lens.detach_pipelines();
        // SAFETY: `host` came from kosm_host_start and is stopped once; after it returns the
        // dylib calls none of the callbacks, so `_shared` may go.
        unsafe { (self.stop)(self.host) }
        self._shared.lens.poll_kosm_faults();
        self._shared.lens.detach_kosm();
    }
}

unsafe extern "C" fn map(
    user: *mut c_void,
    ctx: u32,
    region: u32,
    kind: u32,
    at: u64,
    size: u64,
) -> *mut c_void {
    // SAFETY: `user` is the `Shared` box `Running` holds while the dylib runs.
    let shared = unsafe { &*(user as *const Shared) };
    if size == 0 {
        return ptr::null_mut();
    }
    match kind {
        REGION_GUEST => {
            let mapped = memory::host_pointer(&shared.memory, at, size)
                .or_else(|| shared.hostmem.as_ref().and_then(|hm| hm.guest_pointer(at, size)));
            if mapped.is_some()
                && shared.lens.is_enabled()
                && region == 0
                && size >= crate::lens::KOSM_CTX_HEADER_SIZE as u64
            {
                shared.lens.observe_kosm_ctx_map(&shared.memory, ctx, at, size);
            }
            mapped.map_or(ptr::null_mut(), |place| place.cast())
        }
        REGION_WINDOW => shared
            .hostmem
            .as_ref()
            .and_then(|hm| hm.window_pointer(at, size))
            .map_or(ptr::null_mut(), |place| place.cast()),
        _ => ptr::null_mut(),
    }
}

unsafe extern "C" fn raise_irq(user: *mut c_void) {
    // SAFETY: as in `map`.
    let shared = unsafe { &*(user as *const Shared) };
    shared.lens.poll_kosm_faults();
    (shared.raise)();
}

/// Computes the HDR10 bits for `owned_scanout_flags` from `GUESTHOUSE_KOSM_HDR10` and `hdr_enabled`:
/// - env `1`/`true`/`on`: `HDR10 | HDR10_V2` (explicit legacy bit 17 opt-in)
/// - env `0`/`false`/`off`: `0` (explicit kill-switch)
/// - env unset/other: `HDR10_V2` if `hdr_enabled` (resolved from `--hdr` / host display), else `0`
fn hdr10_flags(hdr_enabled: bool) -> u64 {
    hdr10_flags_from_env(
        guesthouse_helper_mac::environment::text("GUESTHOUSE_KOSM_HDR10").as_deref(),
        hdr_enabled,
    )
}

fn hdr10_flags_from_env(val: Option<&str>, hdr_enabled: bool) -> u64 {
    match val.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("0" | "false" | "off") => 0,
        Some("1" | "true" | "on") => KOSM_HOST_OWNED_SCANOUT_HDR10 | KOSM_HOST_OWNED_SCANOUT_HDR10_V2,
        _ => {
            if hdr_enabled {
                KOSM_HOST_OWNED_SCANOUT_HDR10_V2
            } else {
                0
            }
        }
    }
}

/// Maps a known Metal format to its matching export slot. RGhA carries linear scRGB.
fn show_format(mtl_format: u32) -> Option<u32> {
    const MTL_PIXEL_FORMAT_BGRA8_UNORM: u32 = 80;
    const MTL_PIXEL_FORMAT_RGBA16_FLOAT: u32 = 115;
    // The negotiated host callback tags packed RGB/BGR with the wire transfer.
    const RGB10_PQ: u32 = 90 | (1 << 31);
    const BGR10_PQ: u32 = 94 | (1 << 31);
    match mtl_format {
        RGB10_PQ => Some(crate::export::FORMAT_L10B),
        BGR10_PQ => Some(crate::export::FORMAT_L10R),
        MTL_PIXEL_FORMAT_BGRA8_UNORM | 90 | 94 => Some(crate::export::FORMAT_BGRA),
        MTL_PIXEL_FORMAT_RGBA16_FLOAT => Some(crate::export::FORMAT_RGHA),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn show_inner(
    shared: &Shared,
    mapping: u32,
    width: u32,
    height: u32,
    pitch: u32,
    format: u32,
    seq: u64,
    wait: Option<(own::WaitEvent, u64)>,
) {
    let Some(format) = show_format(format) else {
        shared.gate.tell(seq, false);
        return;
    };
    let surface = ShownSurface { mapping, width, height, pitch };
    // One the dylib keeps itself comes with the dylib's texture over it; without that texture
    // there is nothing to show it from. When zero-copy scanout is active, it may also carry a
    // retained `IOSurfaceRef` for direct blit-free publish.
    let is_own = mapping & own::OWN != 0;
    let (texture, iosurface) =
        if is_own { shared.gate.own_handles(surface, shared.zero_copy_enabled) } else { (None, None) };
    let sent = (!is_own || texture.is_some())
        && shared.export.as_ref().is_some_and(|export| {
            let export = export.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let show =
                Show { surface, format, seq, told: Arc::clone(&shared.told), texture, iosurface, wait };
            export.send(Shown::Surface(show)).is_ok()
        });
    if !sent {
        shared.gate.tell(seq, false);
    }
}

/// `kosm_host_show_fn`: the guest's kernel says the display shows this surface from now on. The
/// words are the guest's; the export's thread checks them against the library's texture before it reads
/// anything, and answers through the gate. With no export thread left the answer is "not shown".
unsafe extern "C" fn show(
    user: *mut c_void,
    mapping: u32,
    width: u32,
    height: u32,
    pitch: u32,
    format: u32,
    seq: u64,
) {
    // SAFETY: as in `map`.
    let shared = unsafe { &*(user as *const Shared) };
    show_inner(shared, mapping, width, height, pitch, format, seq, None);
}

/// `kosm_host_show_wait_fn`: like `show`, plus an optional retained `MTLSharedEvent` and value
/// that the export queue waits on before reading the surface.
unsafe extern "C" fn show_wait(
    user: *mut c_void,
    mapping: u32,
    width: u32,
    height: u32,
    pitch: u32,
    format: u32,
    seq: u64,
    wait_event: *mut c_void,
    wait_value: u64,
) {
    // SAFETY: as in `map`; `wait_event`, if non-null, is retained once for us by the dylib.
    let wait = unsafe { own::WaitEvent::from_retained(wait_event) }
        .filter(|_| wait_value > 0)
        .map(|event| (event, wait_value));
    let shared = unsafe { &*(user as *const Shared) };
    show_inner(shared, mapping, width, height, pitch, format, seq, wait);
}

/// `kosm_host_display_fn`: the guest's kernel says whose the display is, where its cursor is, or
/// that it gives a surface up. The dylib has checked the record's own words; the glyph is its copy
/// and lives for the call.
unsafe extern "C" fn display(user: *mut c_void, event: *const DisplayEvent) {
    // SAFETY: as in `map`; the event is the dylib's for the call.
    let (shared, event) = unsafe { (&*(user as *const Shared), &*event) };
    let tell = |word: Shown| {
        if let Some(export) = &shared.export {
            let _ = export.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).send(word);
        }
    };
    match event.kind {
        DISPLAY_TAKE => shared.taken.set(event.flags == 1),
        DISPLAY_CURSOR => {
            let sides = 1..=CURSOR_MOST_SIDE;
            if event.flags & CURSOR_GLYPH != 0
                && !event.glyph.is_null()
                && sides.contains(&event.width)
                && sides.contains(&event.height)
            {
                let bytes = event.width as usize * event.height as usize * 4;
                // SAFETY: the dylib's copy is width * height * 4 bytes (kosm_host.h).
                let pixels = unsafe { std::slice::from_raw_parts(event.glyph, bytes) }.to_vec();
                tell(Shown::CursorGlyph(Glyph {
                    width: event.width,
                    height: event.height,
                    hot_x: event.hot_x,
                    hot_y: event.hot_y,
                    pixels,
                }));
            }
            tell(Shown::Cursor { x: event.x, y: event.y, shown: event.flags & CURSOR_SHOWN != 0 });
        }
        DISPLAY_UNSHOW => tell(Shown::Forget(event.mapping_id)),
        _ => {}
    }
}

/// The guest's pipelines so far. Only until the dylib stops, which [`LensHandle::detach_pipelines`] comes before.
fn pipelines_of(host: &Handle, counts: PipelineCountsFn) -> PipelineCounts {
    let mut of_host = HostPipelineCounts::default();
    // SAFETY: `host` is the running dylib's, and `of_host` has the fields that kosm_host.h names.
    unsafe { counts(host.0, &mut of_host) };
    PipelineCounts {
        queued: of_host.queued,
        built: of_host.built,
        refused: of_host.refused,
        libraries_refused: of_host.libraries_refused,
        archive_hits: of_host.archive_hits,
        build_ns: of_host.build_ns,
        build_max_ns: of_host.build_max_ns,
        waits: of_host.waits,
        wait_ns: of_host.wait_ns,
        wait_max_ns: of_host.wait_max_ns,
        archive_open_ns: of_host.archive_open_ns,
    }
}

unsafe extern "C" fn log(user: *mut c_void, level: c_int, line: *const c_char) {
    // SAFETY: the dylib passes a NUL-terminated line and `user` is `Shared` while running.
    let text = unsafe { CStr::from_ptr(line) }.to_string_lossy();
    eprintln!("pvg-host: kosm[{level}]: {text}");
    if !user.is_null() {
        // SAFETY: as above.
        unsafe { &*(user as *const Shared) }.lens.record_kosm_log(level, text.as_ref());
    }
}

fn symbol<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T, String> {
    // SAFETY: `handle` is a live dlopen handle; the name is NUL-terminated.
    let found = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if found.is_null() {
        return Err(format!("the dylib has no {}", name.to_string_lossy()));
    }
    // SAFETY: T is the function pointer type kosm_host.h gives that symbol.
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&found) })
}

/// A tuning number of kosm_host_config from the environment (the ring thread's spin and naps);
/// unset or not a number: 0, the dylib's default.
fn tuning(name: &str) -> u32 {
    guesthouse_helper_mac::environment::text(name).and_then(|value| value.parse().ok()).unwrap_or(0)
}

/// The file name of the dylib when it comes beside this program.
pub const BUNDLED: &str = "libkosm_host.dylib";

/// The dylib's path: the environment's if it names one (set but empty: none), else the one beside
/// this program if it is there.
pub fn wanted() -> Option<std::ffi::OsString> {
    choose(guesthouse_helper_mac::environment::development(ENV), bundled)
}

/// The variable's value if it is set (empty: none), else what `beside` finds.
fn choose(
    variable: Option<std::ffi::OsString>,
    beside: impl FnOnce() -> Option<std::path::PathBuf>,
) -> Option<std::ffi::OsString> {
    match variable {
        Some(path) => Some(path).filter(|path| !path.is_empty()),
        None => beside().map(std::path::PathBuf::into_os_string),
    }
}

/// `libkosm_host.dylib` beside this program, if it is a file there.
fn bundled() -> Option<std::path::PathBuf> {
    let path = std::env::current_exe().ok()?.parent()?.join(BUNDLED);
    path.is_file().then_some(path)
}

/// Resolves symlinks in the deepest existing ancestor of `path`, preserving any trailing
/// components that have not been created yet so runtime paths match canonicalized Seatbelt rules.
fn canonicalize_best_effort(path: PathBuf) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(&path) {
        return canon;
    }
    let mut missing = Vec::new();
    let mut cur = path.as_path();
    while let Some(name) = cur.file_name() {
        missing.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return path;
        };
        if parent.as_os_str().is_empty() {
            return path;
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for seg in missing.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
        cur = parent;
    }
    path
}

fn canonicalize_env_archive(raw: Option<OsString>) -> Option<OsString> {
    raw.map(|value| {
        if value.is_empty() { value } else { canonicalize_best_effort(PathBuf::from(value)).into_os_string() }
    })
}

/// Resolves the per-VM pipeline archive root directory strictly before Metal device initialization.
pub fn prepare_archive_root(_path: &std::ffi::OsStr) -> Option<PathBuf> {
    let env_archive = canonicalize_env_archive(guesthouse_helper_mac::environment::development(ENV_ARCHIVE));
    let support = default_support_dir();
    let vm_id = crate::sandbox::active_vm_id();
    resolve_archive_root_with(env_archive.as_deref(), support.as_deref(), &vm_id)
}

/// Finalizes the GPU-family-keyed pipeline archive path before sandboxing, prunes stale OS/GPU
/// keys inside the VM's folder, seeds from the shared cache if cold, and caches the path for
/// `libkosm_host` so `start` never probes outside the sandbox.
pub fn finalize_archive(_path: &std::ffi::OsStr, gpu_key: &str) -> Option<PathBuf> {
    let env_archive = canonicalize_env_archive(guesthouse_helper_mac::environment::development(ENV_ARCHIVE));
    let support = default_support_dir();
    let vm_id = crate::sandbox::active_vm_id();
    let (archive_path, dir) =
        resolve_archive_with_key(env_archive.as_deref(), support.as_deref(), &vm_id, gpu_key);
    if env_archive.is_none()
        && let Some(ref support_dir) = support
    {
        let vm_root = crate::sandbox::archive_dir_for_vm(support_dir, &vm_id);
        if let Some(keyed_dir) = crate::sandbox::cache_key::vm_keyed_archive_dir(support_dir, &vm_id, gpu_key)
            && let Err(why) = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&keyed_dir)
        {
            eprintln!("pvg-host: kosm: no folder {} for the pipeline archive: {why}", keyed_dir.display());
        }
        let pruned = crate::sandbox::cache_key::prune_stale_cache_keys(&vm_root, gpu_key);
        if pruned > 0 {
            eprintln!("pvg-host: kosm: pruned {pruned} stale GPU/OS pipeline cache folder(s)");
        }
        match crate::sandbox::cache_key::seed_vm_archive_from_shared(support_dir, &vm_id, gpu_key) {
            crate::sandbox::cache_key::SeedOutcome::Seeded { bytes } => {
                eprintln!("pvg-host: kosm: seeded {bytes}-byte pipeline archive for {gpu_key}");
            }
            crate::sandbox::cache_key::SeedOutcome::Refused(why) => {
                eprintln!("pvg-host: kosm: shared pipeline archive seed skipped: {why}");
            }
            crate::sandbox::cache_key::SeedOutcome::AlreadyWarm
            | crate::sandbox::cache_key::SeedOutcome::NoSharedSeed => {}
        }
    } else if let Some(ref folder) = dir
        && let Err(why) = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)
    {
        eprintln!("pvg-host: kosm: no folder {} for the pipeline archive: {why}", folder.display());
    }
    let canon_archive = archive_path.map(|cpath| {
        if cpath.as_bytes().is_empty() {
            return cpath;
        }
        let resolved = canonicalize_best_effort(PathBuf::from(std::ffi::OsStr::from_bytes(cpath.as_bytes())));
        CString::new(resolved.as_os_str().as_bytes()).unwrap_or(cpath)
    });
    let _ = ARCHIVE_CACHED.set(canon_archive);
    dir.map(canonicalize_best_effort)
}

static ARCHIVE_CACHED: OnceLock<Option<CString>> = OnceLock::new();

fn default_support_dir() -> Option<PathBuf> {
    guesthouse_helper_mac::environment::development("GUESTHOUSE_SUPPORT_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join("Library/Application Support/Guesthouse"))
        })
        .map(canonicalize_best_effort)
}

fn resolve_archive(_path: &std::ffi::OsStr) -> (Option<CString>, Option<PathBuf>) {
    let env_archive = guesthouse_helper_mac::environment::development(ENV_ARCHIVE);
    let support = default_support_dir();
    let vm_id = crate::sandbox::active_vm_id();
    let key = crate::sandbox::cache_key::current_cache_key();
    resolve_archive_with_key(env_archive.as_deref(), support.as_deref(), &vm_id, &key)
}

fn resolve_archive_root_with(
    env_archive: Option<&std::ffi::OsStr>,
    support_dir: Option<&Path>,
    vm_id: &str,
) -> Option<PathBuf> {
    if let Some(value) = env_archive {
        return (!value.is_empty()).then(|| Path::new(value).parent().map(Path::to_path_buf)).flatten();
    }
    let support = support_dir?;
    Some(crate::sandbox::archive_dir_for_vm(support, vm_id))
}

fn resolve_archive_with_key(
    env_archive: Option<&std::ffi::OsStr>,
    support_dir: Option<&Path>,
    vm_id: &str,
    gpu_key: &str,
) -> (Option<CString>, Option<PathBuf>) {
    if let Some(value) = env_archive {
        let dir = (!value.is_empty()).then(|| Path::new(value).parent().map(Path::to_path_buf)).flatten();
        return (CString::new(value.as_bytes()).ok(), dir);
    }
    let Some(support) = support_dir else {
        return (None, None);
    };
    let vm_root = crate::sandbox::archive_dir_for_vm(support, vm_id);
    let archive_path = crate::sandbox::cache_key::vm_keyed_archive_path(support, vm_id, gpu_key)
        .unwrap_or_else(|| vm_root.join(crate::sandbox::cache_key::ARCHIVE_FILENAME));
    let cpath = CString::new(archive_path.as_os_str().as_bytes()).ok();
    (cpath, Some(vm_root))
}

fn archive(path: &std::ffi::OsStr) -> Option<CString> {
    if let Some(cached) = ARCHIVE_CACHED.get() {
        return cached.clone();
    }
    let (cpath, dir) = resolve_archive(path);
    if let Some(folder) = dir {
        let target = cpath
            .as_ref()
            .and_then(|c| c.to_str().ok())
            .and_then(|s| Path::new(s).parent().map(Path::to_path_buf))
            .unwrap_or(folder);
        if let Err(why) = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&target) {
            eprintln!("pvg-host: kosm: no folder {} for the pipeline archive: {why}", target.display());
        }
    }
    cpath
}

/// The dylib's functions, once it is loaded and of this helper's interface.
#[derive(Clone, Copy)]
struct Symbols {
    start: StartFn,
    stop: StopFn,
    gpu_busy: Option<GpuBusyFn>,
    /// `kosm_host_pipeline_counts`: without it Lens doesn't hear of the guest's pipelines.
    pipeline_counts: Option<PipelineCountsFn>,
    stats: StatsFn,
    /// `kosm_host_shown`, which a dylib has since protocol 1.7: without it there is no display.
    shown: Option<ShownFn>,
    /// `kosm_host_modes`, which a dylib has since protocol 1.8: without it the display is not
    /// offered whole.
    modes: Option<ModesFn>,
    /// `kosm_host_own_surface_texture`, which a dylib has since protocol 1.9: without it a surface
    /// the dylib keeps itself cannot be shown.
    own_texture: Option<OwnTextureFn>,
    /// `kosm_host_own_surface_iosurface`, optional for zero-copy direct IOSurface scanout.
    own_iosurface: Option<OwnIoSurfaceFn>,
    /// `kosm_host_set_clock`, optional for live clock updates on a running dylib.
    set_clock: Option<SetClockFn>,
    /// Optional zero-copy video decode IOSurface binding hooks (`KOSM_FEATURE_VDEC_IOSURFACE`).
    vdec_bind: Option<VdecBindFn>,
    vdec_unbind: Option<VdecUnbindFn>,
}

/// Loads the dylib at `path` (once per path; cached so post-sandbox `start` never calls `dlopen`)
/// and checks its interface. Also preloads optional sibling `libvulkan_kosmickrisp.dylib` before
/// Seatbelt entry so Split-ICD `dlopen` hits the already-mapped image cleanly.
fn load(path: &std::ffi::OsStr) -> Result<Symbols, String> {
    static LOADED: OnceLock<Mutex<HashMap<OsString, Symbols>>> = OnceLock::new();
    let cache = LOADED.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&syms) = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(path) {
        return Ok(syms);
    }
    let cpath = CString::new(path.as_bytes()).map_err(|_| "a dylib path with a NUL")?;
    // SAFETY: a NUL-terminated path; the handle is never closed (the dylib's threads and Metal's
    // stay with the process).
    let handle = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        // SAFETY: dlerror's string is valid until the next dl call on this thread.
        let why = unsafe { CStr::from_ptr(libc::dlerror()) }.to_string_lossy().into_owned();
        return Err(format!("dlopen {}: {why}", cpath.to_string_lossy()));
    }
    let abi: AbiFn = symbol(handle, c"kosm_host_abi")?;
    // SAFETY: kosm_host_abi takes nothing.
    let found = unsafe { abi() };
    if found != ABI {
        return Err(format!("{} speaks interface {found}, this helper {ABI}", cpath.to_string_lossy()));
    }
    let start: StartFn = symbol(handle, c"kosm_host_start")?;
    preload_sibling_vk(start as *const c_void, Path::new(path));
    let syms = Symbols {
        start,
        stop: symbol(handle, c"kosm_host_stop")?,
        stats: symbol(handle, c"kosm_host_stats")?,
        gpu_busy: symbol(handle, c"kosm_host_gpu_busy_percent").ok(),
        pipeline_counts: symbol(handle, c"kosm_host_pipeline_counts").ok(),
        shown: symbol(handle, c"kosm_host_shown").ok(),
        modes: symbol(handle, c"kosm_host_modes").ok(),
        own_texture: symbol(handle, c"kosm_host_own_surface_texture").ok(),
        own_iosurface: symbol(handle, c"kosm_host_own_surface_iosurface").ok(),
        set_clock: symbol(handle, c"kosm_host_set_clock").ok(),
        vdec_bind: symbol(handle, c"kosm_host_vdec_bind_iosurface").ok(),
        vdec_unbind: symbol(handle, c"kosm_host_vdec_unbind_iosurface").ok(),
    };
    cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(path.to_os_string(), syms);
    Ok(syms)
}

/// Returns the dylib's zero-copy vdec IOSurface bind/unbind hooks, if exported.
pub fn vdec_hooks(path: &std::ffi::OsStr) -> Option<crate::vdec_import::KosmVdecHooks> {
    let syms = load(path).ok()?;
    Some(crate::vdec_import::KosmVdecHooks { bind: syms.vdec_bind?, unbind: syms.vdec_unbind? })
}

/// Whether the dylib at `path` loads and speaks this helper's interface. Asked before READY; a
/// dylib that does not is not offered.
pub fn check(path: &std::ffi::OsStr) -> Result<(), String> {
    load(path).map(|_| ())
}

/// Older dylibs can take a clock at SETUP but cannot publish a live update.
pub fn has_set_clock(path: &std::ffi::OsStr) -> bool {
    load(path).is_ok_and(|symbols| symbols.set_clock.is_some())
}

/// Loads the dylib at `path` and starts it on the guest's kosm memory from SETUP. With
/// `export`, the frame export's thread, and a dylib that has it, the guest is offered Kosmodrom's
/// display.
#[allow(clippy::too_many_arguments)]
pub fn start(
    path: &std::ffi::OsStr,
    memory: &GuestMemory,
    hostmem: Option<HostMem>,
    setup: Setup,
    doorbell: Option<OwnedFd>,
    raise: Raise,
    counter_offset: u64,
    helper_epoch: u32,
    export: Option<Sender<Shown>>,
    taken: Arc<Taken>,
    hdr_enabled: bool,
    lens: LensHandle,
) -> Result<Running, String> {
    if setup.kernel_block_bytes < HOST_PAGE || setup.kernel_block_bytes > 1 << 20 {
        return Err(format!("a kernel block of {:#x} bytes", setup.kernel_block_bytes));
    }
    let device_page = memory::host_pointer(memory, setup.device_page, HOST_PAGE)
        .ok_or("the device page is no guest memory")?;
    let kernel_block = memory::host_pointer(memory, setup.kernel_block, setup.kernel_block_bytes)
        .ok_or("the kernel block is no guest memory")?;

    let Symbols {
        start,
        stop,
        stats,
        gpu_busy,
        pipeline_counts,
        shown,
        modes,
        own_texture,
        own_iosurface,
        set_clock,
        ..
    } = load(path)?;
    let gate = Arc::new(Gate::default());
    let told = gate_told(&gate);
    let zero_copy_enabled = own_iosurface.is_some() && crate::export::zero_copy_scanout_enabled();
    // Only with both ends: someone to show a surface, and a dylib that takes the answer.
    let export = export.filter(|_| shown.is_some()).map(Mutex::new);
    let shows = export.is_some();
    // The whole display only where frames are shown, the dylib takes a mode list and the device's
    // thread can hear that the guest took it.
    let modes = modes.filter(|_| shows && taken.heard());
    let hostmem_bytes = hostmem.as_ref().map_or(0, HostMem::len);
    if lens.is_enabled() {
        lens.attach_kosm_kernel_block(memory, setup.kernel_block, setup.kernel_block_bytes);
    }
    let memory = memory.clone();
    let shared = Box::new(Shared {
        memory,
        hostmem,
        raise,
        export,
        gate: Arc::clone(&gate),
        told,
        zero_copy_enabled,
        taken,
        lens,
    });
    let archive = archive(path);
    let config = Config {
        struct_size: std::mem::size_of::<Config>() as u32,
        abi: ABI,
        device_page: device_page.cast(),
        kernel_block: kernel_block.cast(),
        kernel_block_size: setup.kernel_block_bytes,
        doorbell_fd: doorbell.as_ref().map_or(-1, |file| file.as_raw_fd()),
        helper_epoch,
        counter_offset: counter_offset as i64,
        user: &*shared as *const Shared as *mut c_void,
        map: Some(map),
        unmap: None,
        raise_irq: Some(raise_irq),
        log: Some(log),
        log_level: 2,
        spin_us: tuning("GUESTHOUSE_KOSM_SPIN_US"),
        nap_us: tuning("GUESTHOUSE_KOSM_NAP_US"),
        naps: tuning("GUESTHOUSE_KOSM_NAPS"),
        pad0: 0,
        archive_path: archive.as_ref().map_or(ptr::null(), |path| path.as_ptr()),
        // The dylib keeps the guest's surfaces itself.
        retain_surface: None,
        show: shows.then_some(show as ShowFn),
        display: modes.map(|_| display as DisplayFn),
        // The exporter owns its slots.
        owned_scanout_flags: if shows && own_texture.is_some() {
            let hdr10 = hdr10_flags(hdr_enabled);
            KOSM_HOST_OWNED_SCANOUT_LINEAR_FP16
                | hdr10
                | if zero_copy_enabled { KOSM_HOST_OWNED_SCANOUT_ZERO_COPY } else { 0 }
        } else {
            0
        },
        show_wait: shows.then_some(show_wait as ShowWaitFn),
        hostmem_bytes,
    };
    // SAFETY: `config` and everything it points to live through the call; the pages stay mapped
    // by `shared.memory`, the doorbell by `Running`, until stop.
    let host = unsafe { start(&config) };
    if host.is_null() {
        shared.lens.detach_kosm();
        return Err("kosm_host_start refused (its log says why)".into());
    }
    if let Some(counts) = pipeline_counts.filter(|_| shared.lens.is_enabled()) {
        let host = Handle(host);
        shared.lens.attach_pipelines(move || pipelines_of(&host, counts));
    }
    if let Some(shown) = shown.filter(|_| shows) {
        *gate.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(OpenGate {
            told: shown,
            texture: own_texture,
            iosurface: own_iosurface,
            host: Handle(host),
        });
        let whole = if modes.is_some() { ", whole (frames, cursor, modes)" } else { "" };
        eprintln!("pvg-host: kosm: the display is offered{whole}");
    }
    let every = guesthouse_helper_mac::environment::text(ENV_STATS_MS)
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let reporter = (every > 0).then(|| {
        let flag = Arc::new(AtomicBool::new(false));
        let thread = report(Handle(host), stats, Duration::from_millis(every), Arc::clone(&flag));
        (flag, thread)
    });
    Ok(Running {
        host,
        stop,
        gpu_busy,
        modes,
        set_clock,
        _shared: shared,
        _doorbell: doorbell,
        _archive: archive,
        reporter,
        gate,
    })
}

#[cfg(test)]
mod tests;
