// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! BAR 0 Page 0 register file, 16 x 64 B Service Directory, and `GhAdminPage`
//! lifecycle / clock-seqlock state machine.

use crate::HostCallbacks;
use crate::shm::ShmRegion;
use guesthouse_bus_proto::{
    ClockSnapshot, GH_AUDIO_NUM_QUEUES, GH_BUS_ADMIN_MAGIC, GH_BUS_ADMIN_PAGE_SIZE, GH_BUS_BAR4_ADMIN_OFFSET,
    GH_BUS_BAR4_ADMIN_SIZE, GH_BUS_BAR4_AUDIO_OFFSET, GH_BUS_BAR4_AUDIO_SIZE, GH_BUS_BAR4_DEFAULT_SIZE,
    GH_BUS_BAR4_FS_OFFSET, GH_BUS_BAR4_FS_SIZE, GH_BUS_BAR4_INPUT_OFFSET, GH_BUS_BAR4_INPUT_SIZE,
    GH_BUS_BAR4_NET_OFFSET, GH_BUS_BAR4_NET_SIZE, GH_BUS_BAR4_STREAM_OFFSET, GH_BUS_BAR4_STREAM_SIZE,
    GH_BUS_DOORBELL_STRIDE, GH_BUS_F_CLOCK_SYNC, GH_BUS_F_DIRECT_DOORBELL_PAGES, GH_BUS_F_IRQ_COALESCE,
    GH_BUS_F_MSIX, GH_BUS_F_SHM_BAR4, GH_BUS_F_SVC_ADMIN, GH_BUS_F_SVC_AUDIO, GH_BUS_F_SVC_FS,
    GH_BUS_F_SVC_INPUT, GH_BUS_F_SVC_NET, GH_BUS_F_SVC_STREAM, GH_BUS_FB_MODE_NONE, GH_BUS_HOST_GONE,
    GH_BUS_HOST_PAUSED, GH_BUS_HOST_READY, GH_BUS_MAGIC, GH_BUS_MAX_SERVICES, GH_BUS_MSIX_ADMIN,
    GH_BUS_MSIX_AUDIO_BASE, GH_BUS_MSIX_AUDIO_COUNT, GH_BUS_MSIX_FS_BASE, GH_BUS_MSIX_FS_COUNT,
    GH_BUS_MSIX_INPUT_BASE, GH_BUS_MSIX_INPUT_COUNT, GH_BUS_MSIX_NET_BASE, GH_BUS_MSIX_NET_COUNT,
    GH_BUS_MSIX_STREAM_BASE, GH_BUS_MSIX_STREAM_COUNT, GH_BUS_PROTO_VER, GH_BUS_REG_ACK_FEATURES_HI,
    GH_BUS_REG_ACK_FEATURES_LO, GH_BUS_REG_ADMIN_RING_GPA_HI, GH_BUS_REG_ADMIN_RING_GPA_LO,
    GH_BUS_REG_DEVICE_STATUS, GH_BUS_REG_DISCARD_LEN_HI, GH_BUS_REG_DISCARD_LEN_LO,
    GH_BUS_REG_DISCARD_OFF_HI, GH_BUS_REG_DISCARD_OFF_LO, GH_BUS_REG_FB_BASE, GH_BUS_REG_FB_END,
    GH_BUS_REG_FB_MODE_SIZE, GH_BUS_REG_FEATURES_HI, GH_BUS_REG_FEATURES_LO, GH_BUS_REG_HOSTMEM_SIZE_HI,
    GH_BUS_REG_HOSTMEM_SIZE_LO, GH_BUS_REG_MAGIC, GH_BUS_REG_NUM_SERVICES, GH_BUS_REG_PROTO_VER,
    GH_BUS_REG_SHM_BAR4_SIZE_HI, GH_BUS_REG_SHM_BAR4_SIZE_LO, GH_BUS_REG_SVC_ARG0_HI, GH_BUS_REG_SVC_ARG0_LO,
    GH_BUS_REG_SVC_ARG1_HI, GH_BUS_REG_SVC_ARG1_LO, GH_BUS_REG_SVC_CMD, GH_BUS_REG_SVC_DIR_BASE,
    GH_BUS_REG_SVC_DIR_END, GH_BUS_REG_SVC_DIR_STRIDE, GH_BUS_REG_SVC_SELECT, GH_BUS_REG_SVC_STATUS,
    GH_BUS_REG_VTIMER_OFFSET_HI, GH_BUS_REG_VTIMER_OFFSET_LO, GH_BUS_STATUS_GUEST_OK,
    GH_BUS_STATUS_HOST_GONE, GH_BUS_STATUS_HOST_READY, GH_BUS_STATUS_PAUSED, GH_BUS_STATUS_RESET_REQ,
    GH_BUS_SVC_ADMIN, GH_BUS_SVC_AUDIO, GH_BUS_SVC_CMD_BIND_RING, GH_BUS_SVC_CMD_DISABLE_SVC,
    GH_BUS_SVC_CMD_ENABLE_SVC, GH_BUS_SVC_CMD_NONE, GH_BUS_SVC_CMD_RESET_SVC, GH_BUS_SVC_COUNT_V1,
    GH_BUS_SVC_F_BAR4_SHM, GH_BUS_SVC_F_ENABLED, GH_BUS_SVC_F_ISOLATED_FD, GH_BUS_SVC_F_RESTARTABLE,
    GH_BUS_SVC_FS, GH_BUS_SVC_INPUT, GH_BUS_SVC_NET, GH_BUS_SVC_STATE_ACTIVE, GH_BUS_SVC_STATE_OFFLINE,
    GH_BUS_SVC_STATE_READY, GH_BUS_SVC_STATUS_EINVAL, GH_BUS_SVC_STATUS_ENOENT, GH_BUS_SVC_STATUS_ENOSYS,
    GH_BUS_SVC_STATUS_OK, GH_BUS_SVC_STREAM, GH_FS_NUM_QUEUES, GH_FS_RING_CAPACITY, GH_INPUT_SLICE_CAPACITY,
    GH_NET_MAX_DOORBELL_QUEUES, GH_NET_RING_ENTRIES, GH_STREAM_NUM_QUEUES, GhSvcDesc,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

/// Post-lock action requested by an MMIO write so reset hooks and interrupts
/// never execute while holding the `MmioState` mutex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmioWriteAction {
    None,
    ResetDevice,
    ResetService(u32),
}

