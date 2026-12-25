// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Service 3 (FS), Service 5 (Net), and Service 6 (Audio) BAR 4 slice layouts,
//! wire structures, and compile-time invariants mirroring
//! `include/guesthouse_bus_proto_services.h` byte-for-byte.

use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};

use crate::constants::*;
use crate::types::GhRingHdr;

// ---------------------------------------------------------------------------
// Service 3 (FS) BAR 4 Slice Sub-Layout (26 MiB at BAR4 + 0x0001_0000)
// ---------------------------------------------------------------------------

/// Magic inside `struct ghfs_shm_header` (`"KOSMFS02"`).
pub const GH_FS_GHFS_SHM_MAGIC: u64 = 0x4b4f_534d_4653_3032;
pub const GH_FS_GHFS_SHM_VERSION: u32 = 2;
/// Exact `sizeof(struct ghfs_shm)` from `mac/fsd/src/wire.h` (25,821,184 B).
pub const GH_FS_GHFS_SHM_SIZE: u32 = 0x018a_0000;
pub const GH_FS_DEPTH: u32 = 32;
pub const GH_FS_SLOT_BYTES: u32 = 528 * 1024;
pub const GH_FS_SLOT_MAX_READ: u32 = 512 * 1024;
pub const GH_FS_MAX_WRITE: u32 = 256 * 1024;
pub const GH_FS_MAX_READ: u32 = 8 * 1024 * 1024;
pub const GH_FS_JUMBO_BYTES: u32 = 8 * 1024 * 1024 + 16 * 1024;
pub const GH_FS_INVAL_RING: u32 = 64;
pub const GH_FS_INVAL_PATH_MAX: u32 = 1024;
pub const GH_FS_NOTIFY_RING: u32 = 64;
pub const GH_FS_NOTIFY_BYTES: u32 = 512;

/// Exact byte offsets of regions inside `struct ghfs_shm` (`mac/fsd/src/wire.h`).
pub const GH_FS_GHFS_HDR_OFF: u32 = 0x0000_0000;
pub const GH_FS_GHFS_INVAL_PATHS_OFF: u32 = 0x0000_4000;
pub const GH_FS_GHFS_NOTIFY_BUFS_OFF: u32 = 0x0001_4000;
pub const GH_FS_GHFS_SLOTS_OFF: u32 = 0x0001_c000;
pub const GH_FS_GHFS_JUMBO_OFF: u32 = 0x0109_c000;

/// Control header magic (`"KFSM"`).
pub const GH_FS_CTRL_MAGIC: u32 = 0x4b46_534d;
pub const GH_FS_CTRL_VERSION: u32 = 1;
pub const GH_FS_TAG_LEN: usize = 32;

pub const GH_FS_F_WRITABLE: u32 = 1 << 0;
pub const GH_FS_F_PROJECT: u32 = 1 << 1;
pub const GH_FS_F_NOFLUSH: u32 = 1 << 2;
pub const GH_FS_F_QUARANTINE: u32 = 1 << 3;

pub const GH_FS_QUEUE_REQ: u32 = 0;
pub const GH_FS_QUEUE_NOTIFY: u32 = 1;
pub const GH_FS_NUM_QUEUES: u32 = 2;

/// Trailing 1 MiB `[0x0190_0000 .. 0x01a0_0000)` inside the 26 MiB FS BAR 4 slice,
/// unmapped by `guesthouse-fsd` and shared between guest `guesthouse_fs.ko` and `guesthouse-bus-host`.
pub const GH_FS_CTRL_OFF: u32 = 0x0190_0000;
pub const GH_FS_REQ_RING_OFF: u32 = 0x0190_4000;
pub const GH_FS_REP_RING_OFF: u32 = 0x0190_8000;
pub const GH_FS_NOTIFY_RING_OFF: u32 = 0x0190_c000;
pub const GH_FS_RING_REGION_SIZE: u32 = 0x0000_4000;
pub const GH_FS_RING_CAPACITY: u32 = 64;
/// Descriptor array offset inside each 16 KiB FS ring region (`sizeof(GhRingHdr) == 512`).
pub const GH_FS_RING_DESC_OFF: u32 = 512;

pub const GH_FS_REQ_F_JUMBO: u16 = 1 << 0;
pub const GH_FS_REQ_F_FORGET: u16 = 1 << 1;
pub const GH_FS_REP_F_JUMBO: u16 = 1 << 0;

/// Returns the byte offset of `ghfs_shm.slots[slot]` inside the BAR 4 FS slice,
/// or `None` if `slot >= GH_FS_DEPTH`.
#[must_use]
pub const fn fs_slot_offset(slot: u16) -> Option<u32> {
    if (slot as u32) >= GH_FS_DEPTH {
        return None;
    }
    Some(GH_FS_GHFS_SLOTS_OFF + (slot as u32) * GH_FS_SLOT_BYTES)
}

/// Returns the byte offset of `ghfs_shm.inval_paths[slot]` inside the BAR 4 FS slice,
/// or `None` if `slot >= GH_FS_INVAL_RING`.
#[must_use]
pub const fn fs_inval_path_offset(slot: u16) -> Option<u32> {
    if (slot as u32) >= GH_FS_INVAL_RING {
        return None;
    }
    Some(GH_FS_GHFS_INVAL_PATHS_OFF + (slot as u32) * GH_FS_INVAL_PATH_MAX)
}

