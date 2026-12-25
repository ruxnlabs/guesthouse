// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unsandboxed macOS `SCDynamicStore` DNS and split-DNS watcher feeding a pipe to sandboxed
//! `guesthouse-kosm-helper net-helper` instances so Tailscale, WireGuard, corporate VPN, and
//! Wi-Fi DNS changes take effect immediately without restarting the VM.

use std::ffi::{CStr, c_void};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

const MAX_PAYLOAD: usize = 3840;
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

type CFTypeRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFRunLoopRef = *const c_void;
type CFRunLoopSourceRef = *const c_void;
type CFIndex = isize;
type CFTypeID = libc::c_ulong;
type Boolean = u8;
type SCDynamicStoreRef = *const c_void;

#[repr(C)]
struct SCDynamicStoreContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void)>,
    copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
}

type SCDynamicStoreCallBack =
    unsafe extern "C" fn(store: SCDynamicStoreRef, changed_keys: CFArrayRef, info: *mut c_void);

type FnScCreate = unsafe extern "C" fn(
    CFAllocatorRef,
    CFStringRef,
    Option<SCDynamicStoreCallBack>,
    *mut SCDynamicStoreContext,
) -> SCDynamicStoreRef;
type FnScCopyValue = unsafe extern "C" fn(SCDynamicStoreRef, CFStringRef) -> CFTypeRef;
type FnScCopyKeyList = unsafe extern "C" fn(SCDynamicStoreRef, CFStringRef) -> CFArrayRef;
type FnScSetKeys = unsafe extern "C" fn(SCDynamicStoreRef, CFArrayRef, CFArrayRef) -> Boolean;
type FnScCreateRunLoopSource =
    unsafe extern "C" fn(CFAllocatorRef, SCDynamicStoreRef, CFIndex) -> CFRunLoopSourceRef;

#[derive(Clone, Copy)]
struct ScApi {
    create: FnScCreate,
    copy_value: FnScCopyValue,
    copy_key_list: FnScCopyKeyList,
    set_keys: FnScSetKeys,
    create_rl_source: FnScCreateRunLoopSource,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: CFStringRef;
    static kCFTypeArrayCallBacks: c_void;

    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFStringGetTypeID() -> CFTypeID;
    fn CFArrayGetTypeID() -> CFTypeID;
    fn CFDictionaryGetTypeID() -> CFTypeID;
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: u32,
        is_external: Boolean,
    ) -> CFStringRef;
    fn CFStringGetCString(
        s: CFStringRef,
        buf: *mut libc::c_char,
        buf_size: CFIndex,
        encoding: u32,
    ) -> Boolean;
    fn CFArrayCreate(
        alloc: CFAllocatorRef,
        values: *const *const c_void,
        num_values: CFIndex,
        callbacks: *const c_void,
    ) -> CFArrayRef;
    fn CFArrayGetCount(arr: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(arr: CFArrayRef, idx: CFIndex) -> *const c_void;
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
}

