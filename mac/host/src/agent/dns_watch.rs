// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unsandboxed macOS `SCDynamicStore` DNS and split-DNS watcher feeding a pipe to sandboxed
//! `guesthouse-kosm-helper net-helper` instances so Tailscale, WireGuard, corporate VPN, and
//! Wi-Fi DNS changes take effect immediately without restarting the VM.

use std::ffi::{CStr, c_void};
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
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
    clients: Arc<Mutex<Vec<UnixStream>>>,
    last: Arc<Mutex<Option<String>>>,
}

fn write_frame_to_stream(stream: &UnixStream, frame: &[u8]) -> bool {
    let mut off = 0usize;
    while off < frame.len() {
        // SAFETY: `stream` is an open non-blocking socket with `SO_NOSIGPIPE`.
        let n = unsafe { libc::write(stream.as_raw_fd(), frame[off..].as_ptr().cast(), frame.len() - off) };
        if n > 0 {
            off += n as usize;
            continue;
        }
        if n < 0 {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => return off == 0,
                _ => return false,
            }
        }
        return false;
    }
    true
}

fn encode_frame(payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    frame.extend_from_slice(bytes);
    frame
}

impl WatchState {
    fn push(&mut self, store: SCDynamicStoreRef) {
        let payload = format_dns_snapshot(self.api, store);
        {
            let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_deref() == Some(payload.as_str()) {
                return;
            }
            *last = Some(payload.clone());
        }
        let frame = encode_frame(&payload);
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        clients.retain(|stream| write_frame_to_stream(stream, &frame));
    }
}

fn peer_uid_matches(stream: &UnixStream) -> bool {
    let mut euid: libc::uid_t = libc::uid_t::MAX;
    let mut egid: libc::gid_t = libc::gid_t::MAX;
    // SAFETY: `getpeereid` writes to valid stack pointers on macOS.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut euid, &raw mut egid) };
    // SAFETY: `geteuid` has no preconditions.
    rc == 0 && euid == unsafe { libc::geteuid() }
}

fn configure_client_stream(stream: &UnixStream) {
    let one: libc::c_int = 1;
    // SAFETY: `stream` is a valid Unix socket and `one` is a valid `c_int`.
    unsafe {
        let _ = libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const one).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        let flags = libc::fcntl(stream.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(stream.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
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

/// Live `SCDynamicStore` DNS watcher bound to a `0600` Unix socket (`<run_dir>/dns-watch.sock`).
/// Uses `posix_spawn`-clean pre-sandbox connect (no `fork()`/`pre_exec` needed).
pub(super) struct DnsWatch {
    sock_path: PathBuf,
    slot: Arc<(Mutex<RunLoopSlot>, Condvar)>,
    accept_stop: Arc<std::sync::atomic::AtomicBool>,
    sc_thread: Option<JoinHandle<()>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl DnsWatch {
    /// Binds `sock_path` (`0600`) and starts watching macOS DNS/VPN changes.
    pub(super) fn bind(sock_path: PathBuf) -> io::Result<Self> {
        let api = sc_api()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "SystemConfiguration unavailable"))?;
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;

        let clients: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));
        let last: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let slot = Arc::new((Mutex::new(RunLoopSlot { rl: None, stopped: false }), Condvar::new()));

        let slot_bg = Arc::clone(&slot);
        let clients_sc = Arc::clone(&clients);
        let last_sc = Arc::clone(&last);
        let sc_thread = thread::Builder::new().name("gh-dns-watch".to_owned()).spawn(move || {
            let mut state = WatchState { api, clients: clients_sc, last: last_sc };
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

            // Capture initial snapshot before accepting clients.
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

        let accept_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = Arc::clone(&accept_stop);
        let clients_acc = Arc::clone(&clients);
        let last_acc = Arc::clone(&last);
        let accept_thread = thread::Builder::new().name("gh-dns-accept".to_owned()).spawn(move || {
            while !stop_bg.load(std::sync::atomic::Ordering::Acquire) {
                let mut pfd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: `pfd` is a valid 1-element pollfd array.
                let rc = unsafe { libc::poll(&raw mut pfd, 1, 100) };
                if rc <= 0 {
                    continue;
                }
                while let Ok((stream, _)) = listener.accept() {
                    if !peer_uid_matches(&stream) {
                        continue;
                    }
                    configure_client_stream(&stream);
                    let initial = last_acc.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(payload) = initial
                        && !write_frame_to_stream(&stream, &encode_frame(&payload))
                    {
                        continue;
                    }
                    let mut guard = clients_acc.lock().unwrap_or_else(|e| e.into_inner());
                    guard.clear(); // One active net-helper client per VM run.
                    guard.push(stream);
                }
            }
        })?;

        Ok(Self {
            sock_path,
            slot,
            accept_stop,
            sc_thread: Some(sc_thread),
            accept_thread: Some(accept_thread),
        })
    }

    pub(super) fn socket_path(&self) -> &Path {
        &self.sock_path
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
        self.accept_stop.store(true, std::sync::atomic::Ordering::Release);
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
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.sc_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn watcher_emits_initial_length_prefixed_dns_frame_and_stops_cleanly() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = dir.path().join("dns-watch.sock");
        let watch = DnsWatch::bind(sock.clone()).expect("DnsWatch should bind");

        let mut client = UnixStream::connect(&sock).expect("connect dns-watch.sock");
        client.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut hdr = [0u8; 4];
        client.read_exact(&mut hdr).expect("read initial frame header");
        let len = u32::from_le_bytes(hdr) as usize;
        assert!(len <= MAX_PAYLOAD, "unexpected frame length {len}");
        let mut body = vec![0u8; len];
        client.read_exact(&mut body).expect("read initial frame body");
        let text = std::str::from_utf8(&body).expect("utf-8 payload");
        for line in text.lines() {
            assert!(line.starts_with("G ") || line.starts_with("S "), "bad line: {line}");
        }
        drop(watch);
        assert!(!sock.exists());
    }
}