/// Service enablement summary passed to [`MmioState::new`].
#[derive(Clone, Copy, Debug, Default)]
pub struct MmioServices {
    pub input: bool,
    pub fs: bool,
    pub stream: bool,
    pub net: bool,
    pub audio: bool,
}

/// Mutable BAR 0 Page 0 register & Service Directory state.
pub struct MmioState {
    device_status: u32,
    offered_features: u64,
    acked_features: u64,
    admin_ring_gpa: u64,
    vtimer_offset_latched: u64,
    discard_off: u64,
    svc_select: u32,
    svc_arg0: u64,
    svc_arg1: u64,
    svc_status: u32,
    host_epoch: u32,
    clock_seq: u32,
    counter_frequency: u64,
    services: [GhSvcDesc; GH_BUS_MAX_SERVICES as usize],
    admin_shm: Arc<ShmRegion>,
    callbacks: Arc<HostCallbacks>,
}

impl MmioState {
    pub fn new(svc: MmioServices, admin_shm: Arc<ShmRegion>, callbacks: Arc<HostCallbacks>) -> Self {
        let mut offered_features = GH_BUS_F_MSIX
            | GH_BUS_F_SHM_BAR4
            | GH_BUS_F_DIRECT_DOORBELL_PAGES
            | GH_BUS_F_IRQ_COALESCE
            | GH_BUS_F_CLOCK_SYNC
            | GH_BUS_F_SVC_ADMIN;

        if svc.input {
            offered_features |= GH_BUS_F_SVC_INPUT;
        }
        if svc.fs {
            offered_features |= GH_BUS_F_SVC_FS;
        }
        if svc.stream {
            offered_features |= GH_BUS_F_SVC_STREAM;
        }
        if svc.net {
            offered_features |= GH_BUS_F_SVC_NET;
        }
        if svc.audio {
            offered_features |= GH_BUS_F_SVC_AUDIO;
        }

        let mut services = [GhSvcDesc::default(); GH_BUS_MAX_SERVICES as usize];
        for (i, desc) in services.iter_mut().enumerate() {
            desc.service_id = i as u32;
            desc.state = GH_BUS_SVC_STATE_OFFLINE;
            desc.doorbell_page = (i as u16) + 1;
            desc.doorbell_stride = GH_BUS_DOORBELL_STRIDE;
        }

        // Service 0: Admin (always enabled)
        services[GH_BUS_SVC_ADMIN as usize] = GhSvcDesc {
            service_id: GH_BUS_SVC_ADMIN,
            version: GH_BUS_PROTO_VER,
            flags: GH_BUS_SVC_F_ENABLED | GH_BUS_SVC_F_BAR4_SHM,
            state: GH_BUS_SVC_STATE_READY,
            num_queues: 1,
            msix_base: GH_BUS_MSIX_ADMIN,
            msix_count: 1,
            doorbell_page: (GH_BUS_SVC_ADMIN as u16) + 1,
            shm_offset: GH_BUS_BAR4_ADMIN_OFFSET,
            shm_size: GH_BUS_BAR4_ADMIN_SIZE,
            features: GH_BUS_F_CLOCK_SYNC,
            epoch: 1,
            doorbell_stride: GH_BUS_DOORBELL_STRIDE,
            max_ring_entries: 0,
            reserved: 0,
        };

        // Service 2: Input
        if svc.input {
            services[GH_BUS_SVC_INPUT as usize] = GhSvcDesc {
                service_id: GH_BUS_SVC_INPUT,
                version: GH_BUS_PROTO_VER,
                flags: GH_BUS_SVC_F_ENABLED | GH_BUS_SVC_F_BAR4_SHM | GH_BUS_SVC_F_RESTARTABLE,
                state: GH_BUS_SVC_STATE_READY,
                num_queues: 1,
                msix_base: GH_BUS_MSIX_INPUT_BASE,
                msix_count: GH_BUS_MSIX_INPUT_COUNT,
                doorbell_page: (GH_BUS_SVC_INPUT as u16) + 1,
                shm_offset: GH_BUS_BAR4_INPUT_OFFSET,
                shm_size: GH_BUS_BAR4_INPUT_SIZE,
                features: 0,
                epoch: 1,
                doorbell_stride: GH_BUS_DOORBELL_STRIDE,
                max_ring_entries: GH_INPUT_SLICE_CAPACITY,
                reserved: 0,
            };
        }

        // Service 3: FS (isolated Seatbelt guesthouse-fsd SHM + trailing control/rings)
        if svc.fs {
            services[GH_BUS_SVC_FS as usize] = GhSvcDesc {
                service_id: GH_BUS_SVC_FS,
                version: GH_BUS_PROTO_VER,
                flags: GH_BUS_SVC_F_ENABLED
                    | GH_BUS_SVC_F_BAR4_SHM
                    | GH_BUS_SVC_F_ISOLATED_FD
                    | GH_BUS_SVC_F_RESTARTABLE,
                state: GH_BUS_SVC_STATE_READY,
                num_queues: GH_FS_NUM_QUEUES as u16,
                msix_base: GH_BUS_MSIX_FS_BASE,
                msix_count: GH_BUS_MSIX_FS_COUNT,
                doorbell_page: (GH_BUS_SVC_FS as u16) + 1,
                shm_offset: GH_BUS_BAR4_FS_OFFSET,
                shm_size: GH_BUS_BAR4_FS_SIZE,
                features: 0,
                epoch: 1,
                doorbell_stride: GH_BUS_DOORBELL_STRIDE,
                max_ring_entries: GH_FS_RING_CAPACITY,
                reserved: 0,
            };
        }

        // Service 4: Stream (shared stream_shm_fd + isolated vdec_shm_fd)
        if svc.stream {
            services[GH_BUS_SVC_STREAM as usize] = GhSvcDesc {
                service_id: GH_BUS_SVC_STREAM,
                version: GH_BUS_PROTO_VER,
                flags: GH_BUS_SVC_F_ENABLED
                    | GH_BUS_SVC_F_BAR4_SHM
                    | GH_BUS_SVC_F_ISOLATED_FD
                    | GH_BUS_SVC_F_RESTARTABLE,
                state: GH_BUS_SVC_STATE_READY,
                num_queues: GH_STREAM_NUM_QUEUES as u16,
                msix_base: GH_BUS_MSIX_STREAM_BASE,
                msix_count: GH_BUS_MSIX_STREAM_COUNT,
                doorbell_page: (GH_BUS_SVC_STREAM as u16) + 1,
                shm_offset: GH_BUS_BAR4_STREAM_OFFSET,
                shm_size: GH_BUS_BAR4_STREAM_SIZE,
                features: 0,
                epoch: 1,
                doorbell_stride: GH_BUS_DOORBELL_STRIDE,
                max_ring_entries: 0,
                reserved: 0,
            };
        }

        // Service 5: Net (smoltcp MQ TX/RX)
        if svc.net {
            services[GH_BUS_SVC_NET as usize] = GhSvcDesc {
                service_id: GH_BUS_SVC_NET,
                version: GH_BUS_PROTO_VER,
                flags: GH_BUS_SVC_F_ENABLED | GH_BUS_SVC_F_BAR4_SHM | GH_BUS_SVC_F_RESTARTABLE,
                state: GH_BUS_SVC_STATE_READY,
                num_queues: GH_NET_MAX_DOORBELL_QUEUES as u16,
                msix_base: GH_BUS_MSIX_NET_BASE,
                msix_count: GH_BUS_MSIX_NET_COUNT,
                doorbell_page: (GH_BUS_SVC_NET as u16) + 1,
                shm_offset: GH_BUS_BAR4_NET_OFFSET,
                shm_size: GH_BUS_BAR4_NET_SIZE,
                features: 0,
                epoch: 1,
                doorbell_stride: GH_BUS_DOORBELL_STRIDE,
                max_ring_entries: u32::from(GH_NET_RING_ENTRIES),
                reserved: 0,
            };
        }

        // Service 6: Audio (CoreAudio PCM playback + capture)
        if svc.audio {
            services[GH_BUS_SVC_AUDIO as usize] = GhSvcDesc {
                service_id: GH_BUS_SVC_AUDIO,
                version: GH_BUS_PROTO_VER,
                flags: GH_BUS_SVC_F_ENABLED | GH_BUS_SVC_F_BAR4_SHM | GH_BUS_SVC_F_RESTARTABLE,
                state: GH_BUS_SVC_STATE_READY,
                num_queues: GH_AUDIO_NUM_QUEUES as u16,
                msix_base: GH_BUS_MSIX_AUDIO_BASE,
                msix_count: GH_BUS_MSIX_AUDIO_COUNT,
                doorbell_page: (GH_BUS_SVC_AUDIO as u16) + 1,
                shm_offset: GH_BUS_BAR4_AUDIO_OFFSET,
                shm_size: GH_BUS_BAR4_AUDIO_SIZE,
                features: 0,
                epoch: 1,
                doorbell_stride: GH_BUS_DOORBELL_STRIDE,
                max_ring_entries: 0,
                reserved: 0,
            };
        }

        let counter_frequency = host_counter_frequency();
        admin_shm.zero_range(0, GH_BUS_ADMIN_PAGE_SIZE as usize);

        let mut state = Self {
            device_status: GH_BUS_STATUS_HOST_READY,
            offered_features,
            acked_features: 0,
            admin_ring_gpa: 0,
            vtimer_offset_latched: 0,
            discard_off: 0,
            svc_select: 0,
            svc_arg0: 0,
            svc_arg1: 0,
            svc_status: GH_BUS_SVC_STATUS_OK,
            host_epoch: 1,
            clock_seq: 0,
            counter_frequency,
            services,
            admin_shm,
            callbacks,
        };
        state.init_admin_page();
        state
    }

