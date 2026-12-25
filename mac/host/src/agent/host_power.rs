// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Reads macOS host AC/battery power state via IOKit (`IOPowerSources`) and pushes
//! `{"op":"power_state",...}` notifications over `<run_dir>/vmm.sock` to running native
//! `guesthouse-vmm` instances whenever a VM starts or the host power state changes.

use super::{Shared, Status, lock};
use crate::store;
use guesthouse_basics::capped_line::read_capped_line;
use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

/// Short per-socket read/write budget so a stalled VMM never blocks other VMs.
const RPC_TIMEOUT: Duration = Duration::from_millis(250);
/// Maximum length of a single JSON reply line from `vmm.sock`.
const MAX_REPLY_BYTES: usize = 64 * 1024;
/// How often the watcher samples IOKit while at least one native VM is running.
const POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Battery percentage at or below which discharging is marked critical.
const CRITICAL_PERCENT: u8 = 5;

/// Snapshot of the Mac host's AC adapter and internal battery state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HostPowerState {
    pub ac_online: bool,
    pub battery_present: bool,
    pub battery_percent: u8,
    pub charging: bool,
    pub critical: bool,
}

impl HostPowerState {
    /// Desktop Mac fallback when no internal battery is present (e.g. Mac Studio, Mac mini).
    const fn ac_only() -> Self {
        Self {
            ac_online: true,
            battery_present: false,
            battery_percent: 100,
            charging: false,
            critical: false,
        }
    }
}

// CoreFoundation / IOKit types verified against macOS SDK headers:
// - `CoreFoundation/CFBase.h`: `Boolean = unsigned char`, `CFIndex = signed long`,
//   `CFTypeID = unsigned long`, `CFTypeRef = const void *`.
// - `CoreFoundation/CFNumber.h`: `kCFNumberSInt64Type = 4`.
// - `CoreFoundation/CFString.h`: `kCFStringEncodingUTF8 = 0x08000100`.
type CFTypeRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFIndex = libc::c_long;
type CFTypeID = libc::c_ulong;
type CFNumberType = CFIndex;
type CFStringEncoding = u32;
type Boolean = u8;

const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: CFNumberType = 4;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
    fn IOPSCopyPowerSourcesList(blob: CFTypeRef) -> CFArrayRef;
    fn IOPSGetPowerSourceDescription(blob: CFTypeRef, ps: CFTypeRef) -> CFDictionaryRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> *const c_void;
    fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: CFStringEncoding,
        is_external_representation: Boolean,
    ) -> CFStringRef;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut libc::c_char,
        buffer_size: CFIndex,
        encoding: CFStringEncoding,
    ) -> Boolean;
    fn CFNumberGetValue(number: CFNumberRef, the_type: CFNumberType, value_ptr: *mut c_void) -> Boolean;
    fn CFBooleanGetValue(boolean: CFBooleanRef) -> Boolean;
    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFStringGetTypeID() -> CFTypeID;
    fn CFNumberGetTypeID() -> CFTypeID;
    fn CFBooleanGetTypeID() -> CFTypeID;
    fn CFRelease(cf: CFTypeRef);
}

/// RAII wrapper for owned CoreFoundation objects (Create/Copy Rule).
struct CfRef(CFTypeRef);

impl CfRef {
    /// Takes ownership of a CF object returned by a Create/Copy function.
    ///
    /// # Safety
    /// `ptr` must be either null or a valid, caller-owned `CFTypeRef`.
    unsafe fn from_owned(ptr: CFTypeRef) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        // SAFETY: `CfRef` only wraps non-null owned CF references from `from_owned`.
        unsafe { CFRelease(self.0) };
    }
}

fn cf_string(text: &str) -> Option<CfRef> {
    let len = CFIndex::try_from(text.len()).ok()?;
    // SAFETY: `text` bytes are valid for `len`; `CFStringCreateWithBytes` copies them and returns
    // an owned `CFStringRef` (or null).
    unsafe {
        CfRef::from_owned(CFStringCreateWithBytes(
            std::ptr::null(),
            text.as_ptr(),
            len,
            K_CF_STRING_ENCODING_UTF8,
            0,
        ))
    }
}

