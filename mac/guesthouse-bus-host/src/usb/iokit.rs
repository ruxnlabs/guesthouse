// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Safe Rust wrapper around `iokit_usb.c` implementing async [`UsbHostBackend`] via macOS `IOKit`
//! (`CFRunLoop` async transfers, immediate unplug notifications, and isochronous pipes).

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex};

use crate::shm::{PipePair, drain_pipe_fd};

use super::{UsbControlReply, UsbDeviceSpeed, UsbEvent, UsbHostBackend, UsbTransferReply};

const GH_USB_OK: i32 = 0;
const GH_USB_STALL: i32 = 1;
const GH_USB_NAK: i32 = 2;
const GH_USB_GONE: i32 = 3;
const GH_USB_PENDING: i32 = 4;

type DoneCb = unsafe extern "C" fn(*mut c_void, u32, u8, i32, *const u8, u32);
type UnplugCb = unsafe extern "C" fn(*mut c_void, u32);

unsafe extern "C" {
    fn gh_usb_runtime_new(on_done: DoneCb, on_unplug: UnplugCb, cb_ctx: *mut c_void) -> *mut c_void;
    fn gh_usb_runtime_destroy(runtime: *mut c_void);
    fn gh_usb_open_async(
        runtime: *mut c_void,
        user_id: u32,
        vid: u16,
        pid: u16,
        location_id: u32,
        out_speed: *mut u8,
        out_handle: *mut *mut c_void,
    ) -> i32;
    fn gh_usb_close(handle: *mut c_void);
    fn gh_usb_reset(handle: *mut c_void) -> i32;
    fn gh_usb_control_async(handle: *mut c_void, setup: *const u8, data_out: *const u8, len: u32) -> i32;
    fn gh_usb_transfer_async(handle: *mut c_void, ep_addr: u8, data_out: *const u8, len: u32) -> i32;
    fn gh_usb_cancel(handle: *mut c_void, ep_addr: u8);
}

struct HandlePtr(*mut c_void);

// SAFETY: Every handle is exclusively accessed under `IokitUsbBackend::inner` mutex.
unsafe impl Send for HandlePtr {}

impl Drop for HandlePtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: pointer was returned by `gh_usb_open_async` and closed once on drop.
            unsafe {
                gh_usb_close(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

struct RuntimePtr(*mut c_void);

// SAFETY: `GhUsbRuntime` synchronizes internally with its own pthread mutex and CFRunLoop.
unsafe impl Send for RuntimePtr {}

/// Shared async event sink between the C `CFRunLoop` callbacks and [`IokitUsbBackend`].
#[derive(Default)]
struct AsyncQueue {
    events: VecDeque<UsbEvent>,
    /// Endpoints currently cancelled; bool indicates whether a late IN reply should be kept.
    cancelled: HashMap<(u32, u8), bool>,
    /// Kept IN data from a cancelled transfer that the guest stopped and may ask for again.
    kept: HashMap<(u32, u8), Vec<u8>>,
    /// Handles whose physical device was terminated; stays set until `close(handle)`.
    unplugged: HashSet<u32>,
    /// Handles currently open (so late callbacks after `close` are ignored).
    open_handles: HashSet<u32>,
}

struct CallbackSink {
    queue: Mutex<AsyncQueue>,
    wake: PipePair,
}

impl CallbackSink {
    fn new() -> Self {
        Self { queue: Mutex::new(AsyncQueue::default()), wake: PipePair::new().expect("usb wake pipe") }
    }

    fn push_done(&self, handle: u32, ep_addr: u8, rc: i32, data: Vec<u8>) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if !q.open_handles.contains(&handle) {
            return;
        }
        if rc == GH_USB_GONE {
            if q.unplugged.insert(handle) {
                q.events.push_back(UsbEvent::Unplugged { handle });
                self.wake.kick();
            }
            return;
        }
        if let Some(keep) = q.cancelled.remove(&(handle, ep_addr)) {
            if keep && rc == GH_USB_OK && !data.is_empty() {
                q.kept.insert((handle, ep_addr), data);
            }
            return;
        }
        let reply = match rc {
            GH_USB_OK => UsbTransferReply::Data(data),
            GH_USB_STALL => UsbTransferReply::Stall,
            GH_USB_NAK => UsbTransferReply::Nak,
            _ => UsbTransferReply::Stall,
        };
        q.events.push_back(UsbEvent::Done { handle, ep_addr, reply });
        self.wake.kick();
    }

    fn push_unplug(&self, handle: u32) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if !q.open_handles.contains(&handle) {
            return;
        }
        if q.unplugged.insert(handle) {
            q.events.push_back(UsbEvent::Unplugged { handle });
            self.wake.kick();
        }
    }

    fn next_event(&self) -> Option<UsbEvent> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ev) = q.events.pop_front() {
            if q.events.is_empty() && q.unplugged.is_empty() {
                let _ = drain_pipe_fd(self.wake.read_fd());
            }
            return Some(ev);
        }
        if let Some(&handle) = q.unplugged.iter().next() {
            return Some(UsbEvent::Unplugged { handle });
        }
        let _ = drain_pipe_fd(self.wake.read_fd());
        None
    }
}