    fn init_admin_page(&mut self) {
        {
            let admin = self.admin_shm.admin_page();
            admin.version.store(GH_BUS_PROTO_VER, Ordering::Relaxed);
            admin.host_epoch.store(self.host_epoch, Ordering::Relaxed);
            admin.host_state.store(GH_BUS_HOST_READY, Ordering::Relaxed);
            admin.active_features.store(self.acked_features, Ordering::Relaxed);
            admin.num_services.store(GH_BUS_SVC_COUNT_V1, Ordering::Relaxed);
            admin.reserved0.store(0, Ordering::Relaxed);
            for (i, desc) in self.services.iter().enumerate() {
                admin.service_epochs[i].store(desc.epoch, Ordering::Relaxed);
                admin.service_states[i].store(desc.state, Ordering::Relaxed);
            }
        }
        self.write_clock_sample();
        self.admin_shm.admin_page().magic.store(GH_BUS_ADMIN_MAGIC, Ordering::Release);
    }

    fn write_clock_sample(&mut self) {
        let vtimer_offset = self.callbacks.clock_offset();
        self.vtimer_offset_latched = vtimer_offset;
        // SAFETY: `mach_absolute_time` is a lock-free macOS kernel counter query.
        #[cfg(target_os = "macos")]
        let host_counter = unsafe { mach_absolute_time() };
        #[cfg(target_os = "linux")]
        let host_counter = crate::shm::monotonic_ns();
        let host_wall_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let sample = ClockSnapshot {
            vtimer_offset,
            host_counter,
            counter_frequency: self.counter_frequency,
            host_wall_ns,
        };
        // Always advance using host-private `self.clock_seq` so guest writes into BAR 4
        // cannot wrap `clock_seq` to 0 or break seqlock monotonicity.
        self.admin_shm.admin_page().write_clock_with_seq(&mut self.clock_seq, sample);
    }

