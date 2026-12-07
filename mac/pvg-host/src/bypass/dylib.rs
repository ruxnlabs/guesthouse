// SPDX-License-Identifier: GPL-2.0-or-later
//! Kosmodrom's real consumer: `libkosm_host.dylib`, built from Mesa's
//! `src/kosmickrisp/bridge/remote/host/` (its C interface is `kosm_host.h` there, ABI 2, with the
//! display's `show` and `kosm_host_shown` where the dylib has them). A
//! `libkosm_host.dylib` beside this program (an app's `Contents/Helpers/`) is taken, since the
//! app's agent starts this program with launchd's environment, where no variable of ours can be
//! put for one machine; its pipeline archive is then `kosm/kosm-pipelines.mtl4archive` in the app's
//! support folder. `GUESTHOUSE_KOSM_HOST` names another path, and set but empty turns it off. It is
//! loaded with `dlopen` and its interface checked before READY ([`check`]), so a dylib that does not
//! fit is never offered to the guest.
//!
//! This side hands the dylib what it cannot get itself: the device page and the kernel block as
//! places in this process, the doorbell's file, a way from guest addresses to places
//! ([`memory::host_pointer`]) and one to raise vector 2. The dylib runs its own threads (one ring
//! thread, one encode thread a context queue) until [`Running`] is dropped.

use super::Raise;
use super::memory;
use super::surface::RetainFn;
use super::transport::Setup;
use crate::export::{Show, ShowTold, Shown};
use guesthouse_pvg_sys::{GuestMemory, ShownSurface};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The environment variable that names the dylib.
pub const ENV: &str = "GUESTHOUSE_KOSM_HOST";
/// The pipeline archive's path for the dylib (empty: none); unset: the dylib's default.
pub const ENV_ARCHIVE: &str = "GUESTHOUSE_KOSM_ARCHIVE";
/// Milliseconds between two lines of the dylib's counters on stderr (only while they move);
/// unset or 0: none.
pub const ENV_STATS_MS: &str = "GUESTHOUSE_KOSM_STATS_MS";

const ABI: u32 = 2;
const HOST_PAGE: u64 = 16384;
const REGION_GUEST: u32 = 1;

type MapFn = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u64, u64) -> *mut c_void;
type UnmapFn = unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_void, u64);
type IrqFn = unsafe extern "C" fn(*mut c_void);
type LogFn = unsafe extern "C" fn(*mut c_void, c_int, *const c_char);
type ShowFn = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u64);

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
}

/// `struct kosm_host_stats` of kosm_host.h.
#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
pub struct Stats {
    pub passes: u64,
    pub sleeps: u64,
    pub doorbells: u64,
    pub records: u64,
    pub kernel_records: u64,
    pub stream_records: u64,
    pub commits: u64,
    pub completed: u64,
    pub irqs: u64,
    pub refused: u64,
    pub refusals: u64,
    pub contexts: u64,
    pub ring_cpu_ns: u64,
    pub encode_cpu_ns: u64,
    pub threads_cpu_ns: u64,
}

type AbiFn = unsafe extern "C" fn() -> u32;
type StartFn = unsafe extern "C" fn(*const Config) -> *mut c_void;
type StopFn = unsafe extern "C" fn(*mut c_void);
type StatsFn = unsafe extern "C" fn(*mut c_void, *mut Stats);
type ShownFn = unsafe extern "C" fn(*mut c_void, u64, c_int);

/// The way an answer to a shown surface takes to the dylib (`kosm_host_shown`), open while the
/// dylib runs. The export's thread answers through it, and may still hold it when the dylib has
/// been stopped: the answer then goes nowhere.
#[derive(Default)]
struct Gate(Mutex<Option<(ShownFn, Handle)>>);

impl Gate {
    fn tell(&self, seq: u64, shown: bool) {
        let open = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((told, host)) = &*open {
            // SAFETY: the host is live while the gate holds it: `Running` shuts the gate, under
            // this lock, before it stops the dylib.
            unsafe { told(host.0, seq, c_int::from(shown)) };
        }
    }
}