unsafe extern "C" fn on_done_trampoline(
    ctx: *mut c_void,
    user_id: u32,
    ep_addr: u8,
    rc: i32,
    data: *const u8,
    len: u32,
) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is an `Arc::into_raw` pointer kept alive until after `gh_usb_runtime_destroy`.
    let sink = unsafe { &*(ctx as *const CallbackSink) };
    let payload = if !data.is_null() && len > 0 {
        // SAFETY: `data` points to `len` valid bytes for the duration of the callback.
        unsafe { std::slice::from_raw_parts(data, len as usize).to_vec() }
    } else {
        Vec::new()
    };
    sink.push_done(user_id, ep_addr, rc, payload);
}

unsafe extern "C" fn on_unplug_trampoline(ctx: *mut c_void, user_id: u32) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is an `Arc::into_raw` pointer kept alive until after `gh_usb_runtime_destroy`.
    let sink = unsafe { &*(ctx as *const CallbackSink) };
    sink.push_unplug(user_id);
}

struct Inner {
    next_id: u32,
    handles: HashMap<u32, HandlePtr>,
    runtime: Option<RuntimePtr>,
}

/// Production macOS `IOKit` USB host backend with async `CFRunLoop` transfers and unplug events.
pub struct IokitUsbBackend {
    inner: Mutex<Inner>,
    sink: Arc<CallbackSink>,
}

impl IokitUsbBackend {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner { next_id: 1, handles: HashMap::new(), runtime: None }),
            sink: Arc::new(CallbackSink::new()),
        }
    }

    fn ensure_runtime(inner: &mut Inner, sink: &Arc<CallbackSink>) -> Result<*mut c_void, String> {
        if let Some(rt) = &inner.runtime {
            return Ok(rt.0);
        }
        let ctx = Arc::as_ptr(sink) as *mut c_void;
        // SAFETY: `sink` lives inside `IokitUsbBackend` and `Drop` destroys the runtime before
        // `sink` is dropped.
        let rt = unsafe { gh_usb_runtime_new(on_done_trampoline, on_unplug_trampoline, ctx) };
        if rt.is_null() {
            return Err("Failed to start macOS IOKit USB runloop thread.".to_owned());
        }
        inner.runtime = Some(RuntimePtr(rt));
        Ok(rt)
    }
}

impl Drop for IokitUsbBackend {
    fn drop(&mut self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Close all device handles while the CFRunLoop thread is still running its teardown barrier.
        st.handles.clear();
        if let Some(rt) = st.runtime.take() {
            // SAFETY: all handles referencing `rt` have been closed and joined.
            unsafe {
                gh_usb_runtime_destroy(rt.0);
            }
        }
    }
}

impl Default for IokitUsbBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_location_id(device_id: &str) -> u32 {
    // Device IDs generated by `mac/host/src/usb.rs` contain `-0x<hex>`
    // (e.g. `usb-0781-5581-0x01210000`, optionally followed by `-<n>` when disambiguated).
    for token in device_id.rsplit('-') {
        if let Some(hex) = token.strip_prefix("0x").or_else(|| token.strip_prefix("0X"))
            && let Ok(loc) = u32::from_str_radix(hex, 16)
        {
            return loc;
        }
    }
    0
}

