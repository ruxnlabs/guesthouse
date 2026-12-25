// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

mod hardening;
#[cfg(target_os = "linux")]
mod linux;
mod services;

use super::*;
use crate::ffi::{
    GuesthouseBusAudioConfig, GuesthouseBusDoorbellInfo, GuesthouseBusFsConfig, GuesthouseBusHostConfig,
    GuesthouseBusNetConfig, GuesthouseBusNetGuestFwd, GuesthouseBusNetHostFwd, GuesthouseBusSliceInfo,
    guesthouse_bus_host_audio_mixer, guesthouse_bus_host_create, guesthouse_bus_host_destroy,
    guesthouse_bus_host_doorbell_kick, guesthouse_bus_host_list_doorbells, guesthouse_bus_host_list_slices,
    guesthouse_bus_host_mmio_read, guesthouse_bus_host_mmio_write, guesthouse_bus_host_reset,
    guesthouse_bus_host_vm_state_change,
};
use guesthouse_bus_proto::{
    GH_BUS_ADMIN_MAGIC, GH_BUS_BAR4_DEFAULT_SIZE, GH_BUS_F_CLOCK_SYNC, GH_BUS_F_MSIX, GH_BUS_F_SHM_BAR4,
    GH_BUS_F_SVC_ADMIN, GH_BUS_F_SVC_INPUT, GH_BUS_F_SVC_STREAM, GH_BUS_HOST_PAUSED, GH_BUS_HOST_READY,
    GH_BUS_MAGIC, GH_BUS_PROTO_VER, GH_BUS_REG_ACK_FEATURES_LO, GH_BUS_REG_DEVICE_STATUS,
    GH_BUS_REG_FEATURES_LO, GH_BUS_REG_MAGIC, GH_BUS_REG_NUM_SERVICES, GH_BUS_REG_PROTO_VER,
    GH_BUS_REG_SHM_BAR4_SIZE, GH_BUS_REG_SVC_ARG0_LO, GH_BUS_REG_SVC_CMD, GH_BUS_REG_SVC_SELECT,
    GH_BUS_REG_SVC_STATUS, GH_BUS_REG_VTIMER_OFFSET, GH_BUS_REG_VTIMER_OFFSET_HI,
    GH_BUS_REG_VTIMER_OFFSET_LO, GH_BUS_STATUS_GUEST_OK, GH_BUS_STATUS_HOST_READY, GH_BUS_STATUS_PAUSED,
    GH_BUS_SVC_CMD_BIND_RING, GH_BUS_SVC_CMD_DISABLE_SVC, GH_BUS_SVC_CMD_ENABLE_SVC,
    GH_BUS_SVC_CMD_RESET_SVC, GH_BUS_SVC_COUNT_V1, GH_BUS_SVC_F_BAR4_SHM, GH_BUS_SVC_F_ENABLED,
    GH_BUS_SVC_F_ISOLATED_FD, GH_BUS_SVC_STATE_ACTIVE, GH_BUS_SVC_STATE_OFFLINE, GH_BUS_SVC_STATE_READY,
    GH_BUS_SVC_STATUS_EINVAL, GH_BUS_SVC_STATUS_ENOENT, GH_BUS_SVC_STATUS_ENOSYS, GH_BUS_SVC_STATUS_OK,
    GH_FS_CTRL_OFF, GhAdminPage, GhAudioHeader, GhFsCtrlHeader, GhNetHeader, GhRingHdr, svc_dir_offset,
};
use std::ffi::{CStr, CString, c_char};
use std::mem::{align_of, offset_of, size_of};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;
use std::sync::Condvar;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct TempRunDir(PathBuf);