/// Returns the byte offset of `ghfs_shm.notify_bufs[slot]` inside the BAR 4 FS slice,
/// or `None` if `slot >= GH_FS_NOTIFY_RING`.
#[must_use]
pub const fn fs_notify_buf_offset(slot: u16) -> Option<u32> {
    if (slot as u32) >= GH_FS_NOTIFY_RING {
        return None;
    }
    Some(GH_FS_GHFS_NOTIFY_BUFS_OFF + (slot as u32) * GH_FS_NOTIFY_BYTES)
}

/// Service 3 (FS) control header at `GH_FS_CTRL_OFF` (256 bytes, fits inside 16 KiB page).
#[repr(C)]
pub struct GhFsCtrlHeader {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub flags: AtomicU32,
    pub cache_ms: AtomicU32,
    pub max_read: AtomicU32,
    pub max_write: AtomicU32,
    pub depth: AtomicU32,
    pub(crate) _pad0: AtomicU32,
    pub fsd_epoch: AtomicU64,
    pub host_restarts: AtomicU64,
    pub req_ring_off: AtomicU32,
    pub rep_ring_off: AtomicU32,
    pub notify_ring_off: AtomicU32,
    pub slots_off: AtomicU32,
    pub jumbo_off: AtomicU32,
    pub notify_bufs_off: AtomicU32,
    pub tag: [AtomicU8; GH_FS_TAG_LEN],
    pub(crate) _reserved: [AtomicU8; 152],
}

impl GhFsCtrlHeader {
    #[must_use]
    pub const fn new_zeroed() -> Self {
        Self {
            magic: AtomicU32::new(0),
            version: AtomicU32::new(0),
            flags: AtomicU32::new(0),
            cache_ms: AtomicU32::new(0),
            max_read: AtomicU32::new(0),
            max_write: AtomicU32::new(0),
            depth: AtomicU32::new(0),
            _pad0: AtomicU32::new(0),
            fsd_epoch: AtomicU64::new(0),
            host_restarts: AtomicU64::new(0),
            req_ring_off: AtomicU32::new(0),
            rep_ring_off: AtomicU32::new(0),
            notify_ring_off: AtomicU32::new(0),
            slots_off: AtomicU32::new(0),
            jumbo_off: AtomicU32::new(0),
            notify_bufs_off: AtomicU32::new(0),
            tag: [const { AtomicU8::new(0) }; GH_FS_TAG_LEN],
            _reserved: [const { AtomicU8::new(0) }; 152],
        }
    }

    /// Writes a NUL-padded mount tag (truncated to 31 bytes + NUL if longer).
    pub fn set_tag(&self, bytes: &[u8]) {
        let limit = bytes.len().min(GH_FS_TAG_LEN - 1);
        for (i, slot) in self.tag.iter().enumerate() {
            let v = if i < limit { bytes[i] } else { 0 };
            slot.store(v, Ordering::Relaxed);
        }
    }

    /// Reads the raw 32-byte tag buffer.
    #[must_use]
    pub fn tag_bytes(&self) -> [u8; GH_FS_TAG_LEN] {
        let mut out = [0u8; GH_FS_TAG_LEN];
        for (dst, src) in out.iter_mut().zip(self.tag.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        out
    }
}

/// Service 3 (FS) request descriptor (32 bytes, guest -> host).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GhFsReqDesc {
    pub token: u64,
    pub len: u32,
    pub aux: u32,
    pub slot: u16,
    pub flags: u16,
    pub _pad: u32,
    pub _reserved: u64,
}

/// Service 3 (FS) reply descriptor (32 bytes, host -> guest).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GhFsRepDesc {
    pub token: u64,
    pub len: u32,
    pub error: i32,
    pub slot: u16,
    pub flags: u16,
    pub _pad: u32,
    pub _reserved: u64,
}

/// Service 3 (FS) async notify descriptor (32 bytes, host -> guest).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GhFsNotifyDesc {
    pub seq: u64,
    pub len: u32,
    pub notify_code: i32,
    pub slot: u16,
    pub flags: u16,
    pub _pad: u32,
    pub _reserved: u64,
}

// ---------------------------------------------------------------------------
// Service 5 (Net) BAR 4 Slice Sub-Layout (16 MiB at BAR4 + 0x02a1_0000)
// ---------------------------------------------------------------------------

/// Net header magic (`"KNET"`).
pub const GH_NET_MAGIC: u32 = 0x4b4e_4554;
pub const GH_NET_VERSION: u32 = 1;
pub const GH_NET_MAX_QUEUES: u32 = 4;
pub const GH_NET_DEFAULT_QUEUES: u32 = 2;
pub const GH_NET_TX_QUEUE_BASE: u32 = 0;
pub const GH_NET_RX_QUEUE_BASE: u32 = 4;
pub const GH_NET_MAX_DOORBELL_QUEUES: u32 = GH_NET_MAX_QUEUES * 2;
pub const GH_NET_RING_ENTRIES: u16 = 512;