/// Splits a total isochronous payload length into per-microframe request sizes (up to 32 frames).
pub fn plan_isoc_frames(total_len: usize, max_pkt: usize) -> Vec<u16> {
    let pkt = max_pkt.clamp(1, usize::from(u16::MAX));
    let count = if total_len == 0 { 1 } else { total_len.div_ceil(pkt).min(32) };
    let mut left = total_len;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let chunk = left.min(pkt);
        out.push(chunk as u16);
        left -= chunk;
    }
    out
}

/// Compacts sparse per-frame IN data from `IOUSBIsocFrame` slots into a contiguous payload.
pub fn compact_isoc_in_frames(buf: &[u8], max_pkt: usize, act_counts: &[u16]) -> Vec<u8> {
    let pkt = max_pkt.max(1);
    let mut out = Vec::with_capacity(act_counts.iter().map(|&n| usize::from(n)).sum());
    for (i, &n) in act_counts.iter().enumerate() {
        let start = i.saturating_mul(pkt);
        let end = start.saturating_add(usize::from(n));
        if end <= buf.len() && n > 0 {
            out.extend_from_slice(&buf[start..end]);
        }
    }
    out
}

impl UsbHostBackend for IokitUsbBackend {
    fn open(
        &self,
        device_id: &str,
        vendor_id: u16,
        product_id: u16,
    ) -> Result<(u32, UsbDeviceSpeed), String> {
        let loc = parse_location_id(device_id);
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rt = Self::ensure_runtime(&mut st, &self.sink)?;
        let id = st.next_id;
        st.next_id = st.next_id.wrapping_add(1).max(1);

        {
            let mut q = self.sink.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.open_handles.insert(id);
        }

        let mut speed_raw: u8 = 0;
        let mut raw_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `rt` is a live runtime and output pointers are valid stack locals.
        let rc = unsafe {
            gh_usb_open_async(rt, id, vendor_id, product_id, loc, &raw mut speed_raw, &raw mut raw_ptr)
        };
        if rc != GH_USB_OK || raw_ptr.is_null() {
            let mut q = self.sink.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.open_handles.remove(&id);
            q.unplugged.remove(&id);
            q.events.retain(|ev| !matches!(ev, UsbEvent::Unplugged { handle } if *handle == id));
            return Err(format!(
                "Could not open host USB device {vendor_id:04x}:{product_id:04x} (it may be busy or detached)."
            ));
        }
        st.handles.insert(id, HandlePtr(raw_ptr));
        Ok((id, UsbDeviceSpeed::from_iokit(speed_raw)))
    }