impl TempRunDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        // Keep path short (< 60 bytes) so Unix socket sun_path stays well under 104 bytes.
        let dir = PathBuf::from(format!(
            "/tmp/gbh_{}_{}_{}",
            label,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp run_dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct MsixRecorder {
    counts: Mutex<[u64; 64]>,
    cv: Condvar,
}

impl MsixRecorder {
    fn new() -> Arc<Self> {
        Arc::new(Self { counts: Mutex::new([0; 64]), cv: Condvar::new() })
    }

    fn record(&self, vec: u32) {
        if let Ok(mut g) = self.counts.lock() {
            if (vec as usize) < g.len() {
                g[vec as usize] += 1;
            }
            self.cv.notify_all();
        }
    }

    fn count(&self, vec: u32) -> u64 {
        self.counts.lock().unwrap()[vec as usize]
    }

    fn wait_at_least(&self, vec: u32, min_count: u64, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut g = self.counts.lock().unwrap();
        while g[vec as usize] < min_count {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, res) = self.cv.wait_timeout(g, rem).unwrap();
            g = next;
            if res.timed_out() {
                break;
            }
        }
        g[vec as usize]
    }
}

struct MappedView {
    ptr: *mut u8,
    len: usize,
}

unsafe impl Send for MappedView {}
unsafe impl Sync for MappedView {}

impl MappedView {
    fn map_fd(fd: RawFd, len: usize) -> Self {
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap failed: {}", io::Error::last_os_error());
        Self { ptr: ptr.cast(), len }
    }

    fn ring_hdr(&self, offset: usize) -> &GhRingHdr {
        assert!(offset + size_of::<GhRingHdr>() <= self.len);
        unsafe { &*self.ptr.add(offset).cast::<GhRingHdr>() }
    }

    fn admin_page(&self) -> &GhAdminPage {
        assert!(size_of::<GhAdminPage>() <= self.len);
        unsafe { &*self.ptr.cast::<GhAdminPage>() }
    }

    fn fs_ctrl_header(&self) -> &GhFsCtrlHeader {
        let off = GH_FS_CTRL_OFF as usize;
        assert!(off + size_of::<GhFsCtrlHeader>() <= self.len);
        unsafe { &*self.ptr.add(off).cast::<GhFsCtrlHeader>() }
    }

    fn net_header(&self) -> &GhNetHeader {
        assert!(size_of::<GhNetHeader>() <= self.len);
        unsafe { &*self.ptr.cast::<GhNetHeader>() }
    }

    fn audio_header(&self) -> &GhAudioHeader {
        assert!(size_of::<GhAudioHeader>() <= self.len);
        unsafe { &*self.ptr.cast::<GhAudioHeader>() }
    }
}

impl Drop for MappedView {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

fn make_host(
    run_dir: &Path,
    service_mask: u32,
    msix: Arc<MsixRecorder>,
    clock_val: Arc<AtomicU64>,
) -> GuesthouseBusHost {
    let m = Arc::clone(&msix);
    let c = Arc::clone(&clock_val);
    GuesthouseBusHost::create(HostConfig {
        run_dir: run_dir.to_path_buf(),
        service_mask,
        callbacks: HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.record(v))),
            clock_offset: ClockOffsetHandler::Rust(Arc::new(move || c.load(Ordering::Relaxed))),
        },
        fs: None,
        net: None,
        audio: None,
    })
    .expect("create GuesthouseBusHost")
}