    /// Marks the Admin Page as `HOST_GONE` during clean host teardown.
    pub fn mark_host_gone(&mut self) {
        self.device_status = (self.device_status & !GH_BUS_STATUS_HOST_READY) | GH_BUS_STATUS_HOST_GONE;
        let admin = self.admin_shm.admin_page();
        admin.host_state.store(GH_BUS_HOST_GONE, Ordering::Release);
    }

    /// Bumps a single enabled service's epoch in both the MMIO Service Directory
    /// and the BAR 4 Admin Page so `GH_BUS_MSIX_ADMIN` triggers the guest's
    /// registered epoch callback (e.g. after a `guesthouse-fsd` crash restart).
    pub fn bump_service_epoch(&mut self, svc_id: u32) -> Option<u32> {
        let idx = usize::try_from(svc_id).ok()?;
        let desc = self.services.get_mut(idx)?;
        if (desc.flags & GH_BUS_SVC_F_ENABLED) == 0 {
            return None;
        }
        desc.epoch = desc.epoch.wrapping_add(1).max(1);
        self.admin_shm.admin_page().service_epochs[idx].store(desc.epoch, Ordering::Release);
        Some(desc.epoch)
    }

    /// Resets MMIO register state, bumps host & active service epochs, and syncs Admin Page.
    pub fn reset(&mut self) {
        let paused = self.device_status & GH_BUS_STATUS_PAUSED;
        self.device_status = GH_BUS_STATUS_HOST_READY | paused;
        self.acked_features = 0;
        self.admin_ring_gpa = 0;
        self.discard_off = 0;
        self.svc_select = 0;
        self.svc_arg0 = 0;
        self.svc_arg1 = 0;
        self.svc_status = GH_BUS_SVC_STATUS_OK;
        self.host_epoch = self.host_epoch.wrapping_add(1).max(1);

        let admin = self.admin_shm.admin_page();
        admin.host_epoch.store(self.host_epoch, Ordering::Release);
        admin.active_features.store(0, Ordering::Release);

        for (i, desc) in self.services.iter_mut().enumerate() {
            if (desc.flags & GH_BUS_SVC_F_ENABLED) != 0 {
                desc.epoch = desc.epoch.wrapping_add(1).max(1);
                desc.state = GH_BUS_SVC_STATE_READY;
                admin.service_epochs[i].store(desc.epoch, Ordering::Release);
                admin.service_states[i].store(desc.state, Ordering::Release);
            }
        }
        self.write_clock_sample();
    }