pub const GH_NET_MIN_MTU: u32 = 68;
pub const GH_NET_DEFAULT_MTU: u32 = 32_768;
pub const GH_NET_MAX_MTU: u32 = 65_535;
pub const GH_NET_MIN_FRAME_LEN: u32 = 14;
pub const GH_NET_MAX_FRAME_LEN: u32 = 65_535;
pub const GH_NET_ARENA_ALIGN: u32 = 64;

pub const GH_NET_F_CSUM: u32 = 1 << 0;
pub const GH_NET_F_TSO4: u32 = 1 << 1;
pub const GH_NET_F_TSO6: u32 = 1 << 2;
pub const GH_NET_F_GRO: u32 = 1 << 3;
pub const GH_NET_F_MTU: u32 = 1 << 4;
pub const GH_NET_F_HOST_LOOPBACK_OFF: u32 = 1 << 5;

pub const GH_NET_LINK_UP: u32 = 1 << 0;

pub const GH_NET_DESC_F_NEEDS_CSUM: u16 = 1 << 0;
pub const GH_NET_DESC_F_DATA_VALID: u16 = 1 << 1;
pub const GH_NET_DESC_F_GSO_TCPV4: u16 = 1 << 2;
pub const GH_NET_DESC_F_GSO_TCPV6: u16 = 1 << 3;
pub const GH_NET_DESC_F_WRAPPED: u16 = 1 << 4;

/// Packs an IPv4 address `(a.b.c.d)` into a host-order big-endian `u32`
/// (`(a << 24) | (b << 16) | (c << 8) | d`, matching `Ipv4Addr::to_bits()`).
#[must_use]
pub const fn gh_net_ipv4(a: u8, b: u8, c: u8, d: u8) -> u32 {
    u32::from_be_bytes([a, b, c, d])
}

pub const GH_NET_DEFAULT_GUEST_IPV4: u32 = gh_net_ipv4(10, 0, 2, 15);
pub const GH_NET_DEFAULT_GW_IPV4: u32 = gh_net_ipv4(10, 0, 2, 2);
pub const GH_NET_DEFAULT_DNS_IPV4: u32 = gh_net_ipv4(10, 0, 2, 3);
pub const GH_NET_DEFAULT_MASK_IPV4: u32 = gh_net_ipv4(255, 255, 255, 0);

pub const GH_NET_HDR_OFF: u32 = 0x0000_0000;
pub const GH_NET_RINGS_BASE_OFF: u32 = 0x0000_4000;
pub const GH_NET_RING_REGION_SIZE: u32 = 0x0000_8000; // 32 KiB per ring
/// Offset of `GhNetRingCtrl` inside each 32 KiB ring region (`sizeof(GhRingHdr) == 512`).
pub const GH_NET_RING_CTRL_OFF: u32 = 512;
/// Offset of the 512-entry `GhNetDesc` array inside each 32 KiB ring region (`512 + 128`).
pub const GH_NET_RING_DESC_OFF: u32 = 640;
pub const GH_NET_ARENAS_BASE_OFF: u32 = 0x0004_4000;
pub const GH_NET_ARENAS_TOTAL_SIZE: u32 = 0x00f0_0000; // 15 MiB
pub const GH_NET_ARENA_SIZE_1Q: u32 = 0x0078_0000; // 2 x 7.5 MiB
pub const GH_NET_ARENA_SIZE_2Q: u32 = 0x003c_0000; // 4 x 3.75 MiB (3,932,160 B)
pub const GH_NET_ARENA_SIZE_3Q: u32 = 0x0028_0000; // 6 x 2.5 MiB
pub const GH_NET_ARENA_SIZE_4Q: u32 = 0x001e_0000; // 8 x 1.875 MiB (1,966,080 B)

/// Returns the Doorbell Page 5 TX queue index (`0..3`) for queue pair `q`.
#[must_use]
pub const fn net_tx_queue(q: u32) -> Option<u32> {
    if q >= GH_NET_MAX_QUEUES {
        return None;
    }
    Some(GH_NET_TX_QUEUE_BASE + q)
}

/// Returns the Doorbell Page 5 RX queue index (`4..7`) for queue pair `q`.
#[must_use]
pub const fn net_rx_queue(q: u32) -> Option<u32> {
    if q >= GH_NET_MAX_QUEUES {
        return None;
    }
    Some(GH_NET_RX_QUEUE_BASE + q)
}

/// Returns the BAR 4 Net slice offset of TX ring `q` (`0..3`).
#[must_use]
pub const fn net_tx_ring_offset(q: u32) -> Option<u32> {
    if q >= GH_NET_MAX_QUEUES {
        return None;
    }
    Some(GH_NET_RINGS_BASE_OFF + q * GH_NET_RING_REGION_SIZE)
}

/// Returns the BAR 4 Net slice offset of RX ring `q` (`0..3`).
#[must_use]
pub const fn net_rx_ring_offset(q: u32) -> Option<u32> {
    if q >= GH_NET_MAX_QUEUES {
        return None;
    }
    Some(GH_NET_RINGS_BASE_OFF + (GH_NET_MAX_QUEUES + q) * GH_NET_RING_REGION_SIZE)
}