#[test]
fn mmio_service_directory_and_admin_clock_resume() {
    let dir = TempRunDir::new("mmio");
    let msix = MsixRecorder::new();
    let clock = Arc::new(AtomicU64::new(0x1122_3344_5566_7788));
    let host = make_host(
        dir.path(),
        GH_BUS_HOST_SVC_INPUT | GH_BUS_HOST_SVC_STREAM,
        Arc::clone(&msix),
        Arc::clone(&clock),
    );

    // Global identification & geometry registers
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_MAGIC), 4), u64::from(GH_BUS_MAGIC));
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_PROTO_VER), 4), u64::from(GH_BUS_PROTO_VER));
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_DEVICE_STATUS), 4), u64::from(GH_BUS_STATUS_HOST_READY));
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_NUM_SERVICES), 4), u64::from(GH_BUS_SVC_COUNT_V1));
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_SHM_BAR4_SIZE), 8), GH_BUS_BAR4_DEFAULT_SIZE);

    // Features negotiation masks out unsupported bits
    let offered = host.mmio_read(u64::from(GH_BUS_REG_FEATURES_LO), 8);
    assert_ne!(offered & GH_BUS_F_MSIX, 0);
    assert_ne!(offered & GH_BUS_F_SHM_BAR4, 0);
    assert_ne!(offered & GH_BUS_F_CLOCK_SYNC, 0);
    assert_ne!(offered & GH_BUS_F_SVC_ADMIN, 0);
    assert_ne!(offered & GH_BUS_F_SVC_INPUT, 0);
    assert_ne!(offered & GH_BUS_F_SVC_STREAM, 0);

    host.mmio_write(u64::from(GH_BUS_REG_ACK_FEATURES_LO), u64::MAX, 8);
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_ACK_FEATURES_LO), 8), offered);

    // Guest marks GUEST_OK while host keeps HOST_READY
    host.mmio_write(u64::from(GH_BUS_REG_DEVICE_STATUS), u64::from(GH_BUS_STATUS_GUEST_OK), 4);
    assert_eq!(
        host.mmio_read(u64::from(GH_BUS_REG_DEVICE_STATUS), 4),
        u64::from(GH_BUS_STATUS_HOST_READY | GH_BUS_STATUS_GUEST_OK)
    );

    // Paired LO/HI and 64-bit VTIMER_OFFSET reads
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_VTIMER_OFFSET), 8), 0x1122_3344_5566_7788);
    let lo = host.mmio_read(u64::from(GH_BUS_REG_VTIMER_OFFSET_LO), 4);
    let hi = host.mmio_read(u64::from(GH_BUS_REG_VTIMER_OFFSET_HI), 4);
    assert_eq!(lo | (hi << 32), 0x1122_3344_5566_7788);

    // Service Directory entries: Input (2), Stream (4), offline FS (3)
    let stream_dir = u64::from(svc_dir_offset(GH_BUS_SVC_STREAM).unwrap());
    assert_eq!(host.mmio_read(stream_dir, 4), u64::from(GH_BUS_SVC_STREAM));
    let stream_flags = host.mmio_read(stream_dir + 8, 4) as u32;
    assert_ne!(stream_flags & GH_BUS_SVC_F_ENABLED, 0);
    assert_ne!(stream_flags & GH_BUS_SVC_F_BAR4_SHM, 0);
    assert_ne!(stream_flags & GH_BUS_SVC_F_ISOLATED_FD, 0);
    assert_eq!(host.mmio_read(stream_dir + 12, 4), u64::from(GH_BUS_SVC_STATE_READY));
    assert_eq!(host.mmio_read(stream_dir + 16, 2), u64::from(GH_STREAM_NUM_QUEUES));
    assert_eq!(host.mmio_read(stream_dir + 18, 2), 10); // msix_base
    assert_eq!(host.mmio_read(stream_dir + 20, 2), 6); // msix_count
    assert_eq!(host.mmio_read(stream_dir + 22, 2), 5); // doorbell_page = svc_id + 1
    assert_eq!(host.mmio_read(stream_dir + 24, 8), GH_BUS_BAR4_STREAM_OFFSET);
    assert_eq!(host.mmio_read(stream_dir + 32, 8), GH_BUS_BAR4_STREAM_SIZE);

    let fs_dir = u64::from(svc_dir_offset(GH_BUS_SVC_FS).unwrap());
    assert_eq!(host.mmio_read(fs_dir + 8, 4), 0);
    assert_eq!(host.mmio_read(fs_dir + 12, 4), u64::from(GH_BUS_SVC_STATE_OFFLINE));

    // SVC_CMD state transitions
    host.mmio_write(u64::from(GH_BUS_REG_SVC_SELECT), u64::from(GH_BUS_SVC_STREAM), 4);
    host.mmio_write(u64::from(GH_BUS_REG_SVC_CMD), u64::from(GH_BUS_SVC_CMD_ENABLE_SVC), 4);
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_SVC_STATUS), 4), u64::from(GH_BUS_SVC_STATUS_OK));
    assert_eq!(host.mmio_read(stream_dir + 12, 4), u64::from(GH_BUS_SVC_STATE_ACTIVE));

    host.mmio_write(u64::from(GH_BUS_REG_SVC_ARG0_LO), u64::from(GH_STREAM_NUM_QUEUES - 1), 8);
    host.mmio_write(u64::from(GH_BUS_REG_SVC_CMD), u64::from(GH_BUS_SVC_CMD_BIND_RING), 4);
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_SVC_STATUS), 4), u64::from(GH_BUS_SVC_STATUS_OK));

    host.mmio_write(u64::from(GH_BUS_REG_SVC_ARG0_LO), u64::from(GH_STREAM_NUM_QUEUES), 8);
    host.mmio_write(u64::from(GH_BUS_REG_SVC_CMD), u64::from(GH_BUS_SVC_CMD_BIND_RING), 4);
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_SVC_STATUS), 4), u64::from(GH_BUS_SVC_STATUS_EINVAL));

    let epoch_before = host.mmio_read(stream_dir + 48, 4);
    host.mmio_write(u64::from(GH_BUS_REG_SVC_CMD), u64::from(GH_BUS_SVC_CMD_RESET_SVC), 4);
    assert_eq!(host.mmio_read(stream_dir + 48, 4), epoch_before + 1);
    assert_eq!(host.mmio_read(stream_dir + 12, 4), u64::from(GH_BUS_SVC_STATE_READY));

    host.mmio_write(u64::from(GH_BUS_REG_SVC_CMD), u64::from(GH_BUS_SVC_CMD_DISABLE_SVC), 4);
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_SVC_STATUS), 4), u64::from(GH_BUS_SVC_STATUS_OK));

    host.mmio_write(u64::from(GH_BUS_REG_SVC_CMD), 99, 4);
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_SVC_STATUS), 4), u64::from(GH_BUS_SVC_STATUS_ENOSYS));

    host.mmio_write(u64::from(GH_BUS_REG_SVC_SELECT), u64::from(GH_BUS_SVC_FS), 4);
    host.mmio_write(u64::from(GH_BUS_REG_SVC_CMD), u64::from(GH_BUS_SVC_CMD_ENABLE_SVC), 4);
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_SVC_STATUS), 4), u64::from(GH_BUS_SVC_STATUS_ENOENT));

    // Verify slices & admin page clock seqlock update on vm_state_change(true)
    assert_eq!(host.slices().len(), 4);
    assert_eq!(host.doorbells().len(), GH_STREAM_NUM_QUEUES as usize);
    let admin_slice = host.slices().iter().find(|s| s.service_id == GH_BUS_SVC_ADMIN).expect("admin slice");
    let admin_map = MappedView::map_fd(admin_slice.fd, admin_slice.size as usize);
    let admin_page = admin_map.admin_page();
    assert_eq!(admin_page.magic.load(Ordering::Acquire), GH_BUS_ADMIN_MAGIC);
    assert_eq!(admin_page.active_features.load(Ordering::Acquire), offered);

    host.vm_state_change(false);
    assert_ne!(host.mmio_read(u64::from(GH_BUS_REG_DEVICE_STATUS), 4) & u64::from(GH_BUS_STATUS_PAUSED), 0);
    assert_eq!(admin_page.host_state.load(Ordering::Acquire), GH_BUS_HOST_PAUSED);

    clock.store(0xfeed_face_cafe_babe, Ordering::Relaxed);
    host.vm_state_change(true);
    assert_eq!(host.mmio_read(u64::from(GH_BUS_REG_DEVICE_STATUS), 4) & u64::from(GH_BUS_STATUS_PAUSED), 0);
    assert_eq!(admin_page.host_state.load(Ordering::Acquire), GH_BUS_HOST_READY);
    let sample = admin_page.read_clock(8).expect("clock sample after resume");
    assert_eq!(sample.vtimer_offset, 0xfeed_face_cafe_babe);
    assert!(sample.host_counter > 0);
    assert!(sample.counter_frequency > 0);
    assert_eq!(msix.count(u32::from(GH_BUS_MSIX_ADMIN)), 1);
}