/// Looks up `key` in `dict` (Get Rule: returned pointer is borrowed, not released).
///
/// # Safety
/// `dict` must be a valid non-null `CFDictionaryRef`.
unsafe fn dict_value(dict: CFDictionaryRef, key: &str) -> Option<CFTypeRef> {
    let key_cf = cf_string(key)?;
    // SAFETY: `dict` is valid per caller; `key_cf` is a live `CFStringRef`.
    let value = unsafe { CFDictionaryGetValue(dict, key_cf.as_ptr()) };
    (!value.is_null()).then_some(value)
}

/// Reads a UTF-8 string value from `dict` for `key`.
///
/// # Safety
/// `dict` must be a valid non-null `CFDictionaryRef`.
unsafe fn dict_string(dict: CFDictionaryRef, key: &str) -> Option<String> {
    // SAFETY: `dict` is valid per caller.
    let val = unsafe { dict_value(dict, key) }?;
    // SAFETY: `val` is non-null and live for the lifetime of `dict`.
    if unsafe { CFGetTypeID(val) != CFStringGetTypeID() } {
        return None;
    }
    let mut buf = [0 as libc::c_char; 128];
    // SAFETY: `val` is a `CFStringRef` (verified by TypeID) and `buf` is writable for `buf.len()`.
    let ok =
        unsafe { CFStringGetCString(val, buf.as_mut_ptr(), buf.len() as CFIndex, K_CF_STRING_ENCODING_UTF8) };
    if ok == 0 {
        return None;
    }
    // SAFETY: `CFStringGetCString` writes a nul-terminated UTF-8 C string into `buf` on success.
    unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().ok().map(str::to_owned)
}

/// Reads a signed 64-bit integer value from `dict` for `key`.
///
/// # Safety
/// `dict` must be a valid non-null `CFDictionaryRef`.
unsafe fn dict_i64(dict: CFDictionaryRef, key: &str) -> Option<i64> {
    // SAFETY: `dict` is valid per caller.
    let val = unsafe { dict_value(dict, key) }?;
    // SAFETY: `val` is non-null and live for the lifetime of `dict`.
    if unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
        return None;
    }
    let mut out: i64 = 0;
    // SAFETY: `val` is a `CFNumberRef` (verified by TypeID) and `out` is a writable `i64`.
    let ok = unsafe { CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&raw mut out).cast()) };
    (ok != 0).then_some(out)
}

/// Reads a boolean value from `dict` for `key`.
///
/// # Safety
/// `dict` must be a valid non-null `CFDictionaryRef`.
unsafe fn dict_bool(dict: CFDictionaryRef, key: &str) -> Option<bool> {
    // SAFETY: `dict` is valid per caller.
    let val = unsafe { dict_value(dict, key) }?;
    // SAFETY: `val` is non-null and live for the lifetime of `dict`.
    if unsafe { CFGetTypeID(val) != CFBooleanGetTypeID() } {
        return None;
    }
    // SAFETY: `val` is a `CFBooleanRef` (verified by TypeID).
    Some(unsafe { CFBooleanGetValue(val) } != 0)
}

fn compute_battery_percent(current: Option<i64>, max: Option<i64>) -> u8 {
    match (current, max) {
        (Some(cur), Some(max)) if max > 0 => ((i128::from(cur) * 100) / i128::from(max)).clamp(0, 100) as u8,
        (Some(cur), _) => cur.clamp(0, 100) as u8,
        (None, _) => 100,
    }
}