    /// Updates VM running/paused state. Returns `true` when `running == true`
    /// (caller must raise Admin MSI-X vector 0 after releasing the lock).
    pub fn vm_state_change(&mut self, running: bool) -> bool {
        let admin = self.admin_shm.admin_page();
        if running {
            self.device_status &= !GH_BUS_STATUS_PAUSED;
            admin.host_state.store(GH_BUS_HOST_READY, Ordering::Release);
            self.write_clock_sample();
            true
        } else {
            self.device_status |= GH_BUS_STATUS_PAUSED;
            admin.host_state.store(GH_BUS_HOST_PAUSED, Ordering::Release);
            false
        }
    }

    /// Reads `size` bytes (1, 2, 4, or 8) from BAR 0 Page 0 (`offset < 0x4000`).
    pub fn read(&mut self, offset: u64, size: u32) -> u64 {
        if !matches!(size, 1 | 2 | 4 | 8) {
            return 0;
        }
        let Ok(off) = u32::try_from(offset) else {
            return 0;
        };

        // Service Directory RO table (0x1000..0x13FF)
        if (GH_BUS_REG_SVC_DIR_BASE..GH_BUS_REG_SVC_DIR_END).contains(&off) {
            return self.read_svc_dir(off - GH_BUS_REG_SVC_DIR_BASE, size as usize);
        }

        // Early-FB register window (0x100..0x11F)
        if (GH_BUS_REG_FB_BASE..GH_BUS_REG_FB_END).contains(&off) {
            if off == GH_BUS_REG_FB_MODE_SIZE {
                return u64::from(GH_BUS_FB_MODE_NONE);
            }
            return 0;
        }

        // Global Control & Capability Registers (0x000..0x0FF)
        if off < 0x100 {
            if size == 8 && off.is_multiple_of(8) {
                let lo = self.read_reg32(off);
                let hi = self.read_reg32(off + 4);
                return u64::from(lo) | (u64::from(hi) << 32);
            }
            let aligned = off & !3;
            let shift = (off & 3) * 8;
            let word = self.read_reg32(aligned);
            let mask = match size {
                1 => 0xffu32,
                2 => 0xffffu32,
                _ => u32::MAX,
            };
            return u64::from((word >> shift) & mask);
        }

        0
    }