    fn close(&self, handle: u32) {
        {
            let mut q = self.sink.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.open_handles.remove(&handle);
            q.unplugged.remove(&handle);
            q.cancelled.retain(|&(h, _), _| h != handle);
            q.kept.retain(|&(h, _), _| h != handle);
            q.events.retain(|ev| match ev {
                UsbEvent::Done { handle: h, .. } | UsbEvent::Unplugged { handle: h } => *h != handle,
                UsbEvent::Idle => true,
            });
        }
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).handles.remove(&handle);
    }

    fn reset(&self, handle: u32) -> Result<(), String> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ptr = st.handles.get(&handle).ok_or_else(|| "USB handle not open".to_owned())?.0;
        // SAFETY: `ptr` is valid while `st` mutex is held.
        let rc = unsafe { gh_usb_reset(ptr) };
        match rc {
            GH_USB_OK => Ok(()),
            GH_USB_GONE => Err("USB device is no longer attached".to_owned()),
            _ => Err("USB device reset failed".to_owned()),
        }
    }

    fn control(&self, handle: u32, setup: [u8; 8], data_out: &[u8]) -> Result<UsbControlReply, String> {
        let is_in = (setup[0] & 0x80) != 0;
        let wlen = u16::from_le_bytes([setup[6], setup[7]]) as usize;
        let len = if is_in { wlen } else { data_out.len().min(wlen) };
        {
            let mut q = self.sink.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.unplugged.contains(&handle) {
                return Ok(UsbControlReply::Gone);
            }
            q.cancelled.remove(&(handle, 0));
        }

        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ptr = st.handles.get(&handle).ok_or_else(|| "USB handle not open".to_owned())?.0;
        let out_ptr = if is_in || data_out.is_empty() { std::ptr::null() } else { data_out.as_ptr() };
        // SAFETY: `setup` has 8 bytes and `out_ptr` is valid for `len` bytes when non-null.
        let rc = unsafe { gh_usb_control_async(ptr, setup.as_ptr(), out_ptr, len as u32) };
        match rc {
            GH_USB_PENDING => Ok(UsbControlReply::Pending),
            GH_USB_OK => Ok(UsbControlReply::Ack),
            GH_USB_STALL => Ok(UsbControlReply::Stall),
            GH_USB_GONE => Ok(UsbControlReply::Gone),
            GH_USB_NAK => Err("USB control transfer timed out".to_owned()),
            _ => Err("USB control transfer failed".to_owned()),
        }
    }

    fn transfer(
        &self,
        handle: u32,
        ep_addr: u8,
        data_out: &[u8],
        max_in_len: usize,
    ) -> Result<UsbTransferReply, String> {
        let is_in = (ep_addr & 0x80) != 0;
        {
            let mut q = self.sink.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.unplugged.contains(&handle) {
                return Ok(UsbTransferReply::Gone);
            }
            q.cancelled.remove(&(handle, ep_addr));
            if is_in && let Some(mut kept) = q.kept.remove(&(handle, ep_addr)) {
                kept.truncate(max_in_len);
                return Ok(UsbTransferReply::Data(kept));
            }
        }

        let len = if is_in { max_in_len.min(1024 * 1024) } else { data_out.len() };
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ptr = st.handles.get(&handle).ok_or_else(|| "USB handle not open".to_owned())?.0;
        let out_ptr = if is_in || data_out.is_empty() { std::ptr::null() } else { data_out.as_ptr() };
        // SAFETY: `ptr` is valid while `st` mutex is held; `out_ptr` is valid for `len` bytes when non-null.
        let rc = unsafe { gh_usb_transfer_async(ptr, ep_addr, out_ptr, len as u32) };
        match rc {
            GH_USB_PENDING => Ok(UsbTransferReply::Pending),
            GH_USB_NAK => Ok(UsbTransferReply::Nak),
            GH_USB_STALL => Ok(UsbTransferReply::Stall),
            GH_USB_GONE => Ok(UsbTransferReply::Gone),
            _ => Err("USB endpoint transfer failed".to_owned()),
        }
    }

    fn cancel(&self, handle: u32, ep_addr: u8, keep: bool) {
        {
            let mut q = self.sink.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.cancelled.insert((handle, ep_addr), keep);
            if !keep {
                q.kept.remove(&(handle, ep_addr));
            }
            q.events.retain(|ev| {
                !matches!(ev, UsbEvent::Done { handle: h, ep_addr: ep, .. } if *h == handle && *ep == ep_addr)
            });
        }
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ptr) = st.handles.get(&handle) {
            // SAFETY: `ptr.0` is valid while `st` mutex is held.
            unsafe {
                gh_usb_cancel(ptr.0, ep_addr);
            }
        }
    }

    fn next_event(&self) -> Option<UsbEvent> {
        self.sink.next_event()
    }

    fn watched_read(&self) -> Vec<RawFd> {
        vec![self.sink.wake.read_fd()]
    }

    fn abort_all(&self) {
        self.sink.wake.kick();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb::tests::TestDir;
    use crate::usb::{UsbHelperClient, UsbHelperConfig, UsbHelperServer};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn parses_location_id_with_and_without_disambiguation_suffix() {
        assert_eq!(parse_location_id("usb-0781-5581-0x01210000"), 0x0121_0000);
        assert_eq!(parse_location_id("usb-0781-5581-0x01210000-2"), 0x0121_0000);
        assert_eq!(parse_location_id("usb-0781-5581-0"), 0);
    }

    #[test]
    fn plans_and_compacts_isochronous_frames() {
        assert_eq!(plan_isoc_frames(2500, 1024), vec![1024, 1024, 452]);
        assert_eq!(plan_isoc_frames(0, 1024), vec![0]);
        assert_eq!(plan_isoc_frames(100_000, 512).len(), 32);

        let mut buf = vec![0u8; 24];
        buf[0..3].copy_from_slice(b"abc");
        buf[8..10].copy_from_slice(b"de");
        buf[16..20].copy_from_slice(b"fghi");
        assert_eq!(compact_isoc_in_frames(&buf, 8, &[3, 2, 4]), b"abcdefghi");
    }

    #[test]
    fn callback_sink_handles_done_unplug_and_cancel_keep_semantics() {
        let sink = CallbackSink::new();
        sink.queue.lock().unwrap().open_handles.insert(7);

        sink.push_done(7, 0x81, GH_USB_OK, vec![1, 2, 3]);
        assert_eq!(
            sink.next_event(),
            Some(UsbEvent::Done { handle: 7, ep_addr: 0x81, reply: UsbTransferReply::Data(vec![1, 2, 3]) })
        );
        assert_eq!(sink.next_event(), None);

        // Cancelled with keep=true stashes late IN data instead of emitting Done.
        sink.queue.lock().unwrap().cancelled.insert((7, 0x82), true);
        sink.push_done(7, 0x82, GH_USB_OK, vec![9, 8]);
        assert_eq!(sink.next_event(), None);
        assert_eq!(sink.queue.lock().unwrap().kept.remove(&(7, 0x82)), Some(vec![9, 8]));

        // Unplug repeats until handle is closed.
        sink.push_unplug(7);
        assert_eq!(sink.next_event(), Some(UsbEvent::Unplugged { handle: 7 }));
        assert_eq!(sink.next_event(), Some(UsbEvent::Unplugged { handle: 7 }));
    }

    struct ReadWakeMock {
        sink: Arc<CallbackSink>,
    }

    impl UsbHostBackend for ReadWakeMock {
        fn open(&self, _: &str, _: u16, _: u16) -> Result<(u32, UsbDeviceSpeed), String> {
            self.sink.queue.lock().unwrap().open_handles.insert(1);
            Ok((1, UsbDeviceSpeed::High))
        }
        fn close(&self, h: u32) {
            let mut q = self.sink.queue.lock().unwrap();
            q.open_handles.remove(&h);
            q.unplugged.remove(&h);
        }
        fn reset(&self, _: u32) -> Result<(), String> {
            Ok(())
        }
        fn control(&self, _: u32, _: [u8; 8], _: &[u8]) -> Result<UsbControlReply, String> {
            Ok(UsbControlReply::Pending)
        }
        fn transfer(&self, _: u32, _: u8, _: &[u8], _: usize) -> Result<UsbTransferReply, String> {
            Ok(UsbTransferReply::Pending)
        }
        fn next_event(&self) -> Option<UsbEvent> {
            self.sink.next_event()
        }
        fn watched_read(&self) -> Vec<RawFd> {
            vec![self.sink.wake.read_fd()]
        }
    }

    #[test]
    fn usb_helper_wait_wakes_immediately_from_watched_read_pipe() {
        let dir = TestDir::new();
        let sock = dir.0.join("usb.sock");
        let sink = Arc::new(CallbackSink::new());
        let server = UsbHelperServer::start(UsbHelperConfig {
            socket_path: sock.clone(),
            backend: Arc::new(ReadWakeMock { sink: Arc::clone(&sink) }),
        })
        .unwrap();
        let client = Arc::new(UsbHelperClient::connect(&sock).unwrap());
        let (h, _) = client.open("usb-test", 1, 2).unwrap();
        assert_eq!(client.wait(Duration::from_secs(5)).unwrap(), UsbEvent::Idle);

        let (tx, rx) = mpsc::channel();
        let c = Arc::clone(&client);
        let waiter = std::thread::spawn(move || tx.send(c.wait(Duration::from_secs(10))).unwrap());
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());

        sink.push_unplug(h);
        let ev = rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
        assert_eq!(ev, UsbEvent::Unplugged { handle: h });
        waiter.join().unwrap();
        drop(server);
    }
}