#[test]
fn c_ffi_lifecycle_error_reporting_and_header_abi_parity() {
    // 1. Error reporting with null config & nonexistent run_dir
    let mut err_buf = [0 as c_char; 256];
    let null_host =
        unsafe { guesthouse_bus_host_create(std::ptr::null(), err_buf.as_mut_ptr(), err_buf.len()) };
    assert!(null_host.is_null());
    let err_msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }.to_str().unwrap();
    assert!(err_msg.contains("null"), "unexpected error msg: {err_msg}");

    let bad_dir = CString::new("/nonexistent/guesthouse_bus_host_dir_12345").unwrap();
    let bad_cfg = GuesthouseBusHostConfig {
        run_dir: bad_dir.as_ptr(),
        service_mask: GH_BUS_HOST_SVC_INPUT,
        _reserved: 0,
        raise_msix: None,
        clock_offset: None,
        opaque: std::ptr::null_mut(),
        fs: std::ptr::null(),
        net: std::ptr::null(),
        audio: std::ptr::null(),
    };
    let bad_host = unsafe { guesthouse_bus_host_create(&bad_cfg, err_buf.as_mut_ptr(), err_buf.len()) };
    assert!(bad_host.is_null());
    let err_msg2 = unsafe { CStr::from_ptr(err_buf.as_ptr()) }.to_str().unwrap();
    assert!(!err_msg2.is_empty());

    // 2. Full C FFI create -> list -> mmio -> doorbell -> vm_state_change -> reset -> destroy
    struct FfiCtx {
        admin_irqs: AtomicU64,
        offset: AtomicU64,
    }
    unsafe extern "C" fn c_raise_msix(opaque: *mut c_void, vector: u32) {
        let ctx = unsafe { &*opaque.cast::<FfiCtx>() };
        if vector == u32::from(GH_BUS_MSIX_ADMIN) {
            ctx.admin_irqs.fetch_add(1, Ordering::Relaxed);
        }
    }
    unsafe extern "C" fn c_clock_offset(opaque: *mut c_void) -> u64 {
        let ctx = unsafe { &*opaque.cast::<FfiCtx>() };
        ctx.offset.load(Ordering::Relaxed)
    }

    let dir = TempRunDir::new("ffi");
    let c_dir = CString::new(dir.path().as_os_str().as_bytes()).unwrap();
    let ctx = FfiCtx { admin_irqs: AtomicU64::new(0), offset: AtomicU64::new(0x1234_5678_9abc_def0) };
    let cfg = GuesthouseBusHostConfig {
        run_dir: c_dir.as_ptr(),
        service_mask: GH_BUS_HOST_SVC_INPUT | GH_BUS_HOST_SVC_STREAM,
        _reserved: 0,
        raise_msix: Some(c_raise_msix),
        clock_offset: Some(c_clock_offset),
        opaque: (&ctx as *const FfiCtx).cast_mut().cast(),
        fs: std::ptr::null(),
        net: std::ptr::null(),
        audio: std::ptr::null(),
    };
    let host = unsafe { guesthouse_bus_host_create(&cfg, err_buf.as_mut_ptr(), err_buf.len()) };
    assert!(!host.is_null(), "create failed: {:?}", unsafe { CStr::from_ptr(err_buf.as_ptr()) });

    let total_slices = unsafe { guesthouse_bus_host_list_slices(host, std::ptr::null_mut(), 0) };
    assert_eq!(total_slices, 4);
    let mut slices =
        [GuesthouseBusSliceInfo { fd: -1, bar4_offset: 0, size: 0, service_id: 0, slice_id: 0 }; 8];
    let written_slices = unsafe { guesthouse_bus_host_list_slices(host, slices.as_mut_ptr(), slices.len()) };
    assert_eq!(written_slices, 4);

    let total_dbs = unsafe { guesthouse_bus_host_list_doorbells(host, std::ptr::null_mut(), 0) };
    assert_eq!(total_dbs, GH_STREAM_NUM_QUEUES as usize);
    let mut dbs = [GuesthouseBusDoorbellInfo { fd: -1, service_id: 0, queue_id: 0, bar0_offset: 0 }; 16];
    let written_dbs = unsafe { guesthouse_bus_host_list_doorbells(host, dbs.as_mut_ptr(), dbs.len()) };
    assert_eq!(written_dbs, GH_STREAM_NUM_QUEUES as usize);

    assert_eq!(
        unsafe { guesthouse_bus_host_mmio_read(host, u64::from(GH_BUS_REG_MAGIC), 4) },
        u64::from(GH_BUS_MAGIC)
    );
    assert_eq!(
        unsafe { guesthouse_bus_host_mmio_read(host, u64::from(GH_BUS_REG_VTIMER_OFFSET), 8) },
        0x1234_5678_9abc_def0
    );
    unsafe {
        guesthouse_bus_host_mmio_write(
            host,
            u64::from(GH_BUS_REG_DEVICE_STATUS),
            u64::from(GH_BUS_STATUS_GUEST_OK),
            4,
        );
        guesthouse_bus_host_doorbell_kick(host, GH_BUS_SVC_STREAM, 0, 0);
        guesthouse_bus_host_vm_state_change(host, true);
        guesthouse_bus_host_reset(host);
        guesthouse_bus_host_destroy(host);
        // Null safety check
        guesthouse_bus_host_destroy(std::ptr::null_mut());
        guesthouse_bus_host_reset(std::ptr::null_mut());
        guesthouse_bus_host_vm_state_change(std::ptr::null_mut(), true);
        guesthouse_bus_host_doorbell_kick(std::ptr::null_mut(), 0, 0, 0);
        assert_eq!(guesthouse_bus_host_mmio_read(std::ptr::null_mut(), 0, 4), 0);
        assert!(!guesthouse_bus_host_audio_mixer(
            std::ptr::null_mut(),
            false,
            0,
            false,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ));
    }
    assert_eq!(ctx.admin_irqs.load(Ordering::Relaxed), 1);

    // 3. Verify C header guesthouse_bus_host.h compiles with -std=c11 -Wall -Wextra -Wpedantic -Werror
    //    and matches Rust FFI struct layouts byte-for-byte.
    let inc = std::env::var("CARGO_MANIFEST_DIR")
        .ok()
        .map(|d| PathBuf::from(d).join("include"))
        .filter(|p| p.join("guesthouse_bus_host.h").is_file())
        .unwrap_or_else(|| {
            Path::new(file!())
                .ancestors()
                .map(|p| p.join("include"))
                .find(|p| p.join("guesthouse_bus_host.h").is_file())
                .unwrap_or_else(|| PathBuf::from("include"))
        });
    assert!(
        inc.join("guesthouse_bus_host.h").is_file(),
        "missing guesthouse_bus_host.h in {}",
        inc.display()
    );

    let tag = format!("guesthouse_bus_host_abi_{}", std::process::id());
    let src = std::env::temp_dir().join(format!("{tag}.c"));
    let bin = std::env::temp_dir().join(format!("{tag}.bin"));
    let c_code = r#"