/// What the callbacks reach: kept in a box whose address the dylib holds until it stopped.
struct Shared {
    memory: GuestMemory,
    raise: Raise,
    /// The mapper's callback and its own `user` (`surface::Surfaces::callback`).
    surfaces: Option<(RetainFn, *mut c_void)>,
    /// The frame export's thread, which shows a surface, and the way back for its answer.
    export: Option<Mutex<Sender<Shown>>>,
    gate: Arc<Gate>,
}

/// The dylib running; dropping it stops the dylib's threads first.
pub struct Running {
    host: *mut c_void,
    stop: StopFn,
    _shared: Box<Shared>,
    _doorbell: Option<OwnedFd>,
    _archive: Option<CString>,
    reporter: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>,
    gate: Arc<Gate>,
}

/// The host handle for another thread: the reporter's, joined before the dylib stops, and the
/// gate's, shut before it does.
struct Handle(*mut c_void);
// SAFETY: kosm_host_stats and kosm_host_shown may be called from any thread while the host runs.
unsafe impl Send for Handle {}

/// One line of the counters every `every` while they move, until `stop`.
fn report(
    host: Handle,
    stats: StatsFn,
    every: Duration,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let host = host;
        let mut last = Stats::default();
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(every);
            let mut now = Stats::default();
            // SAFETY: `host` is live until the reporter is joined (Drop).
            unsafe { stats(host.0, &mut now) };
            if now.passes == last.passes && now.commits == last.commits {
                continue;
            }
            eprintln!(
                "pvg-host: kosm stats unix={:.3} passes {} sleeps {} doorbells {} records {} kernel {} stream {} \
                 commits {} completed {} irqs {} refused {} refusals {} contexts {} ring_cpu_ns {} \
                 encode_cpu_ns {} threads_cpu_ns {}",
                SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |since| since.as_secs_f64()),
                now.passes,
                now.sleeps,
                now.doorbells,
                now.records,
                now.kernel_records,
                now.stream_records,
                now.commits,
                now.completed,
                now.irqs,
                now.refused,
                now.refusals,
                now.contexts,
                now.ring_cpu_ns,
                now.encode_cpu_ns,
                now.threads_cpu_ns
            );
            last = now;
        }
    })
}

// SAFETY: the dylib's handle may be used from any thread (kosm_host.h); the rest is owned.
unsafe impl Send for Running {}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.reporter.take() {
            stop.store(true, Ordering::Relaxed);
            let _ = thread.join();
        }
        // No answer reaches the dylib from here on.
        *self.gate.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        // SAFETY: `host` came from kosm_host_start and is stopped once; after it returns the
        // dylib calls none of the callbacks, so `_shared` may go.
        unsafe { (self.stop)(self.host) }
    }
}

unsafe extern "C" fn map(
    user: *mut c_void,
    _ctx: u32,
    _region: u32,
    kind: u32,
    at: u64,
    size: u64,
) -> *mut c_void {
    // SAFETY: `user` is the `Shared` box `Running` holds while the dylib runs.
    let shared = unsafe { &*(user as *const Shared) };
    if kind != REGION_GUEST || size == 0 {
        // WINDOW memory (pattern 2) is not built.
        return ptr::null_mut();
    }
    memory::host_pointer(&shared.memory, at, size).map_or(ptr::null_mut(), |place| place.cast())
}

unsafe extern "C" fn raise_irq(user: *mut c_void) {
    // SAFETY: as in `map`.
    let shared = unsafe { &*(user as *const Shared) };
    (shared.raise)();
}

unsafe extern "C" fn retain_surface(user: *mut c_void, mapping_id: u32) -> *mut c_void {
    // SAFETY: as in `map`.
    let shared = unsafe { &*(user as *const Shared) };
    match shared.surfaces {
        Some((retain, surfaces)) => retain(surfaces, mapping_id),
        None => ptr::null_mut(),
    }
}

/// `kosm_host_show_fn`: the guest's kernel says the display shows this surface from now on. The
/// words are the guest's; the export's thread checks them against the mapper before it reads
/// anything, and answers through the gate. With no export thread left the answer is "not shown".
unsafe extern "C" fn show(
    user: *mut c_void,
    mapping: u32,
    width: u32,
    height: u32,
    pitch: u32,
    _format: u32,
    seq: u64,
) {
    // SAFETY: as in `map`.
    let shared = unsafe { &*(user as *const Shared) };
    let gate = Arc::clone(&shared.gate);
    let told: ShowTold = Arc::new(move |seq, shown| gate.tell(seq, shown));
    let surface = ShownSurface { mapping, width, height, pitch };
    let sent = shared.export.as_ref().is_some_and(|export| {
        let export = export.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        export.send(Shown::Surface(Show { surface, seq, told: Arc::clone(&told) })).is_ok()
    });
    if !sent {
        told(seq, false);
    }
}