/// Returns the per-ring circular data arena size in bytes for `num_queues` (`1..=4`).
#[must_use]
pub const fn net_arena_size_for_queues(num_queues: u16) -> Option<u32> {
    match num_queues {
        1 => Some(GH_NET_ARENA_SIZE_1Q),
        2 => Some(GH_NET_ARENA_SIZE_2Q),
        3 => Some(GH_NET_ARENA_SIZE_3Q),
        4 => Some(GH_NET_ARENA_SIZE_4Q),
        _ => None,
    }
}

/// Service 5 (Net) Page 0 header (256 bytes, fits inside 16 KiB page).
#[repr(C)]
pub struct GhNetHeader {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub features: AtomicU32,
    pub link_state: AtomicU32,
    pub mtu: AtomicU32,
    pub num_queues: AtomicU16,
    pub ring_entries: AtomicU16,
    pub mac: [AtomicU8; 6],
    pub(crate) _pad0: AtomicU16,
    pub tx_ring_off: [AtomicU32; GH_NET_MAX_QUEUES as usize],
    pub rx_ring_off: [AtomicU32; GH_NET_MAX_QUEUES as usize],
    pub tx_arena_off: [AtomicU32; GH_NET_MAX_QUEUES as usize],
    pub rx_arena_off: [AtomicU32; GH_NET_MAX_QUEUES as usize],
    pub tx_arena_size: AtomicU32,
    pub rx_arena_size: AtomicU32,
    pub guest_ipv4: AtomicU32,
    pub gw_ipv4: AtomicU32,
    pub dns_ipv4: AtomicU32,
    pub mask_ipv4: AtomicU32,
    pub(crate) _reserved: [AtomicU8; 136],
}

impl GhNetHeader {
    /// Not 0 while the guest is held, as the VMM of a paused machine tells its net helper. Only the VMM on Windows
    /// writes it, and its helper is the only one that reads it: no guest sees this memory there. It's the first of
    /// the reserved bytes.
    #[must_use]
    pub fn held(&self) -> &AtomicU8 {
        &self._reserved[0]
    }

    #[must_use]
    pub const fn new_zeroed() -> Self {
        Self {
            magic: AtomicU32::new(0),
            version: AtomicU32::new(0),
            features: AtomicU32::new(0),
            link_state: AtomicU32::new(0),
            mtu: AtomicU32::new(0),
            num_queues: AtomicU16::new(0),
            ring_entries: AtomicU16::new(0),
            mac: [const { AtomicU8::new(0) }; 6],
            _pad0: AtomicU16::new(0),
            tx_ring_off: [const { AtomicU32::new(0) }; GH_NET_MAX_QUEUES as usize],
            rx_ring_off: [const { AtomicU32::new(0) }; GH_NET_MAX_QUEUES as usize],
            tx_arena_off: [const { AtomicU32::new(0) }; GH_NET_MAX_QUEUES as usize],
            rx_arena_off: [const { AtomicU32::new(0) }; GH_NET_MAX_QUEUES as usize],
            tx_arena_size: AtomicU32::new(0),
            rx_arena_size: AtomicU32::new(0),
            guest_ipv4: AtomicU32::new(0),
            gw_ipv4: AtomicU32::new(0),
            dns_ipv4: AtomicU32::new(0),
            mask_ipv4: AtomicU32::new(0),
            _reserved: [const { AtomicU8::new(0) }; 136],
        }
    }