fn sc_api() -> Option<ScApi> {
    static API: OnceLock<Option<ScApi>> = OnceLock::new();
    *API.get_or_init(|| {
        // SAFETY: static NUL-terminated Apple framework path kept loaded for process lifetime.
        let lib = unsafe {
            libc::dlopen(
                c"/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            )
        };
        if lib.is_null() {
            return None;
        }
        let sym = |name: &CStr| unsafe { libc::dlsym(lib, name.as_ptr()) };
        let (c, v, k, s, r) = (
            sym(c"SCDynamicStoreCreate"),
            sym(c"SCDynamicStoreCopyValue"),
            sym(c"SCDynamicStoreCopyKeyList"),
            sym(c"SCDynamicStoreSetNotificationKeys"),
            sym(c"SCDynamicStoreCreateRunLoopSource"),
        );
        if c.is_null() || v.is_null() || k.is_null() || s.is_null() || r.is_null() {
            return None;
        }
        // SAFETY: symbol signatures match `<SystemConfiguration/SCDynamicStore.h>`.
        unsafe {
            Some(ScApi {
                create: std::mem::transmute::<*mut c_void, FnScCreate>(c),
                copy_value: std::mem::transmute::<*mut c_void, FnScCopyValue>(v),
                copy_key_list: std::mem::transmute::<*mut c_void, FnScCopyKeyList>(k),
                set_keys: std::mem::transmute::<*mut c_void, FnScSetKeys>(s),
                create_rl_source: std::mem::transmute::<*mut c_void, FnScCreateRunLoopSource>(r),
            })
        }
    })
}

struct CfGuard(CFTypeRef);

impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned CoreFoundation object.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cf_str(text: &str) -> Option<CfGuard> {
    // SAFETY: `text` is valid UTF-8 for `text.len()` bytes.
    let ptr = unsafe {
        CFStringCreateWithBytes(
            std::ptr::null(),
            text.as_ptr(),
            text.len() as CFIndex,
            CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    (!ptr.is_null()).then_some(CfGuard(ptr))
}

fn cf_to_string(obj: CFTypeRef) -> Option<String> {
    if obj.is_null() {
        return None;
    }
    // SAFETY: `obj` is a non-null CFTypeRef.
    if unsafe { CFGetTypeID(obj) != CFStringGetTypeID() } {
        return None;
    }
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is writable for `buf.len()` bytes.
    let ok = unsafe {
        CFStringGetCString(obj, buf.as_mut_ptr().cast(), buf.len() as CFIndex, CF_STRING_ENCODING_UTF8)
    };
    if ok == 0 {
        return None;
    }
    let cstr = CStr::from_bytes_until_nul(&buf).ok()?;
    cstr.to_str().ok().map(str::to_owned)
}

fn is_ascii_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b > 0x20 && b < 0x7f)
}

fn cf_string_array(arr: CFTypeRef) -> Vec<String> {
    if arr.is_null() {
        return Vec::new();
    }
    // SAFETY: `arr` is non-null.
    if unsafe { CFGetTypeID(arr) != CFArrayGetTypeID() } {
        return Vec::new();
    }
    // SAFETY: `arr` has CFArray type ID.
    let count = unsafe { CFArrayGetCount(arr) };
    let mut out = Vec::new();
    for i in 0..count {
        // SAFETY: `0 <= i < count`.
        let item = unsafe { CFArrayGetValueAtIndex(arr, i) };
        if let Some(s) = cf_to_string(item) {
            out.push(s);
        }
    }
    out
}

fn format_dns_snapshot(api: ScApi, store: SCDynamicStoreRef) -> String {
    let mut out = String::new();
    let push_line = |buf: &mut String, line: &str| {
        if buf.len() + line.len() < MAX_PAYLOAD {
            buf.push_str(line);
            buf.push('\n');
        }
    };

    let Some(k_global) = cf_str("State:/Network/Global/DNS") else { return out };
    let Some(k_servers) = cf_str("ServerAddresses") else { return out };
    let Some(k_supp) = cf_str("SupplementalMatchDomains") else { return out };
    let Some(k_match) = cf_str("MatchDomains") else { return out };
    let Some(k_pat) = cf_str("State:/Network/Service/[^/]+/DNS") else { return out };

    // SAFETY: `store` and `k_global` are valid CF objects.
    let global_val = unsafe { (api.copy_value)(store, k_global.0) };
    if !global_val.is_null() {
        let _g = CfGuard(global_val);
        // SAFETY: `global_val` is non-null.
        if unsafe { CFGetTypeID(global_val) == CFDictionaryGetTypeID() } {
            // SAFETY: `global_val` is a CFDictionary.
            let addrs = unsafe { CFDictionaryGetValue(global_val, k_servers.0) };
            for ip in cf_string_array(addrs) {
                if is_ascii_token(&ip) {
                    push_line(&mut out, &format!("G {ip}"));
                }
            }
        }
    }

    // SAFETY: `store` and `k_pat` are valid CF objects.
    let keys = unsafe { (api.copy_key_list)(store, k_pat.0) };
    if !keys.is_null() {
        let _k = CfGuard(keys);
        // SAFETY: `keys` is a CFArray returned by `SCDynamicStoreCopyKeyList`.
        let count = unsafe { CFArrayGetCount(keys) };
        for i in 0..count {
            // SAFETY: `0 <= i < count`.
            let key = unsafe { CFArrayGetValueAtIndex(keys, i) };
            if key.is_null() {
                continue;
            }
            // SAFETY: `key` is a CFString from `keys`.
            let svc = unsafe { (api.copy_value)(store, key) };
            if svc.is_null() {
                continue;
            }
            let _s = CfGuard(svc);
            // SAFETY: `svc` is non-null.
            if unsafe { CFGetTypeID(svc) != CFDictionaryGetTypeID() } {
                continue;
            }
            // SAFETY: `svc` is a CFDictionary.
            let addrs: Vec<String> = cf_string_array(unsafe { CFDictionaryGetValue(svc, k_servers.0) })
                .into_iter()
                .filter(|s| is_ascii_token(s))
                .collect();
            if addrs.is_empty() {
                continue;
            }
            // SAFETY: `svc` is a CFDictionary.
            let mut domains = cf_string_array(unsafe { CFDictionaryGetValue(svc, k_supp.0) });
            if domains.is_empty() {
                // SAFETY: `svc` is a CFDictionary.
                domains = cf_string_array(unsafe { CFDictionaryGetValue(svc, k_match.0) });
            }
            for dom in domains {
                if dom.is_empty() || dom == "*" {
                    for ip in &addrs {
                        push_line(&mut out, &format!("G {ip}"));
                    }
                } else if is_ascii_token(&dom) {
                    push_line(&mut out, &format!("S {dom} {}", addrs.join(",")));
                }
            }
        }
    }
    out
}

struct WatchState {
    api: ScApi,
    write_fd: OwnedFd,
    last: Option<String>,
}

impl WatchState {
    fn push(&mut self, store: SCDynamicStoreRef) {
        let payload = format_dns_snapshot(self.api, store);
        if self.last.as_deref() == Some(payload.as_str()) {
            return;
        }
        let bytes = payload.as_bytes();
        let mut frame = Vec::with_capacity(4 + bytes.len());
        frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        frame.extend_from_slice(bytes);
        let mut off = 0usize;
        while off < frame.len() {
            // SAFETY: `self.write_fd` is a valid non-blocking pipe write end.
            let n = unsafe {
                libc::write(self.write_fd.as_raw_fd(), frame[off..].as_ptr().cast(), frame.len() - off)
            };
            if n > 0 {
                off += n as usize;
                continue;
            }
            if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        self.last = Some(payload);
    }
}

unsafe extern "C" fn on_dns_change(store: SCDynamicStoreRef, _changed_keys: CFArrayRef, info: *mut c_void) {
    if info.is_null() {
        return;
    }
    // SAFETY: `info` points to `WatchState` alive on the run-loop thread for the store's lifetime.
    let state = unsafe { &mut *(info.cast::<WatchState>()) };
    state.push(store);
}

struct RunLoopSlot {
    rl: Option<usize>,
    stopped: bool,
}

/// Live `SCDynamicStore` DNS watcher thread that stops cleanly on `Drop`.
pub(super) struct DnsWatch {
    slot: Arc<(Mutex<RunLoopSlot>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl DnsWatch {
    /// Starts watching macOS DNS/VPN changes and pushes snapshots into `write_fd`.
    pub(super) fn start(write_fd: OwnedFd) -> io::Result<Self> {
        let api = sc_api()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "SystemConfiguration unavailable"))?;
        // Set non-blocking so a stalled child can never block the watcher thread.
        // SAFETY: `write_fd` is an open owned descriptor.
        unsafe {
            let flags = libc::fcntl(write_fd.as_raw_fd(), libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(write_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        let slot = Arc::new((Mutex::new(RunLoopSlot { rl: None, stopped: false }), Condvar::new()));
        let slot_bg = Arc::clone(&slot);
        let thread = thread::Builder::new().name("gh-dns-watch".to_owned()).spawn(move || {
            let mut state = WatchState { api, write_fd, last: None };
            let Some(name) = cf_str("com.ruxn.guesthouse.agent.dns-watch") else {
                signal_ready(&slot_bg, None);
                return;
            };
            let mut ctx = SCDynamicStoreContext {
                version: 0,
                info: (&raw mut state).cast(),
                retain: None,
                release: None,
                copy_description: None,
            };
            // SAFETY: `name` and `ctx` are valid for the lifetime of `store`.
            let store = unsafe { (api.create)(std::ptr::null(), name.0, Some(on_dns_change), &raw mut ctx) };
            if store.is_null() {
                signal_ready(&slot_bg, None);
                return;
            }
            let _store_guard = CfGuard(store);

            let (Some(k_dns), Some(k_v4), Some(k_v6), Some(p_svc)) = (
                cf_str("State:/Network/Global/DNS"),
                cf_str("State:/Network/Global/IPv4"),
                cf_str("State:/Network/Global/IPv6"),
                cf_str("State:/Network/Service/[^/]+/DNS"),
            ) else {
                signal_ready(&slot_bg, None);
                return;
            };
            let key_ptrs = [k_dns.0, k_v4.0, k_v6.0];
            let pat_ptrs = [p_svc.0];
            // SAFETY: pointer arrays are valid for their given lengths.
            let keys = unsafe {
                CFArrayCreate(std::ptr::null(), key_ptrs.as_ptr(), 3, &raw const kCFTypeArrayCallBacks)
            };
            let pats = unsafe {
                CFArrayCreate(std::ptr::null(), pat_ptrs.as_ptr(), 1, &raw const kCFTypeArrayCallBacks)
            };
            let _kg = CfGuard(keys);
            let _pg = CfGuard(pats);
            // SAFETY: `store`, `keys`, `pats` are valid CF objects.
            if keys.is_null() || pats.is_null() || unsafe { (api.set_keys)(store, keys, pats) } == 0 {
                signal_ready(&slot_bg, None);
                return;
            }
            // SAFETY: `store` is valid.
            let source = unsafe { (api.create_rl_source)(std::ptr::null(), store, 0) };
            if source.is_null() {
                signal_ready(&slot_bg, None);
                return;
            }
            let _src_guard = CfGuard(source);

            // Emit initial snapshot before entering the run loop.
            state.push(store);

            // SAFETY: running on our dedicated CFRunLoop thread.
            let rl = unsafe { CFRunLoopGetCurrent() };
            // SAFETY: retain `rl` for cross-thread `CFRunLoopStop`.
            unsafe {
                CFRetain(rl);
                CFRunLoopAddSource(rl, source, kCFRunLoopDefaultMode);
            }
            let already_stopped = signal_ready(&slot_bg, Some(rl as usize));
            if !already_stopped {
                // SAFETY: `rl` has our run-loop source attached.
                unsafe { CFRunLoopRun() };
            }
            // SAFETY: clean removal and release of retained run loop.
            unsafe {
                CFRunLoopRemoveSource(rl, source, kCFRunLoopDefaultMode);
                CFRelease(rl);
            }
        })?;

        {
            let (lock, cvar) = &*slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while guard.rl.is_none() && !guard.stopped {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
        Ok(Self { slot, thread: Some(thread) })
    }
}

fn signal_ready(slot: &(Mutex<RunLoopSlot>, Condvar), rl: Option<usize>) -> bool {
    let (lock, cvar) = slot;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.rl = rl;
    if rl.is_none() {
        guard.stopped = true;
    }
    let stopped = guard.stopped;
    cvar.notify_all();
    stopped
}

impl Drop for DnsWatch {
    fn drop(&mut self) {
        let rl = {
            let (lock, cvar) = &*self.slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
            cvar.notify_all();
            guard.rl
        };
        if let Some(ptr) = rl {
            // SAFETY: `ptr` was retained by the watcher thread until after `CFRunLoopRun` returns.
            unsafe { CFRunLoopStop(ptr as CFRunLoopRef) };
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::FromRawFd;

    #[test]
    fn watcher_emits_initial_length_prefixed_dns_frame_and_stops_cleanly() {
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: `fds` were just returned by `pipe`.
        unsafe {
            libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        }
        // SAFETY: wrapping freshly created descriptors.
        let mut rd = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let watch = DnsWatch::start(wr).expect("DnsWatch should start");
        let mut hdr = [0u8; 4];
        rd.read_exact(&mut hdr).expect("read initial frame header");
        let len = u32::from_le_bytes(hdr) as usize;
        assert!(len <= MAX_PAYLOAD, "unexpected frame length {len}");
        let mut body = vec![0u8; len];
        rd.read_exact(&mut body).expect("read initial frame body");
        let text = std::str::from_utf8(&body).expect("utf-8 payload");
        for line in text.lines() {
            assert!(line.starts_with("G ") || line.starts_with("S "), "bad line: {line}");
        }
        drop(watch);
    }
}