unsafe extern "C" fn log(_user: *mut c_void, level: c_int, line: *const c_char) {
    // SAFETY: the dylib passes a NUL-terminated line that lives for the call.
    let line = unsafe { CStr::from_ptr(line) };
    eprintln!("pvg-host: kosm[{level}]: {}", line.to_string_lossy());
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
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(0)
}

/// The file name of the dylib when it comes beside this program.
pub const BUNDLED: &str = "libkosm_host.dylib";

/// The dylib's path: the environment's if it names one (set but empty: none), else the one beside
/// this program if it is there.
pub fn wanted() -> Option<std::ffi::OsString> {
    choose(std::env::var_os(ENV), bundled)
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

/// The pipeline archive's path: the environment's; for the dylib beside this program with no
/// variable, `kosm/kosm-pipelines.mtl4archive` in the app's support folder (`GUESTHOUSE_SUPPORT_DIR`,
/// else `~/Library/Application Support/Guesthouse`), its folder made if need be; else none here
/// (the dylib's own default). The dylib keeps its archives in the folder of that name without the
/// extension (`kosm/kosm-pipelines/`), capped and cleaned by itself.
fn archive(path: &std::ffi::OsStr) -> Option<CString> {
    if let Some(value) = std::env::var_os(ENV_ARCHIVE) {
        return CString::new(value.as_bytes()).ok();
    }
    if std::env::var_os(ENV).is_some() || bundled().is_none_or(|beside| beside.as_os_str() != path) {
        return None;
    }
    let support = match std::env::var_os("GUESTHOUSE_SUPPORT_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => std::path::PathBuf::from(dir),
        None => {
            std::path::PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support/Guesthouse")
        }
    };
    let folder = support.join("kosm");
    if let Err(why) = std::fs::create_dir_all(&folder) {
        eprintln!("pvg-host: kosm: no folder {} for the pipeline archive: {why}", folder.display());
    }
    CString::new(folder.join("kosm-pipelines.mtl4archive").as_os_str().as_bytes()).ok()
}

/// The dylib's functions, once it is loaded and of this helper's interface.
struct Symbols {
    start: StartFn,
    stop: StopFn,
    stats: StatsFn,
    /// `kosm_host_shown`, which a dylib has since protocol 1.7: without it there is no display.
    shown: Option<ShownFn>,
}

/// Loads the dylib at `path` (again: the loader hands back the same one) and checks its interface.
fn load(path: &std::ffi::OsStr) -> Result<Symbols, String> {
    let path = CString::new(path.as_bytes()).map_err(|_| "a dylib path with a NUL")?;
    // SAFETY: a NUL-terminated path; the handle is never closed (the dylib's threads and Metal's
    // stay with the process).
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        // SAFETY: dlerror's string is valid until the next dl call on this thread.
        let why = unsafe { CStr::from_ptr(libc::dlerror()) }.to_string_lossy().into_owned();
        return Err(format!("dlopen {}: {why}", path.to_string_lossy()));
    }
    let abi: AbiFn = symbol(handle, c"kosm_host_abi")?;
    // SAFETY: kosm_host_abi takes nothing.
    let found = unsafe { abi() };
    if found != ABI {
        return Err(format!("{} speaks interface {found}, this helper {ABI}", path.to_string_lossy()));
    }
    Ok(Symbols {
        start: symbol(handle, c"kosm_host_start")?,
        stop: symbol(handle, c"kosm_host_stop")?,
        stats: symbol(handle, c"kosm_host_stats")?,
        shown: symbol(handle, c"kosm_host_shown").ok(),
    })
}

/// Whether the dylib at `path` loads and speaks this helper's interface. Asked before READY; a
/// dylib that does not is not offered.
pub fn check(path: &std::ffi::OsStr) -> Result<(), String> {
    load(path).map(|_| ())
}