    pub fn set_mac(&self, mac: [u8; 6]) {
        for (dst, src) in self.mac.iter().zip(mac.iter()) {
            dst.store(*src, Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn mac_bytes(&self) -> [u8; 6] {
        let mut out = [0u8; 6];
        for (dst, src) in out.iter_mut().zip(self.mac.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        out
    }
}

/// Per-ring Net consumer arena cursor and packet statistics (128 bytes = 1 cache line at +512).
#[repr(C)]
pub struct GhNetRingCtrl {
    pub arena_tail: AtomicU32,
    pub(crate) _pad0: AtomicU32,
    pub packets: AtomicU64,
    pub bytes: AtomicU64,
    pub drops: AtomicU64,
    pub(crate) _reserved: [AtomicU8; 96],
}

impl GhNetRingCtrl {
    #[must_use]
    pub const fn new_zeroed() -> Self {
        Self {
            arena_tail: AtomicU32::new(0),
            _pad0: AtomicU32::new(0),
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            drops: AtomicU64::new(0),
            _reserved: [const { AtomicU8::new(0) }; 96],
        }
    }
}

/// Service 5 (Net) packet descriptor (32 bytes, 512 entries per ring starting at +640).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GhNetDesc {
    pub data_off: u32,
    pub data_len: u32,
    pub arena_next: u32,
    pub flags: u16,
    pub hdr_len: u16,
    pub csum_start: u16,
    pub csum_offset: u16,
    pub gso_size: u16,
    pub _pad: u16,
    pub _reserved: u64,
}

// ---------------------------------------------------------------------------
// Service 6 (Audio) BAR 4 Slice Sub-Layout (2 MiB at BAR4 + 0x03a1_0000)
// ---------------------------------------------------------------------------

/// Audio header magic (`"KAUD"`).
pub const GH_AUDIO_MAGIC: u32 = 0x4b41_5544;
pub const GH_AUDIO_VERSION: u32 = 1;

pub const GH_AUDIO_CAP_PLAYBACK: u32 = 1 << 0;
pub const GH_AUDIO_CAP_CAPTURE: u32 = 1 << 1;
pub const GH_AUDIO_CAP_FMT_S16_LE: u32 = 1 << 2;
pub const GH_AUDIO_CAP_FMT_F32_LE: u32 = 1 << 3;

pub const GH_AUDIO_FMT_S16_LE: u16 = 1;
pub const GH_AUDIO_FMT_F32_LE: u16 = 2;

pub const GH_AUDIO_DEFAULT_RATE: u32 = 48_000;
pub const GH_AUDIO_DEFAULT_CHANNELS: u16 = 2;
pub const GH_AUDIO_DEFAULT_PERIOD_FRAMES: u32 = 256;
pub const GH_AUDIO_DEFAULT_VOLUME: u32 = 204;
pub const GH_AUDIO_MAX_VOLUME: u32 = 255;

pub const GH_AUDIO_QUEUE_PLAYBACK: u32 = 0;
pub const GH_AUDIO_QUEUE_CAPTURE: u32 = 1;
pub const GH_AUDIO_NUM_QUEUES: u32 = 2;

pub const GH_AUDIO_HDR_OFF: u32 = 0x0000_0000;
/// Offset of the 512 KiB PCM buffer inside each Audio ring region (16 KiB, matching Stream).
pub const GH_AUDIO_RING_DATA_OFF: u32 = GH_BUS_PAGE_SIZE;
pub const GH_AUDIO_PLAYBACK_RING_OFF: u32 = 0x0001_0000;
pub const GH_AUDIO_PLAYBACK_RING_CAP: u32 = 0x0008_0000;
pub const GH_AUDIO_PLAYBACK_REGION_SIZE: u32 = 0x0008_4000;
pub const GH_AUDIO_CAPTURE_RING_OFF: u32 = 0x000a_0000;
pub const GH_AUDIO_CAPTURE_RING_CAP: u32 = 0x0008_0000;
pub const GH_AUDIO_CAPTURE_REGION_SIZE: u32 = 0x0008_4000;

/// Service 6 (Audio) Page 0 header (256 bytes, fits inside 16 KiB page).
#[repr(C)]
pub struct GhAudioHeader {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub capabilities: AtomicU32,
    pub playback_rate: AtomicU32,
    pub playback_channels: AtomicU16,
    pub playback_format: AtomicU16,
    pub playback_period_frames: AtomicU32,
    pub capture_rate: AtomicU32,
    pub capture_channels: AtomicU16,
    pub capture_format: AtomicU16,
    pub capture_period_frames: AtomicU32,
    pub mixer_volume: AtomicU32,
    pub mixer_muted: AtomicU32,
    pub playback_active: AtomicU32,
    pub capture_active: AtomicU32,
    pub host_playback_running: AtomicU32,
    pub host_capture_running: AtomicU32,
    pub playback_ring_off: AtomicU32,
    pub playback_ring_cap: AtomicU32,
    pub capture_ring_off: AtomicU32,
    pub capture_ring_cap: AtomicU32,
    pub(crate) _pad0: AtomicU32,
    pub playback_frames_consumed: AtomicU64,
    pub playback_underruns: AtomicU64,
    pub capture_frames_produced: AtomicU64,
    pub capture_overruns: AtomicU64,
    pub(crate) _reserved: [AtomicU8; 144],
}

impl GhAudioHeader {
    #[must_use]
    pub const fn new_zeroed() -> Self {
        Self {
            magic: AtomicU32::new(0),
            version: AtomicU32::new(0),
            capabilities: AtomicU32::new(0),
            playback_rate: AtomicU32::new(0),
            playback_channels: AtomicU16::new(0),
            playback_format: AtomicU16::new(0),
            playback_period_frames: AtomicU32::new(0),
            capture_rate: AtomicU32::new(0),
            capture_channels: AtomicU16::new(0),
            capture_format: AtomicU16::new(0),
            capture_period_frames: AtomicU32::new(0),
            mixer_volume: AtomicU32::new(0),
            mixer_muted: AtomicU32::new(0),
            playback_active: AtomicU32::new(0),
            capture_active: AtomicU32::new(0),
            host_playback_running: AtomicU32::new(0),
            host_capture_running: AtomicU32::new(0),
            playback_ring_off: AtomicU32::new(0),
            playback_ring_cap: AtomicU32::new(0),
            capture_ring_off: AtomicU32::new(0),
            capture_ring_cap: AtomicU32::new(0),
            _pad0: AtomicU32::new(0),
            playback_frames_consumed: AtomicU64::new(0),
            playback_underruns: AtomicU64::new(0),
            capture_frames_produced: AtomicU64::new(0),
            capture_overruns: AtomicU64::new(0),
            _reserved: [const { AtomicU8::new(0) }; 144],
        }
    }
}

// ---------------------------------------------------------------------------
// Compile-Time FS, Net, and Audio ABI Assertions
// ---------------------------------------------------------------------------

const _: () = {
    // Service 3 (FS) structs & BAR 4 sub-layout invariants
    assert!(size_of::<GhFsCtrlHeader>() == 256);
    assert!(align_of::<GhFsCtrlHeader>() == 8);
    assert!(offset_of!(GhFsCtrlHeader, magic) == 0);
    assert!(offset_of!(GhFsCtrlHeader, version) == 4);
    assert!(offset_of!(GhFsCtrlHeader, flags) == 8);
    assert!(offset_of!(GhFsCtrlHeader, cache_ms) == 12);
    assert!(offset_of!(GhFsCtrlHeader, max_read) == 16);
    assert!(offset_of!(GhFsCtrlHeader, max_write) == 20);
    assert!(offset_of!(GhFsCtrlHeader, depth) == 24);
    assert!(offset_of!(GhFsCtrlHeader, _pad0) == 28);
    assert!(offset_of!(GhFsCtrlHeader, fsd_epoch) == 32);
    assert!(offset_of!(GhFsCtrlHeader, host_restarts) == 40);
    assert!(offset_of!(GhFsCtrlHeader, req_ring_off) == 48);
    assert!(offset_of!(GhFsCtrlHeader, rep_ring_off) == 52);
    assert!(offset_of!(GhFsCtrlHeader, notify_ring_off) == 56);
    assert!(offset_of!(GhFsCtrlHeader, slots_off) == 60);
    assert!(offset_of!(GhFsCtrlHeader, jumbo_off) == 64);
    assert!(offset_of!(GhFsCtrlHeader, notify_bufs_off) == 68);
    assert!(offset_of!(GhFsCtrlHeader, tag) == 72);
    assert!(offset_of!(GhFsCtrlHeader, _reserved) == 104);

    assert!(size_of::<GhFsReqDesc>() == 32);
    assert!(align_of::<GhFsReqDesc>() == 8);
    assert!(offset_of!(GhFsReqDesc, token) == 0);
    assert!(offset_of!(GhFsReqDesc, len) == 8);
    assert!(offset_of!(GhFsReqDesc, aux) == 12);
    assert!(offset_of!(GhFsReqDesc, slot) == 16);
    assert!(offset_of!(GhFsReqDesc, flags) == 18);
    assert!(offset_of!(GhFsReqDesc, _pad) == 20);
    assert!(offset_of!(GhFsReqDesc, _reserved) == 24);

    assert!(size_of::<GhFsRepDesc>() == 32);
    assert!(align_of::<GhFsRepDesc>() == 8);
    assert!(offset_of!(GhFsRepDesc, token) == 0);
    assert!(offset_of!(GhFsRepDesc, len) == 8);
    assert!(offset_of!(GhFsRepDesc, error) == 12);
    assert!(offset_of!(GhFsRepDesc, slot) == 16);
    assert!(offset_of!(GhFsRepDesc, flags) == 18);
    assert!(offset_of!(GhFsRepDesc, _pad) == 20);
    assert!(offset_of!(GhFsRepDesc, _reserved) == 24);

    assert!(size_of::<GhFsNotifyDesc>() == 32);
    assert!(align_of::<GhFsNotifyDesc>() == 8);
    assert!(offset_of!(GhFsNotifyDesc, seq) == 0);
    assert!(offset_of!(GhFsNotifyDesc, len) == 8);
    assert!(offset_of!(GhFsNotifyDesc, notify_code) == 12);
    assert!(offset_of!(GhFsNotifyDesc, slot) == 16);
    assert!(offset_of!(GhFsNotifyDesc, flags) == 18);
    assert!(offset_of!(GhFsNotifyDesc, _pad) == 20);
    assert!(offset_of!(GhFsNotifyDesc, _reserved) == 24);

    assert!(GH_FS_GHFS_SHM_SIZE as u64 == GH_BUS_GHFS_SHM_MIN_SIZE);
    assert!(GH_FS_GHFS_HDR_OFF + GH_BUS_PAGE_SIZE == GH_FS_GHFS_INVAL_PATHS_OFF);
    assert!(
        GH_FS_GHFS_INVAL_PATHS_OFF + GH_FS_INVAL_RING * GH_FS_INVAL_PATH_MAX == GH_FS_GHFS_NOTIFY_BUFS_OFF
    );
    assert!(GH_FS_GHFS_NOTIFY_BUFS_OFF + GH_FS_NOTIFY_RING * GH_FS_NOTIFY_BYTES == GH_FS_GHFS_SLOTS_OFF);
    assert!(GH_FS_GHFS_SLOTS_OFF + GH_FS_DEPTH * GH_FS_SLOT_BYTES == GH_FS_GHFS_JUMBO_OFF);
    assert!(GH_FS_GHFS_JUMBO_OFF + GH_FS_JUMBO_BYTES == GH_FS_GHFS_SHM_SIZE);
    assert!(GH_FS_GHFS_SHM_SIZE <= GH_FS_CTRL_OFF);
    assert!(GH_FS_CTRL_OFF.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_FS_REQ_RING_OFF.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_FS_REP_RING_OFF.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_FS_NOTIFY_RING_OFF.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_FS_CTRL_OFF + GH_BUS_PAGE_SIZE == GH_FS_REQ_RING_OFF);
    assert!(GH_FS_REQ_RING_OFF + GH_FS_RING_REGION_SIZE == GH_FS_REP_RING_OFF);
    assert!(GH_FS_REP_RING_OFF + GH_FS_RING_REGION_SIZE == GH_FS_NOTIFY_RING_OFF);
    assert!((GH_FS_NOTIFY_RING_OFF as u64) + (GH_FS_RING_REGION_SIZE as u64) <= GH_BUS_BAR4_FS_SIZE);
    assert!(GH_FS_RING_DESC_OFF as usize == size_of::<GhRingHdr>());
    assert!(GH_FS_RING_CAPACITY.is_power_of_two());
    assert!(
        GH_FS_RING_DESC_OFF + GH_FS_RING_CAPACITY * size_of::<GhFsReqDesc>() as u32 <= GH_FS_RING_REGION_SIZE
    );
    assert!(GH_BUS_MSIX_FS_REP == GH_BUS_MSIX_FS_BASE);
    assert!(GH_BUS_MSIX_FS_NOTIFY == GH_BUS_MSIX_FS_BASE + 2);

    // Service 5 (Net) structs & BAR 4 sub-layout invariants
    assert!(size_of::<GhNetHeader>() == 256);
    assert!(align_of::<GhNetHeader>() == 4);
    assert!(offset_of!(GhNetHeader, magic) == 0);
    assert!(offset_of!(GhNetHeader, version) == 4);
    assert!(offset_of!(GhNetHeader, features) == 8);
    assert!(offset_of!(GhNetHeader, link_state) == 12);
    assert!(offset_of!(GhNetHeader, mtu) == 16);
    assert!(offset_of!(GhNetHeader, num_queues) == 20);
    assert!(offset_of!(GhNetHeader, ring_entries) == 22);
    assert!(offset_of!(GhNetHeader, mac) == 24);
    assert!(offset_of!(GhNetHeader, _pad0) == 30);
    assert!(offset_of!(GhNetHeader, tx_ring_off) == 32);
    assert!(offset_of!(GhNetHeader, rx_ring_off) == 48);
    assert!(offset_of!(GhNetHeader, tx_arena_off) == 64);
    assert!(offset_of!(GhNetHeader, rx_arena_off) == 80);
    assert!(offset_of!(GhNetHeader, tx_arena_size) == 96);
    assert!(offset_of!(GhNetHeader, rx_arena_size) == 100);
    assert!(offset_of!(GhNetHeader, guest_ipv4) == 104);
    assert!(offset_of!(GhNetHeader, gw_ipv4) == 108);
    assert!(offset_of!(GhNetHeader, dns_ipv4) == 112);
    assert!(offset_of!(GhNetHeader, mask_ipv4) == 116);
    assert!(offset_of!(GhNetHeader, _reserved) == 120);

    assert!(size_of::<GhNetRingCtrl>() == 128);
    assert!(size_of::<GhNetRingCtrl>() == GH_BUS_CACHE_LINE as usize);
    assert!(align_of::<GhNetRingCtrl>() == 8);
    assert!(offset_of!(GhNetRingCtrl, arena_tail) == 0);
    assert!(offset_of!(GhNetRingCtrl, _pad0) == 4);
    assert!(offset_of!(GhNetRingCtrl, packets) == 8);
    assert!(offset_of!(GhNetRingCtrl, bytes) == 16);
    assert!(offset_of!(GhNetRingCtrl, drops) == 24);
    assert!(offset_of!(GhNetRingCtrl, _reserved) == 32);

    assert!(size_of::<GhNetDesc>() == 32);
    assert!(align_of::<GhNetDesc>() == 8);
    assert!(offset_of!(GhNetDesc, data_off) == 0);
    assert!(offset_of!(GhNetDesc, data_len) == 4);
    assert!(offset_of!(GhNetDesc, arena_next) == 8);
    assert!(offset_of!(GhNetDesc, flags) == 12);
    assert!(offset_of!(GhNetDesc, hdr_len) == 14);
    assert!(offset_of!(GhNetDesc, csum_start) == 16);
    assert!(offset_of!(GhNetDesc, csum_offset) == 18);
    assert!(offset_of!(GhNetDesc, gso_size) == 20);
    assert!(offset_of!(GhNetDesc, _pad) == 22);
    assert!(offset_of!(GhNetDesc, _reserved) == 24);

    assert!(GH_NET_HDR_OFF + GH_BUS_PAGE_SIZE == GH_NET_RINGS_BASE_OFF);
    assert!(
        GH_NET_RINGS_BASE_OFF + GH_NET_MAX_DOORBELL_QUEUES * GH_NET_RING_REGION_SIZE
            == GH_NET_ARENAS_BASE_OFF
    );
    assert!(GH_NET_RING_CTRL_OFF as usize == size_of::<GhRingHdr>());
    assert!(GH_NET_RING_DESC_OFF as usize == GH_NET_RING_CTRL_OFF as usize + size_of::<GhNetRingCtrl>());
    assert!(GH_NET_RING_ENTRIES.is_power_of_two());
    assert!(
        GH_NET_RING_DESC_OFF + (GH_NET_RING_ENTRIES as u32) * size_of::<GhNetDesc>() as u32
            <= GH_NET_RING_REGION_SIZE
    );
    assert!(GH_NET_ARENAS_BASE_OFF.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_NET_ARENA_SIZE_1Q.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_NET_ARENA_SIZE_2Q.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_NET_ARENA_SIZE_3Q.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_NET_ARENA_SIZE_4Q.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(2 * GH_NET_ARENA_SIZE_1Q == GH_NET_ARENAS_TOTAL_SIZE);
    assert!(4 * GH_NET_ARENA_SIZE_2Q == GH_NET_ARENAS_TOTAL_SIZE);
    assert!(6 * GH_NET_ARENA_SIZE_3Q == GH_NET_ARENAS_TOTAL_SIZE);
    assert!(8 * GH_NET_ARENA_SIZE_4Q == GH_NET_ARENAS_TOTAL_SIZE);
    assert!((GH_NET_ARENAS_BASE_OFF as u64) + (GH_NET_ARENAS_TOTAL_SIZE as u64) <= GH_BUS_BAR4_NET_SIZE);

    // Service 6 (Audio) structs & BAR 4 sub-layout invariants
    assert!(size_of::<GhAudioHeader>() == 256);
    assert!(align_of::<GhAudioHeader>() == 8);
    assert!(offset_of!(GhAudioHeader, magic) == 0);
    assert!(offset_of!(GhAudioHeader, version) == 4);
    assert!(offset_of!(GhAudioHeader, capabilities) == 8);
    assert!(offset_of!(GhAudioHeader, playback_rate) == 12);
    assert!(offset_of!(GhAudioHeader, playback_channels) == 16);
    assert!(offset_of!(GhAudioHeader, playback_format) == 18);
    assert!(offset_of!(GhAudioHeader, playback_period_frames) == 20);
    assert!(offset_of!(GhAudioHeader, capture_rate) == 24);
    assert!(offset_of!(GhAudioHeader, capture_channels) == 28);
    assert!(offset_of!(GhAudioHeader, capture_format) == 30);
    assert!(offset_of!(GhAudioHeader, capture_period_frames) == 32);
    assert!(offset_of!(GhAudioHeader, mixer_volume) == 36);
    assert!(offset_of!(GhAudioHeader, mixer_muted) == 40);
    assert!(offset_of!(GhAudioHeader, playback_active) == 44);
    assert!(offset_of!(GhAudioHeader, capture_active) == 48);
    assert!(offset_of!(GhAudioHeader, host_playback_running) == 52);
    assert!(offset_of!(GhAudioHeader, host_capture_running) == 56);
    assert!(offset_of!(GhAudioHeader, playback_ring_off) == 60);
    assert!(offset_of!(GhAudioHeader, playback_ring_cap) == 64);
    assert!(offset_of!(GhAudioHeader, capture_ring_off) == 68);
    assert!(offset_of!(GhAudioHeader, capture_ring_cap) == 72);
    assert!(offset_of!(GhAudioHeader, _pad0) == 76);
    assert!(offset_of!(GhAudioHeader, playback_frames_consumed) == 80);
    assert!(offset_of!(GhAudioHeader, playback_underruns) == 88);
    assert!(offset_of!(GhAudioHeader, capture_frames_produced) == 96);
    assert!(offset_of!(GhAudioHeader, capture_overruns) == 104);
    assert!(offset_of!(GhAudioHeader, _reserved) == 112);

    assert!(GH_AUDIO_HDR_OFF + GH_BUS_PAGE_SIZE <= GH_AUDIO_PLAYBACK_RING_OFF);
    assert!(GH_AUDIO_PLAYBACK_RING_OFF.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_AUDIO_CAPTURE_RING_OFF.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_AUDIO_RING_DATA_OFF as usize >= size_of::<GhRingHdr>());
    assert!(GH_AUDIO_RING_DATA_OFF.is_multiple_of(GH_BUS_PAGE_SIZE));
    assert!(GH_AUDIO_PLAYBACK_RING_CAP.is_power_of_two());
    assert!(GH_AUDIO_CAPTURE_RING_CAP.is_power_of_two());
    assert!(GH_AUDIO_RING_DATA_OFF + GH_AUDIO_PLAYBACK_RING_CAP == GH_AUDIO_PLAYBACK_REGION_SIZE);
    assert!(GH_AUDIO_RING_DATA_OFF + GH_AUDIO_CAPTURE_RING_CAP == GH_AUDIO_CAPTURE_REGION_SIZE);
    assert!(GH_AUDIO_PLAYBACK_RING_OFF + GH_AUDIO_PLAYBACK_REGION_SIZE <= GH_AUDIO_CAPTURE_RING_OFF);
    assert!(
        (GH_AUDIO_CAPTURE_RING_OFF as u64) + (GH_AUDIO_CAPTURE_REGION_SIZE as u64) <= GH_BUS_BAR4_AUDIO_SIZE
    );
    assert!(GH_BUS_MSIX_AUDIO_PLAYBACK == GH_BUS_MSIX_AUDIO_BASE);
    assert!(GH_BUS_MSIX_AUDIO_CAPTURE == GH_BUS_MSIX_AUDIO_BASE + 1);
};