    fn read_reg32(&mut self, off: u32) -> u32 {
        match off {
            GH_BUS_REG_MAGIC => GH_BUS_MAGIC,
            GH_BUS_REG_PROTO_VER => GH_BUS_PROTO_VER,
            GH_BUS_REG_DEVICE_STATUS => self.device_status,
            GH_BUS_REG_NUM_SERVICES => GH_BUS_SVC_COUNT_V1,
            GH_BUS_REG_FEATURES_LO => self.offered_features as u32,
            GH_BUS_REG_FEATURES_HI => (self.offered_features >> 32) as u32,
            GH_BUS_REG_ACK_FEATURES_LO => self.acked_features as u32,
            GH_BUS_REG_ACK_FEATURES_HI => (self.acked_features >> 32) as u32,
            GH_BUS_REG_ADMIN_RING_GPA_LO => self.admin_ring_gpa as u32,
            GH_BUS_REG_ADMIN_RING_GPA_HI => (self.admin_ring_gpa >> 32) as u32,
            GH_BUS_REG_VTIMER_OFFSET_LO => {
                // Latch live 64-bit vtimer offset on LO read so a paired HI read never tears.
                self.vtimer_offset_latched = self.callbacks.clock_offset();
                self.vtimer_offset_latched as u32
            }
            GH_BUS_REG_VTIMER_OFFSET_HI => (self.vtimer_offset_latched >> 32) as u32,
            GH_BUS_REG_HOSTMEM_SIZE_LO | GH_BUS_REG_HOSTMEM_SIZE_HI => 0,
            GH_BUS_REG_DISCARD_OFF_LO => self.discard_off as u32,
            GH_BUS_REG_DISCARD_OFF_HI => (self.discard_off >> 32) as u32,
            GH_BUS_REG_DISCARD_LEN_LO | GH_BUS_REG_DISCARD_LEN_HI => 0,
            GH_BUS_REG_SHM_BAR4_SIZE_LO => GH_BUS_BAR4_DEFAULT_SIZE as u32,
            GH_BUS_REG_SHM_BAR4_SIZE_HI => (GH_BUS_BAR4_DEFAULT_SIZE >> 32) as u32,
            GH_BUS_REG_SVC_SELECT => self.svc_select,
            GH_BUS_REG_SVC_CMD => 0,
            GH_BUS_REG_SVC_ARG0_LO => self.svc_arg0 as u32,
            GH_BUS_REG_SVC_ARG0_HI => (self.svc_arg0 >> 32) as u32,
            GH_BUS_REG_SVC_ARG1_LO => self.svc_arg1 as u32,
            GH_BUS_REG_SVC_ARG1_HI => (self.svc_arg1 >> 32) as u32,
            GH_BUS_REG_SVC_STATUS => self.svc_status,
            _ => 0,
        }
    }