/// Loads the dylib at `path` and starts it on the guest's kosm memory from SETUP. `surfaces` is
/// `surface::Surfaces::callback()`, whose `Surfaces` must outlive the returned [`Running`]. With
/// `export`, the frame export's thread, and a dylib that has it, the guest is offered Kosmodrom's
/// display.
#[allow(clippy::too_many_arguments)]
pub fn start(
    path: &std::ffi::OsStr,
    memory: &GuestMemory,
    setup: Setup,
    doorbell: Option<OwnedFd>,
    raise: Raise,
    counter_offset: u64,
    helper_epoch: u32,
    surfaces: Option<(RetainFn, *mut c_void)>,
    export: Option<Sender<Shown>>,
) -> Result<Running, String> {
    if setup.kernel_block_bytes < HOST_PAGE || setup.kernel_block_bytes > 1 << 20 {
        return Err(format!("a kernel block of {:#x} bytes", setup.kernel_block_bytes));
    }
    let device_page = memory::host_pointer(memory, setup.device_page, HOST_PAGE)
        .ok_or("the device page is no guest memory")?;
    let kernel_block = memory::host_pointer(memory, setup.kernel_block, setup.kernel_block_bytes)
        .ok_or("the kernel block is no guest memory")?;

    let Symbols { start, stop, stats, shown } = load(path)?;
    let gate = Arc::new(Gate::default());
    // Only with both ends: someone to show a surface, and a dylib that takes the answer.
    let export = export.filter(|_| shown.is_some()).map(Mutex::new);
    let shows = export.is_some();
    let shared =
        Box::new(Shared { memory: memory.clone(), raise, surfaces, export, gate: Arc::clone(&gate) });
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
        retain_surface: Some(retain_surface),
        show: shows.then_some(show as ShowFn),
    };
    // SAFETY: `config` and everything it points to live through the call; the pages stay mapped
    // by `shared.memory`, the doorbell by `Running`, until stop.
    let host = unsafe { start(&config) };
    if host.is_null() {
        return Err("kosm_host_start refused (its log says why)".into());
    }
    if let Some(shown) = shown.filter(|_| shows) {
        *gate.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((shown, Handle(host)));
        eprintln!("pvg-host: kosm: the display is offered");
    }
    let every = std::env::var(ENV_STATS_MS).ok().and_then(|value| value.parse::<u64>().ok()).unwrap_or(0);
    let reporter = (every > 0).then(|| {
        let flag = Arc::new(AtomicBool::new(false));
        let thread = report(Handle(host), stats, Duration::from_millis(every), Arc::clone(&flag));
        (flag, thread)
    });
    Ok(Running { host, stop, _shared: shared, _doorbell: doorbell, _archive: archive, reporter, gate })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_variable_wins_over_the_dylib_beside_and_empty_turns_kosmodrom_off() {
        let beside = || Some(std::path::PathBuf::from("/App/Contents/Helpers/libkosm_host.dylib"));
        assert_eq!(
            choose(Some("/x/libkosm_host.dylib".into()), beside),
            Some("/x/libkosm_host.dylib".into())
        );
        assert_eq!(choose(Some("".into()), beside), None);
        assert_eq!(choose(None, beside), Some("/App/Contents/Helpers/libkosm_host.dylib".into()));
        assert_eq!(choose(None, || None), None);
    }

    #[test]
    fn a_dylib_that_does_not_load_is_not_offered() {
        let why = check(std::ffi::OsStr::new("/nowhere/libkosm_host.dylib")).unwrap_err();
        assert!(why.starts_with("dlopen /nowhere/libkosm_host.dylib"), "{why}");
    }

    #[test]
    fn config_is_kosm_host_config() {
        // kosm_host.h (ABI 2) on aarch64 and x86_64 macOS: retain_surface at 120 ends what every
        // dylib reads (128 bytes), and show at 128 is the display's.
        assert_eq!(std::mem::size_of::<Config>(), 136);
        assert_eq!(std::mem::offset_of!(Config, archive_path), 112);
        assert_eq!(std::mem::offset_of!(Config, retain_surface), 120);
        assert_eq!(std::mem::offset_of!(Config, show), 128);
        assert_eq!(std::mem::offset_of!(Config, user), 48);
        assert_eq!(std::mem::size_of::<Stats>(), 15 * 8);
    }
}