#include <stdalign.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include "guesthouse_bus_host.h"

int main(void) {
    printf("svc=%u:%u:%u:%u:%u:%u\n",
           GH_BUS_HOST_SVC_INPUT, GH_BUS_HOST_SVC_FS,
           GH_BUS_HOST_SVC_STREAM, GH_BUS_HOST_SVC_NET,
           GH_BUS_HOST_SVC_AUDIO, GH_BUS_HOST_SVC_MEMCTRL);
    printf("fs_cfg=%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(GuesthouseBusFsConfig), alignof(GuesthouseBusFsConfig),
           offsetof(GuesthouseBusFsConfig, share_path),
           offsetof(GuesthouseBusFsConfig, fsd_bin),
           offsetof(GuesthouseBusFsConfig, tag),
           offsetof(GuesthouseBusFsConfig, cache_ms),
           offsetof(GuesthouseBusFsConfig, writable),
           offsetof(GuesthouseBusFsConfig, project),
           offsetof(GuesthouseBusFsConfig, noflush),
           offsetof(GuesthouseBusFsConfig, quarantine));
    printf("net_hfwd=%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(GuesthouseBusNetHostFwd), alignof(GuesthouseBusNetHostFwd),
           offsetof(GuesthouseBusNetHostFwd, host_port),
           offsetof(GuesthouseBusNetHostFwd, guest_port),
           offsetof(GuesthouseBusNetHostFwd, udp),
           offsetof(GuesthouseBusNetHostFwd, _pad));
    printf("net_gfwd=%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(GuesthouseBusNetGuestFwd), alignof(GuesthouseBusNetGuestFwd),
           offsetof(GuesthouseBusNetGuestFwd, guest_ipv4),
           offsetof(GuesthouseBusNetGuestFwd, guest_port),
           offsetof(GuesthouseBusNetGuestFwd, _pad),
           offsetof(GuesthouseBusNetGuestFwd, unix_path));
    printf("net_cfg=%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(GuesthouseBusNetConfig), alignof(GuesthouseBusNetConfig),
           offsetof(GuesthouseBusNetConfig, mac),
           offsetof(GuesthouseBusNetConfig, num_queues),
           offsetof(GuesthouseBusNetConfig, mtu),
           offsetof(GuesthouseBusNetConfig, host_loopback),
           offsetof(GuesthouseBusNetConfig, _pad),
           offsetof(GuesthouseBusNetConfig, host_fwds),
           offsetof(GuesthouseBusNetConfig, host_fwd_count),
           offsetof(GuesthouseBusNetConfig, guest_fwds),
           offsetof(GuesthouseBusNetConfig, guest_fwd_count));
    printf("audio_cfg=%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(GuesthouseBusAudioConfig), alignof(GuesthouseBusAudioConfig),
           offsetof(GuesthouseBusAudioConfig, sample_rate),
           offsetof(GuesthouseBusAudioConfig, channels),
           offsetof(GuesthouseBusAudioConfig, initial_volume),
           offsetof(GuesthouseBusAudioConfig, initial_muted),
           offsetof(GuesthouseBusAudioConfig, enable_capture),
           offsetof(GuesthouseBusAudioConfig, _pad));
    printf("cfg=%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(GuesthouseBusHostConfig), alignof(GuesthouseBusHostConfig),
           offsetof(GuesthouseBusHostConfig, run_dir),
           offsetof(GuesthouseBusHostConfig, service_mask),
           offsetof(GuesthouseBusHostConfig, _reserved),
           offsetof(GuesthouseBusHostConfig, raise_msix),
           offsetof(GuesthouseBusHostConfig, clock_offset),
           offsetof(GuesthouseBusHostConfig, opaque),
           offsetof(GuesthouseBusHostConfig, fs),
           offsetof(GuesthouseBusHostConfig, net),
           offsetof(GuesthouseBusHostConfig, audio));
    printf("slice=%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(GuesthouseBusSliceInfo), alignof(GuesthouseBusSliceInfo),
           offsetof(GuesthouseBusSliceInfo, fd),
           offsetof(GuesthouseBusSliceInfo, bar4_offset),
           offsetof(GuesthouseBusSliceInfo, size),
           offsetof(GuesthouseBusSliceInfo, service_id),
           offsetof(GuesthouseBusSliceInfo, slice_id));
    printf("db=%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(GuesthouseBusDoorbellInfo), alignof(GuesthouseBusDoorbellInfo),
           offsetof(GuesthouseBusDoorbellInfo, fd),
           offsetof(GuesthouseBusDoorbellInfo, service_id),
           offsetof(GuesthouseBusDoorbellInfo, queue_id),
           offsetof(GuesthouseBusDoorbellInfo, bar0_offset));
    return 0;
}
"#;
    std::fs::write(&src, c_code).expect("write C probe");
    let cc = Command::new(if cfg!(target_os = "macos") { "/usr/bin/clang" } else { "cc" })
        .args(["-std=c11", "-Wall", "-Wextra", "-Wpedantic", "-Werror", "-I"])
        .arg(&inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("run clang");
    assert!(cc.status.success(), "clang failed:\n{}", String::from_utf8_lossy(&cc.stderr));
    let out = Command::new(&bin).output().expect("run C probe");
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&bin);
    assert!(out.status.success());

    let actual = String::from_utf8(out.stdout).unwrap();
    let expected = format!(
        concat!(
            "svc={}:{}:{}:{}:{}:{}\n",
            "fs_cfg={}:{}:{}:{}:{}:{}:{}:{}:{}:{}\n",
            "net_hfwd={}:{}:{}:{}:{}:{}\n",
            "net_gfwd={}:{}:{}:{}:{}:{}\n",
            "net_cfg={}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}\n",
            "audio_cfg={}:{}:{}:{}:{}:{}:{}:{}\n",
            "cfg={}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}\n",
            "slice={}:{}:{}:{}:{}:{}:{}\n",
            "db={}:{}:{}:{}:{}:{}\n",
        ),
        GH_BUS_HOST_SVC_INPUT,
        GH_BUS_HOST_SVC_FS,
        GH_BUS_HOST_SVC_STREAM,
        GH_BUS_HOST_SVC_NET,
        GH_BUS_HOST_SVC_AUDIO,
        GH_BUS_HOST_SVC_MEMCTRL,
        size_of::<GuesthouseBusFsConfig>(),
        align_of::<GuesthouseBusFsConfig>(),
        offset_of!(GuesthouseBusFsConfig, share_path),
        offset_of!(GuesthouseBusFsConfig, fsd_bin),
        offset_of!(GuesthouseBusFsConfig, tag),
        offset_of!(GuesthouseBusFsConfig, cache_ms),
        offset_of!(GuesthouseBusFsConfig, writable),
        offset_of!(GuesthouseBusFsConfig, project),
        offset_of!(GuesthouseBusFsConfig, noflush),
        offset_of!(GuesthouseBusFsConfig, quarantine),
        size_of::<GuesthouseBusNetHostFwd>(),
        align_of::<GuesthouseBusNetHostFwd>(),
        offset_of!(GuesthouseBusNetHostFwd, host_port),
        offset_of!(GuesthouseBusNetHostFwd, guest_port),
        offset_of!(GuesthouseBusNetHostFwd, udp),
        offset_of!(GuesthouseBusNetHostFwd, _pad),
        size_of::<GuesthouseBusNetGuestFwd>(),
        align_of::<GuesthouseBusNetGuestFwd>(),
        offset_of!(GuesthouseBusNetGuestFwd, guest_ipv4),
        offset_of!(GuesthouseBusNetGuestFwd, guest_port),
        offset_of!(GuesthouseBusNetGuestFwd, _pad),
        offset_of!(GuesthouseBusNetGuestFwd, unix_path),
        size_of::<GuesthouseBusNetConfig>(),
        align_of::<GuesthouseBusNetConfig>(),
        offset_of!(GuesthouseBusNetConfig, mac),
        offset_of!(GuesthouseBusNetConfig, num_queues),
        offset_of!(GuesthouseBusNetConfig, mtu),
        offset_of!(GuesthouseBusNetConfig, host_loopback),
        offset_of!(GuesthouseBusNetConfig, _pad),
        offset_of!(GuesthouseBusNetConfig, host_fwds),
        offset_of!(GuesthouseBusNetConfig, host_fwd_count),
        offset_of!(GuesthouseBusNetConfig, guest_fwds),
        offset_of!(GuesthouseBusNetConfig, guest_fwd_count),
        size_of::<GuesthouseBusAudioConfig>(),
        align_of::<GuesthouseBusAudioConfig>(),
        offset_of!(GuesthouseBusAudioConfig, sample_rate),
        offset_of!(GuesthouseBusAudioConfig, channels),
        offset_of!(GuesthouseBusAudioConfig, initial_volume),
        offset_of!(GuesthouseBusAudioConfig, initial_muted),
        offset_of!(GuesthouseBusAudioConfig, enable_capture),
        offset_of!(GuesthouseBusAudioConfig, _pad),
        size_of::<GuesthouseBusHostConfig>(),
        align_of::<GuesthouseBusHostConfig>(),
        offset_of!(GuesthouseBusHostConfig, run_dir),
        offset_of!(GuesthouseBusHostConfig, service_mask),
        offset_of!(GuesthouseBusHostConfig, _reserved),
        offset_of!(GuesthouseBusHostConfig, raise_msix),
        offset_of!(GuesthouseBusHostConfig, clock_offset),
        offset_of!(GuesthouseBusHostConfig, opaque),
        offset_of!(GuesthouseBusHostConfig, fs),
        offset_of!(GuesthouseBusHostConfig, net),
        offset_of!(GuesthouseBusHostConfig, audio),
        size_of::<GuesthouseBusSliceInfo>(),
        align_of::<GuesthouseBusSliceInfo>(),
        offset_of!(GuesthouseBusSliceInfo, fd),
        offset_of!(GuesthouseBusSliceInfo, bar4_offset),
        offset_of!(GuesthouseBusSliceInfo, size),
        offset_of!(GuesthouseBusSliceInfo, service_id),
        offset_of!(GuesthouseBusSliceInfo, slice_id),
        size_of::<GuesthouseBusDoorbellInfo>(),
        align_of::<GuesthouseBusDoorbellInfo>(),
        offset_of!(GuesthouseBusDoorbellInfo, fd),
        offset_of!(GuesthouseBusDoorbellInfo, service_id),
        offset_of!(GuesthouseBusDoorbellInfo, queue_id),
        offset_of!(GuesthouseBusDoorbellInfo, bar0_offset),
    );
    assert_eq!(actual, expected, "guesthouse_bus_host.h and Rust FFI ABI diverged");
}