    /// Handles BAR 0 Page 0 register writes (4-byte or 8-byte aligned).
    pub fn write(&mut self, offset: u64, value: u64, size: u32) -> MmioWriteAction {
        let Ok(off) = u32::try_from(offset) else {
            return MmioWriteAction::None;
        };
        if off >= 0x100 {
            return MmioWriteAction::None;
        }
        if size == 8 && off.is_multiple_of(8) {
            let a1 = self.write_reg32(off, value as u32);
            let a2 = self.write_reg32(off + 4, (value >> 32) as u32);
            return if a2 != MmioWriteAction::None { a2 } else { a1 };
        }
        if size == 4 && off.is_multiple_of(4) {
            return self.write_reg32(off, value as u32);
        }
        MmioWriteAction::None
    }

    fn write_reg32(&mut self, off: u32, val: u32) -> MmioWriteAction {
        match off {
            GH_BUS_REG_DEVICE_STATUS => {
                if (val & GH_BUS_STATUS_RESET_REQ) != 0 {
                    self.reset();
                    return MmioWriteAction::ResetDevice;
                }
                let host_bits = self.device_status
                    & (GH_BUS_STATUS_HOST_READY | GH_BUS_STATUS_HOST_GONE | GH_BUS_STATUS_PAUSED);
                let guest_bits = val & GH_BUS_STATUS_GUEST_OK;
                self.device_status = host_bits | guest_bits;
            }
            GH_BUS_REG_ACK_FEATURES_LO => {
                let combined = (self.acked_features & 0xffff_ffff_0000_0000) | u64::from(val);
                self.acked_features = combined & self.offered_features;
                self.admin_shm.admin_page().active_features.store(self.acked_features, Ordering::Release);
            }
            GH_BUS_REG_ACK_FEATURES_HI => {
                let combined = (self.acked_features & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
                self.acked_features = combined & self.offered_features;
                self.admin_shm.admin_page().active_features.store(self.acked_features, Ordering::Release);
            }
            GH_BUS_REG_ADMIN_RING_GPA_LO => {
                self.admin_ring_gpa = (self.admin_ring_gpa & 0xffff_ffff_0000_0000) | u64::from(val);
            }
            GH_BUS_REG_ADMIN_RING_GPA_HI => {
                self.admin_ring_gpa = (self.admin_ring_gpa & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
            }
            GH_BUS_REG_DISCARD_OFF_LO => {
                self.discard_off = (self.discard_off & 0xffff_ffff_0000_0000) | u64::from(val);
            }
            GH_BUS_REG_DISCARD_OFF_HI => {
                self.discard_off = (self.discard_off & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
            }
            GH_BUS_REG_SVC_SELECT => {
                self.svc_select = val;
            }
            GH_BUS_REG_SVC_ARG0_LO => {
                self.svc_arg0 = (self.svc_arg0 & 0xffff_ffff_0000_0000) | u64::from(val);
            }
            GH_BUS_REG_SVC_ARG0_HI => {
                self.svc_arg0 = (self.svc_arg0 & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
            }
            GH_BUS_REG_SVC_ARG1_LO => {
                self.svc_arg1 = (self.svc_arg1 & 0xffff_ffff_0000_0000) | u64::from(val);
            }
            GH_BUS_REG_SVC_ARG1_HI => {
                self.svc_arg1 = (self.svc_arg1 & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
            }
            GH_BUS_REG_SVC_CMD => {
                return self.exec_svc_cmd(val);
            }
            _ => {}
        }
        MmioWriteAction::None
    }

    fn exec_svc_cmd(&mut self, cmd: u32) -> MmioWriteAction {
        if cmd == GH_BUS_SVC_CMD_NONE {
            self.svc_status = GH_BUS_SVC_STATUS_OK;
            return MmioWriteAction::None;
        }
        let svc = self.svc_select;
        if svc >= GH_BUS_MAX_SERVICES {
            self.svc_status = GH_BUS_SVC_STATUS_EINVAL;
            return MmioWriteAction::None;
        }
        let idx = svc as usize;
        if (self.services[idx].flags & GH_BUS_SVC_F_ENABLED) == 0 {
            self.svc_status = GH_BUS_SVC_STATUS_ENOENT;
            return MmioWriteAction::None;
        }

        let admin = self.admin_shm.admin_page();
        match cmd {
            GH_BUS_SVC_CMD_BIND_RING => {
                let queue_id = self.svc_arg0;
                if queue_id >= u64::from(self.services[idx].num_queues) {
                    self.svc_status = GH_BUS_SVC_STATUS_EINVAL;
                } else {
                    self.svc_status = GH_BUS_SVC_STATUS_OK;
                }
                MmioWriteAction::None
            }
            GH_BUS_SVC_CMD_RESET_SVC => {
                let desc = &mut self.services[idx];
                desc.epoch = desc.epoch.wrapping_add(1).max(1);
                desc.state = GH_BUS_SVC_STATE_READY;
                admin.service_epochs[idx].store(desc.epoch, Ordering::Release);
                admin.service_states[idx].store(desc.state, Ordering::Release);
                self.svc_status = GH_BUS_SVC_STATUS_OK;
                MmioWriteAction::ResetService(svc)
            }
            GH_BUS_SVC_CMD_ENABLE_SVC => {
                let desc = &mut self.services[idx];
                desc.state = GH_BUS_SVC_STATE_ACTIVE;
                admin.service_states[idx].store(desc.state, Ordering::Release);
                self.svc_status = GH_BUS_SVC_STATUS_OK;
                MmioWriteAction::None
            }
            GH_BUS_SVC_CMD_DISABLE_SVC => {
                let desc = &mut self.services[idx];
                desc.state = GH_BUS_SVC_STATE_READY;
                admin.service_states[idx].store(desc.state, Ordering::Release);
                self.svc_status = GH_BUS_SVC_STATUS_OK;
                MmioWriteAction::None
            }
            _ => {
                self.svc_status = GH_BUS_SVC_STATUS_ENOSYS;
                MmioWriteAction::None
            }
        }
    }

    fn read_svc_dir(&self, rel_off: u32, size: usize) -> u64 {
        let mut out = 0u64;
        for byte_idx in 0..size {
            let pos = rel_off as usize + byte_idx;
            let svc_idx = pos / (GH_BUS_REG_SVC_DIR_STRIDE as usize);
            let field_off = pos % (GH_BUS_REG_SVC_DIR_STRIDE as usize);
            if svc_idx >= self.services.len() {
                break;
            }
            let encoded = encode_svc_desc(&self.services[svc_idx]);
            out |= u64::from(encoded[field_off]) << (byte_idx * 8);
        }
        out
    }
}

fn encode_svc_desc(d: &GhSvcDesc) -> [u8; 64] {
    let mut b = [0u8; 64];
    b[0..4].copy_from_slice(&d.service_id.to_le_bytes());
    b[4..8].copy_from_slice(&d.version.to_le_bytes());
    b[8..12].copy_from_slice(&d.flags.to_le_bytes());
    b[12..16].copy_from_slice(&d.state.to_le_bytes());
    b[16..18].copy_from_slice(&d.num_queues.to_le_bytes());
    b[18..20].copy_from_slice(&d.msix_base.to_le_bytes());
    b[20..22].copy_from_slice(&d.msix_count.to_le_bytes());
    b[22..24].copy_from_slice(&d.doorbell_page.to_le_bytes());
    b[24..32].copy_from_slice(&d.shm_offset.to_le_bytes());
    b[32..40].copy_from_slice(&d.shm_size.to_le_bytes());
    b[40..48].copy_from_slice(&d.features.to_le_bytes());
    b[48..52].copy_from_slice(&d.epoch.to_le_bytes());
    b[52..56].copy_from_slice(&d.doorbell_stride.to_le_bytes());
    b[56..60].copy_from_slice(&d.max_ring_entries.to_le_bytes());
    b[60..64].copy_from_slice(&d.reserved.to_le_bytes());
    b
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn host_counter_frequency() -> u64 {
    let mut tb = MachTimebaseInfo { numer: 0, denom: 0 };
    // SAFETY: `tb` is a valid mutable `MachTimebaseInfo` matching Darwin `mach_timebase_info_data_t`.
    let kr = unsafe { mach_timebase_info(&mut tb) };
    if kr == 0 && tb.numer > 0 && tb.denom > 0 {
        (1_000_000_000u128 * u128::from(tb.denom) / u128::from(tb.numer)) as u64
    } else {
        24_000_000
    }
}

#[cfg(target_os = "linux")]
fn host_counter_frequency() -> u64 {
    1_000_000_000
}