/// Reads the current macOS host AC/battery power state using IOKit `IOPowerSources`.
///
/// Returns `None` if `IOPSCopyPowerSourcesInfo` or `IOPSCopyPowerSourcesList` returns null.
/// On desktop Macs with no present internal battery, returns AC-only (`battery_present: false`).
pub(crate) fn read_host_power_state() -> Option<HostPowerState> {
    // SAFETY: `IOPSCopyPowerSourcesInfo` takes no args and returns an owned CFTypeRef or null.
    let blob = unsafe { CfRef::from_owned(IOPSCopyPowerSourcesInfo()) }?;
    // SAFETY: `blob` is a live snapshot returned by `IOPSCopyPowerSourcesInfo`; list is owned.
    let list = unsafe { CfRef::from_owned(IOPSCopyPowerSourcesList(blob.as_ptr())) }?;
    // SAFETY: `list` is a live `CFArrayRef`.
    let count = unsafe { CFArrayGetCount(list.as_ptr()) };

    for idx in 0..count {
        // SAFETY: `0 <= idx < count` and `list` is live.
        let ps = unsafe { CFArrayGetValueAtIndex(list.as_ptr(), idx) };
        if ps.is_null() {
            continue;
        }
        // SAFETY: `blob` and `ps` are live; Get Rule: `desc` is borrowed and must NOT be released.
        let desc = unsafe { IOPSGetPowerSourceDescription(blob.as_ptr(), ps) };
        if desc.is_null() {
            continue;
        }
        // SAFETY: `desc` is a valid non-null `CFDictionaryRef` borrowed from `blob`.
        let is_internal_battery = unsafe { dict_string(desc, "Type") }.as_deref() == Some("InternalBattery");
        if !is_internal_battery {
            continue;
        }
        // SAFETY: `desc` is a valid non-null `CFDictionaryRef`.
        let battery_present = unsafe { dict_bool(desc, "Is Present") }.unwrap_or(true);
        if !battery_present {
            continue;
        }
        // SAFETY: `desc` is a valid non-null `CFDictionaryRef`.
        let power_source_state = unsafe { dict_string(desc, "Power Source State") };
        let ac_online = power_source_state.as_deref() == Some("AC Power");
        // SAFETY: `desc` is a valid non-null `CFDictionaryRef`.
        let cur = unsafe { dict_i64(desc, "Current Capacity") };
        // SAFETY: `desc` is a valid non-null `CFDictionaryRef`.
        let max = unsafe { dict_i64(desc, "Max Capacity") };
        let battery_percent = compute_battery_percent(cur, max);
        // SAFETY: `desc` is a valid non-null `CFDictionaryRef`.
        let charging = unsafe { dict_bool(desc, "Is Charging") }.unwrap_or(false);
        let critical = battery_present && !ac_online && battery_percent <= CRITICAL_PERCENT;
        return Some(HostPowerState { ac_online, battery_present, battery_percent, charging, critical });
    }

    Some(HostPowerState::ac_only())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushOutcome {
    Sent,
    Unsupported,
    TransientError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LastPush {
    Sent(HostPowerState),
    Unsupported,
}

/// Pushes `state` to a native `guesthouse-vmm` control socket (`vmm.sock`).
///
/// Best-effort: returns `PushOutcome::Sent` on `{"ok": true}`, `PushOutcome::Unsupported` on any
/// valid JSON reply with `ok: false` (e.g. Linux DTB VMs or older VMMs), and
/// `PushOutcome::TransientError` on connect/timeout/I/O/parse failures.
pub(crate) fn push_power_state(vmm_sock: &Path, state: HostPowerState) -> PushOutcome {
    let Ok(mut stream) = crate::link::connect_long(vmm_sock) else {
        return PushOutcome::TransientError;
    };
    if stream.set_read_timeout(Some(RPC_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(RPC_TIMEOUT)).is_err()
    {
        return PushOutcome::TransientError;
    }
    let request = serde_json::json!({
        "op": "power_state",
        "ac_online": state.ac_online,
        "battery_present": state.battery_present,
        "battery_percent": state.battery_percent,
        "charging": state.charging,
        "critical": state.critical,
    });
    let line = format!("{request}\n");
    if stream.write_all(line.as_bytes()).is_err() {
        return PushOutcome::TransientError;
    }
    let mut reader = BufReader::new(stream);
    let Ok(Some(reply)) = read_capped_line(&mut reader, MAX_REPLY_BYTES) else {
        return PushOutcome::TransientError;
    };
    match serde_json::from_str::<serde_json::Value>(&reply).ok().and_then(|v| v["ok"].as_bool()) {
        Some(true) => PushOutcome::Sent,
        Some(false) => PushOutcome::Unsupported,
        None => PushOutcome::TransientError,
    }
}

/// RAII handle for the background host power watcher thread; stops and joins on drop.
pub(super) struct WatcherGuard {
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl WatcherGuard {
    /// Wakes the watcher promptly (for example when a VM starts or stops).
    pub(super) fn notify(&self) {
        let (wake_lock, cvar) = &*self.wake;
        let mut nudged = lock(wake_lock);
        *nudged = true;
        cvar.notify_one();
    }
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.notify();
        if let Some(handle) = self.handle.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

/// Spawns the lightweight background watcher that polls host power every 10 s while native VMs
/// are running and pushes changes over each running VM's `vmm.sock`.
pub(super) fn spawn_watcher(shared: Weak<Shared>) -> WatcherGuard {
    spawn_watcher_with_interval(shared, POLL_INTERVAL)
}

fn spawn_watcher_with_interval(shared: Weak<Shared>, interval: Duration) -> WatcherGuard {
    let stop = Arc::new(AtomicBool::new(false));
    let wake = Arc::new((Mutex::new(false), Condvar::new()));
    let stop_bg = Arc::clone(&stop);
    let wake_bg = Arc::clone(&wake);
    let handle = thread::Builder::new()
        .name("host-power-watcher".into())
        .spawn(move || {
            let mut last_sent: HashMap<(PathBuf, u64), LastPush> = HashMap::new();
            loop {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let Some(live) = shared.upgrade() else {
                    break;
                };
                let sockets = running_native_sockets(&live);
                // Drop strong reference before IOKit / socket I/O so `Shared` can drop freely.
                drop(live);
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                sync_tick(&sockets, &mut last_sent, &stop_bg, read_host_power_state, push_power_state);
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let wait_for = (!sockets.is_empty()).then_some(interval);
                wait_or_stop(&stop_bg, &wake_bg, wait_for);
            }
        })
        .ok();
    WatcherGuard { stop, wake, handle }
}

fn running_native_sockets(shared: &Shared) -> Vec<(PathBuf, u64)> {
    let machines = &shared.config.machines;
    let slots = lock(&shared.slots);
    slots
        .iter()
        .filter(|(_, slot)| slot.status() == Status::Running)
        .map(|(id, slot)| {
            (crate::vmm::control_socket_for_run_dir(&store::run_folder(machines, id)), slot.run)
        })
        .filter(|(sock, _)| sock.exists())
        .collect()
}

fn wait_or_stop(stop: &AtomicBool, wake: &(Mutex<bool>, Condvar), interval: Option<Duration>) {
    let (wake_lock, cvar) = wake;
    let mut nudged = lock(wake_lock);
    let deadline = interval.map(|d| Instant::now() + d);
    while !stop.load(Ordering::Acquire) && !*nudged {
        let Some(deadline) = deadline else {
            nudged = cvar.wait(nudged).unwrap_or_else(|poisoned| poisoned.into_inner());
            continue;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (guard, result) =
            cvar.wait_timeout(nudged, remaining).unwrap_or_else(|poisoned| poisoned.into_inner());
        nudged = guard;
        if result.timed_out() {
            break;
        }
    }
    *nudged = false;
}

/// Runs one watcher tick: prunes sockets no longer running (or from an older run), skips reading
/// host power when no VMs are running, caches permanent `Unsupported` replies, and pushes only to
/// newly seen `(socket, run)` pairs or entries whose state changed.
fn sync_tick(
    running_sockets: &[(PathBuf, u64)],
    last_sent: &mut HashMap<(PathBuf, u64), LastPush>,
    stop: &AtomicBool,
    read_state: impl FnOnce() -> Option<HostPowerState>,
    mut push: impl FnMut(&Path, HostPowerState) -> PushOutcome,
) {
    if running_sockets.is_empty() {
        last_sent.clear();
        return;
    }
    last_sent.retain(|key, _| running_sockets.iter().any(|live| live == key));
    let Some(state) = read_state() else {
        return;
    };
    for (sock, run) in running_sockets {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let key = (sock.clone(), *run);
        match last_sent.get(&key) {
            Some(LastPush::Unsupported) => continue,
            Some(LastPush::Sent(prev)) if *prev == state => continue,
            _ => {}
        }
        match push(sock, state) {
            PushOutcome::Sent => {
                last_sent.insert(key, LastPush::Sent(state));
            }
            PushOutcome::Unsupported => {
                last_sent.insert(key, LastPush::Unsupported);
            }
            PushOutcome::TransientError => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::os::unix::net::UnixListener;
    use std::process::Command;

    #[test]
    fn read_host_power_state_succeeds_on_mac() {
        let st = read_host_power_state().expect("IOKit power sources must be readable on macOS");
        assert!(st.battery_percent <= 100);
        assert_eq!(
            st.critical,
            st.battery_present && !st.ac_online && st.battery_percent <= CRITICAL_PERCENT
        );
        if !st.battery_present {
            assert_eq!(st, HostPowerState::ac_only());
        }
        // On a MacBook (including Apple Silicon MacBook Pro where `hw.model` is `Mac18,1`),
        // `pmset -g batt` reports `InternalBattery` with `present: true`.
        let pmset_has_internal_battery = Command::new("pmset")
            .args(["-g", "batt"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .is_some_and(|out| {
                let text = String::from_utf8_lossy(&out.stdout);
                text.contains("InternalBattery") && text.contains("present: true")
            });
        if pmset_has_internal_battery {
            assert!(st.battery_present, "expected internal battery on MacBook host: {st:?}");
        }
    }

    #[test]
    fn push_power_state_sends_valid_json_to_mock_socket() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = dir.path().join("vmm.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let replies = [r#"{"ok":true}"#, r#"{"ok":false,"error":"unknown op"}"#];
            let mut received = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                received.push(line);
                writeln!(stream, "{reply}").unwrap();
            }
            received
        });

        let state = HostPowerState {
            ac_online: false,
            battery_present: true,
            battery_percent: 4,
            charging: false,
            critical: true,
        };
        assert_eq!(push_power_state(&sock, state), PushOutcome::Sent);
        assert_eq!(push_power_state(&sock, state), PushOutcome::Unsupported);
        assert_eq!(push_power_state(&dir.path().join("missing.sock"), state), PushOutcome::TransientError);

        let received = server.join().unwrap();
        assert_eq!(received.len(), 2);
        for raw in received {
            assert!(raw.ends_with('\n'));
            let parsed: serde_json::Value = serde_json::from_str(raw.trim_end()).unwrap();
            assert_eq!(parsed["op"], "power_state");
            assert_eq!(parsed["ac_online"], false);
            assert_eq!(parsed["battery_present"], true);
            assert_eq!(parsed["battery_percent"], 4);
            assert_eq!(parsed["charging"], false);
            assert_eq!(parsed["critical"], true);
        }
    }

    #[test]
    fn watcher_sends_on_new_socket_and_change_only() {
        let vm_a = PathBuf::from("/tmp/vm-a/vmm.sock");
        let vm_b = PathBuf::from("/tmp/vm-b/vmm.sock");
        let state_ac = HostPowerState {
            ac_online: true,
            battery_present: true,
            battery_percent: 82,
            charging: true,
            critical: false,
        };
        let state_batt = HostPowerState {
            ac_online: false,
            battery_present: true,
            battery_percent: 81,
            charging: false,
            critical: false,
        };

        let mut last_sent = HashMap::new();
        let stop = AtomicBool::new(false);
        let mut reads = 0usize;
        let mut pushed: Vec<(PathBuf, HostPowerState)> = Vec::new();

        // 1. No running VMs: must not query IOKit or push anything.
        sync_tick(
            &[],
            &mut last_sent,
            &stop,
            || {
                reads += 1;
                Some(state_ac)
            },
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert_eq!(reads, 0);
        assert!(pushed.is_empty());

        // 2. New VM A starts: queries host power and pushes once.
        let run_a1 = (vm_a.clone(), 1);
        let run_b1 = (vm_b.clone(), 1);
        sync_tick(
            std::slice::from_ref(&run_a1),
            &mut last_sent,
            &stop,
            || {
                reads += 1;
                Some(state_ac)
            },
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert_eq!(reads, 1);
        assert_eq!(pushed, vec![(vm_a.clone(), state_ac)]);
        pushed.clear();

        // 3. Unchanged state on VM A: no redundant push.
        sync_tick(
            std::slice::from_ref(&run_a1),
            &mut last_sent,
            &stop,
            || {
                reads += 1;
                Some(state_ac)
            },
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert!(pushed.is_empty());

        // 4. New VM B joins while state unchanged: only VM B is pushed.
        sync_tick(
            &[run_a1.clone(), run_b1.clone()],
            &mut last_sent,
            &stop,
            || {
                reads += 1;
                Some(state_ac)
            },
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert_eq!(pushed, vec![(vm_b.clone(), state_ac)]);
        pushed.clear();

        // 5. Power state changes: both VMs receive the new state.
        sync_tick(
            &[run_a1.clone(), run_b1.clone()],
            &mut last_sent,
            &stop,
            || {
                reads += 1;
                Some(state_batt)
            },
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert_eq!(pushed, vec![(vm_a.clone(), state_batt), (vm_b.clone(), state_batt)]);
        pushed.clear();

        // 6. VM A stops: pruned from last_sent; VM B is unchanged so no push.
        sync_tick(
            std::slice::from_ref(&run_b1),
            &mut last_sent,
            &stop,
            || {
                reads += 1;
                Some(state_batt)
            },
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert!(pushed.is_empty());
        assert!(!last_sent.contains_key(&run_a1));

        // 7. VM A restarts: pushes immediately to VM A only.
        let run_a2 = (vm_a.clone(), 2);
        sync_tick(
            &[run_a2.clone(), run_b1.clone()],
            &mut last_sent,
            &stop,
            || {
                reads += 1;
                Some(state_batt)
            },
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert_eq!(pushed, vec![(vm_a.clone(), state_batt)]);
        pushed.clear();

        // 7b. Fast restart on the same socket path with bumped run and unchanged state pushes again.
        let run_a3 = (vm_a.clone(), 3);
        sync_tick(
            &[run_a3.clone(), run_b1.clone()],
            &mut last_sent,
            &stop,
            || {
                reads += 1;
                Some(state_batt)
            },
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert_eq!(pushed, vec![(vm_a.clone(), state_batt)]);
        assert!(!last_sent.contains_key(&run_a2));
        pushed.clear();

        // 8. Transient failure is not cached so the next tick retries.
        let vm_c = PathBuf::from("/tmp/vm-c/vmm.sock");
        let run_c1 = (vm_c.clone(), 1);
        sync_tick(
            &[run_a3.clone(), run_b1.clone(), run_c1.clone()],
            &mut last_sent,
            &stop,
            || Some(state_batt),
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::TransientError
            },
        );
        assert_eq!(pushed, vec![(vm_c.clone(), state_batt)]);
        assert!(!last_sent.contains_key(&run_c1));
        pushed.clear();

        // 8b. Permanent Unsupported reply is cached and not retried even when power state changes.
        let vm_d = PathBuf::from("/tmp/vm-d/vmm.sock");
        let run_d1 = (vm_d.clone(), 1);
        sync_tick(
            &[run_a3.clone(), run_b1.clone(), run_d1.clone()],
            &mut last_sent,
            &stop,
            || Some(state_batt),
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Unsupported
            },
        );
        assert_eq!(pushed, vec![(vm_d.clone(), state_batt)]);
        assert_eq!(last_sent.get(&run_d1), Some(&LastPush::Unsupported));
        pushed.clear();
        sync_tick(
            &[run_a3.clone(), run_b1.clone(), run_d1.clone()],
            &mut last_sent,
            &stop,
            || Some(state_ac),
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert_eq!(pushed, vec![(vm_a.clone(), state_ac), (vm_b.clone(), state_ac)]);
        pushed.clear();

        // 8c. Stop flag aborts pushing mid-batch.
        let stop_now = AtomicBool::new(true);
        sync_tick(
            &[run_a3.clone(), run_b1.clone()],
            &mut last_sent,
            &stop_now,
            || Some(state_batt),
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert!(pushed.is_empty());

        // 9. All VMs stop: last_sent cleared and IOKit not queried.
        let reads_before = reads;
        sync_tick(
            &[],
            &mut last_sent,
            &stop,
            || {
                reads += 1;
                Some(state_batt)
            },
            |sock, st| {
                pushed.push((sock.to_path_buf(), st));
                PushOutcome::Sent
            },
        );
        assert_eq!(reads, reads_before);
        assert!(last_sent.is_empty());
    }

    #[test]
    fn wait_or_stop_parks_when_idle_until_notified() {
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_t = Arc::clone(&stop);
        let wake_t = Arc::clone(&wake);
        let waiter = thread::spawn(move || {
            wait_or_stop(&stop_t, &wake_t, None);
        });
        thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished(), "idle wait must stay parked until notified");
        {
            let (m, cv) = &*wake;
            *lock(m) = true;
            cv.notify_one();
        }
        waiter.join().unwrap();
    }

    #[test]
    fn watcher_guard_stops_promptly_on_drop() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let agent = super::super::Agent::new(super::super::pause::tests::config(dir.path().join("Machines")));
        let guard = spawn_watcher(Arc::downgrade(&agent.shared));
        let started = Instant::now();
        drop(guard);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "watcher drop must wake condvar instead of waiting full poll interval"
        );
    }
}
