// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Multi-queue BAR 4 SHM packet ring engine and GSO/TSO TCP segmentation
//! for Service 5 (`GH_BUS_SVC_NET`).

use crate::HostCallbacks;
#[cfg(test)]
pub(crate) use crate::net::gso::{GsoError, MAX_GSO_SEGMENTS, MIN_GSO_MSS};
pub(crate) use crate::net::gso::{
    MAX_BATCH_SEGMENTS, segment_gso_frame, segment_gso_frame_owned, validate_gso_segment_count,
};
#[cfg(unix)]
pub(crate) use crate::net::mapped::MappedNetShm;
/// A section is mapped the same way by whoever has its handle.
#[cfg(windows)]
pub(crate) use crate::shm::ShmRegion as MappedNetShm;
use crate::shm::{ShmRegion, shm_read_bytes, shm_write_bytes};
use guesthouse_bus_proto::{
    GH_BUS_MSIX_NET_RX_BASE, GH_BUS_MSIX_NET_TX_BASE, GH_BUS_RING_F_GUEST_TO_HOST,
    GH_BUS_RING_F_HOST_TO_GUEST, GH_BUS_RING_F_IRQ_COALESCE, GH_BUS_RING_MAGIC, GH_BUS_RING_VERSION,
    GH_BUS_SVC_NET, GH_IRQ_ALWAYS, GH_NET_ARENA_ALIGN, GH_NET_ARENAS_BASE_OFF, GH_NET_DEFAULT_DNS_IPV4,
    GH_NET_DEFAULT_GUEST_IPV4, GH_NET_DEFAULT_GW_IPV4, GH_NET_DEFAULT_MASK_IPV4, GH_NET_DESC_F_DATA_VALID,
    GH_NET_DESC_F_WRAPPED, GH_NET_F_CSUM, GH_NET_F_GRO, GH_NET_F_HOST_LOOPBACK_OFF, GH_NET_F_MTU,
    GH_NET_F_TSO4, GH_NET_F_TSO6, GH_NET_LINK_UP, GH_NET_MAGIC, GH_NET_MAX_MTU, GH_NET_MIN_FRAME_LEN,
    GH_NET_RING_CTRL_OFF, GH_NET_RING_DESC_OFF, GH_NET_RING_ENTRIES, GH_NET_RING_REGION_SIZE,
    GH_NET_RINGS_BASE_OFF, GH_NET_VERSION, GhNetDesc, GhNetHeader, GhNetRingCtrl, GhRingHdr, RingGeometry,
    dekker_clear_sleeping, dekker_mark_sleeping, dekker_try_wake, doorbell_offset, irq_try_fire,
    net_arena_size_for_queues, net_rx_queue, net_rx_ring_offset, net_tx_queue, net_tx_ring_offset,
};
use std::mem::{align_of, offset_of, size_of};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const _: () = {
    assert!(size_of::<GhNetDesc>() == 32);
    assert!(align_of::<GhNetDesc>() == align_of::<AtomicU64>());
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
};

/// Atomically snapshots a 32-byte, 8-byte-aligned `GhNetDesc` from guest-writable SHM
/// without non-atomic data-race UB.
///
/// # Safety
/// `ptr` must be 8-byte aligned and point to 32 readable bytes inside a live mapped SHM region.
#[inline]
unsafe fn atomic_read_net_desc(ptr: *const u8) -> GhNetDesc {
    debug_assert!((ptr as usize).is_multiple_of(align_of::<AtomicU64>()));
    let mut raw = [0u8; 32];
    let words = ptr.cast::<u64>().cast_mut();
    for i in 0..4 {
        // SAFETY: Caller guarantees `ptr` is 8-byte aligned and valid for 32 SHM bytes.
        let word = unsafe { AtomicU64::from_ptr(words.add(i)).load(Ordering::Relaxed) };
        raw[i * 8..(i + 1) * 8].copy_from_slice(&word.to_ne_bytes());
    }
    GhNetDesc {
        data_off: u32::from_ne_bytes(raw[0..4].try_into().unwrap()),
        data_len: u32::from_ne_bytes(raw[4..8].try_into().unwrap()),
        arena_next: u32::from_ne_bytes(raw[8..12].try_into().unwrap()),
        flags: u16::from_ne_bytes(raw[12..14].try_into().unwrap()),
        hdr_len: u16::from_ne_bytes(raw[14..16].try_into().unwrap()),
        csum_start: u16::from_ne_bytes(raw[16..18].try_into().unwrap()),
        csum_offset: u16::from_ne_bytes(raw[18..20].try_into().unwrap()),
        gso_size: u16::from_ne_bytes(raw[20..22].try_into().unwrap()),
        _pad: u16::from_ne_bytes(raw[22..24].try_into().unwrap()),
        _reserved: u64::from_ne_bytes(raw[24..32].try_into().unwrap()),
    }
}

/// Atomically writes a 32-byte, 8-byte-aligned `GhNetDesc` into guest-writable SHM
/// without non-atomic data-race UB.
///
/// # Safety
/// `ptr` must be 8-byte aligned and point to 32 writable bytes inside a live mapped SHM region.
#[inline]
unsafe fn atomic_write_net_desc(ptr: *mut u8, desc: GhNetDesc) {
    debug_assert!((ptr as usize).is_multiple_of(align_of::<AtomicU64>()));
    let mut raw = [0u8; 32];
    raw[0..4].copy_from_slice(&desc.data_off.to_ne_bytes());
    raw[4..8].copy_from_slice(&desc.data_len.to_ne_bytes());
    raw[8..12].copy_from_slice(&desc.arena_next.to_ne_bytes());
    raw[12..14].copy_from_slice(&desc.flags.to_ne_bytes());
    raw[14..16].copy_from_slice(&desc.hdr_len.to_ne_bytes());
    raw[16..18].copy_from_slice(&desc.csum_start.to_ne_bytes());
    raw[18..20].copy_from_slice(&desc.csum_offset.to_ne_bytes());
    raw[20..22].copy_from_slice(&desc.gso_size.to_ne_bytes());
    raw[22..24].copy_from_slice(&desc._pad.to_ne_bytes());
    raw[24..32].copy_from_slice(&desc._reserved.to_ne_bytes());
    let words = ptr.cast::<u64>();
    for i in 0..4 {
        let word = u64::from_ne_bytes(raw[i * 8..(i + 1) * 8].try_into().unwrap());
        // SAFETY: Caller guarantees `ptr` is 8-byte aligned and valid for 32 SHM bytes.
        unsafe { AtomicU64::from_ptr(words.add(i)).store(word, Ordering::Relaxed) };
    }
}

/// Zero-copy SHM backing view shared by `NetTxRings` and `NetRxRings` for both in-process
/// (`ShmRegion`) and out-of-process helper (`MappedNetShm`) modes.
#[derive(Clone)]
pub(crate) enum NetShm {
    Local(Arc<ShmRegion>),
    Mapped(Arc<MappedNetShm>),
}

impl NetShm {
    fn net_header(&self) -> &GhNetHeader {
        match self {
            Self::Local(s) => s.net_header(),
            Self::Mapped(s) => s.net_header(),
        }
    }

    #[inline]
    fn ptr_at(&self, offset: usize, len: usize) -> Option<*mut u8> {
        match self {
            Self::Local(s) => s.ptr_at(offset, len),
            Self::Mapped(s) => s.ptr_at(offset, len),
        }
    }

    #[inline]
    fn ring_hdr_at(&self, offset: usize) -> &GhRingHdr {
        match self {
            Self::Local(s) => s.ring_hdr_at(offset),
            Self::Mapped(s) => s.ring_hdr_at(offset),
        }
    }

    #[inline]
    fn net_ring_ctrl_at(&self, offset: usize) -> &GhNetRingCtrl {
        match self {
            Self::Local(s) => s.net_ring_ctrl_at(offset),
            Self::Mapped(s) => s.net_ring_ctrl_at(offset),
        }
    }
}

/// Maximum Ethernet frame size accepted on packet rings (65535 B max MTU + 14 B Eth + 8 B QinQ VLAN).
pub(crate) const MAX_ACCEPT_FRAME_LEN: usize = GH_NET_MAX_MTU as usize + 22;

/// Maximum descriptors drained from a single TX ring in one batch turn.
pub(crate) const TX_BATCH_LIMIT: usize = 64;

/// Maximum descriptors produced into RX rings before forcing an MSI-X batch flush.
pub(crate) const RX_BATCH_LIMIT: usize = 64;

/// Control decision returned by the `drain_tx` frame callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TxDrainAction {
    /// Frame was accepted; advance descriptor tail and count as good.
    Consumed,
    /// Descriptor violated protocol bounds (e.g. GSO MSS/segments); consume and count as drop.
    DropInvalid,
    /// Batch segment budget reached; leave descriptor in ring for the next loop turn.
    StopBatch,
}

#[inline]
pub(crate) fn align_arena_len(len: usize) -> Option<u32> {
    let align = GH_NET_ARENA_ALIGN as usize;
    let rounded = len.checked_add(align - 1)? & !(align - 1);
    u32::try_from(rounded).ok()
}

/// Publishes all host-authoritative Page 0 `GhNetHeader` fields without disturbing
/// `_reserved[0]` (Windows `held` state).
pub(crate) fn write_net_header(
    hdr: &GhNetHeader,
    num_queues: u16,
    mtu: u32,
    mac: [u8; 6],
    arena_size: u32,
    host_loopback: bool,
) {
    let mut features = GH_NET_F_CSUM | GH_NET_F_TSO4 | GH_NET_F_TSO6 | GH_NET_F_GRO | GH_NET_F_MTU;
    if !host_loopback {
        features |= GH_NET_F_HOST_LOOPBACK_OFF;
    }
    hdr.version.store(GH_NET_VERSION, Ordering::Relaxed);
    hdr.features.store(features, Ordering::Relaxed);
    hdr.link_state.store(GH_NET_LINK_UP, Ordering::Relaxed);
    hdr.mtu.store(mtu, Ordering::Relaxed);
    hdr.num_queues.store(num_queues, Ordering::Relaxed);
    hdr.ring_entries.store(GH_NET_RING_ENTRIES, Ordering::Relaxed);
    hdr.set_mac(mac);
    hdr.tx_arena_size.store(arena_size, Ordering::Relaxed);
    hdr.rx_arena_size.store(arena_size, Ordering::Relaxed);
    hdr.guest_ipv4.store(GH_NET_DEFAULT_GUEST_IPV4, Ordering::Relaxed);
    hdr.gw_ipv4.store(GH_NET_DEFAULT_GW_IPV4, Ordering::Relaxed);
    hdr.dns_ipv4.store(GH_NET_DEFAULT_DNS_IPV4, Ordering::Relaxed);
    hdr.mask_ipv4.store(GH_NET_DEFAULT_MASK_IPV4, Ordering::Relaxed);
    for q in 0..u32::from(num_queues) {
        let tx_ring = net_tx_ring_offset(q).unwrap_or(GH_NET_RINGS_BASE_OFF);
        let rx_ring = net_rx_ring_offset(q).unwrap_or(GH_NET_RINGS_BASE_OFF);
        let tx_arena = GH_NET_ARENAS_BASE_OFF + q * arena_size;
        let rx_arena = GH_NET_ARENAS_BASE_OFF + (u32::from(num_queues) + q) * arena_size;
        hdr.tx_ring_off[q as usize].store(tx_ring, Ordering::Relaxed);
        hdr.rx_ring_off[q as usize].store(rx_ring, Ordering::Relaxed);
        hdr.tx_arena_off[q as usize].store(tx_arena, Ordering::Relaxed);
        hdr.rx_arena_off[q as usize].store(rx_arena, Ordering::Relaxed);
    }
    hdr.magic.store(GH_NET_MAGIC, Ordering::Release);
}

fn init_net_ring_headers(
    hdr: &GhRingHdr,
    ctrl: &GhNetRingCtrl,
    queue_id: u32,
    msix_vector: u16,
    is_tx: bool,
) {
    hdr.head.store(0, Ordering::Relaxed);
    hdr.prod_sleeping.store(0, Ordering::Relaxed);
    hdr.prod_epoch.store(0, Ordering::Relaxed);
    hdr.prod_kicks.store(0, Ordering::Relaxed);
    hdr.prod_full.store(0, Ordering::Relaxed);

    hdr.tail.store(0, Ordering::Relaxed);
    hdr.cons_sleeping.store(1, Ordering::Relaxed);
    hdr.irq_state.store(GH_IRQ_ALWAYS, Ordering::Relaxed);
    hdr.epoch.store(1, Ordering::Relaxed);
    hdr.cons_flags.store(0, Ordering::Relaxed);
    hdr.cons_irqs.store(0, Ordering::Relaxed);
    hdr.cons_batches.store(0, Ordering::Relaxed);

    ctrl.arena_tail.store(0, Ordering::Relaxed);
    ctrl.packets.store(0, Ordering::Relaxed);
    ctrl.bytes.store(0, Ordering::Relaxed);
    ctrl.drops.store(0, Ordering::Relaxed);

    let dir_flag = if is_tx { GH_BUS_RING_F_GUEST_TO_HOST } else { GH_BUS_RING_F_HOST_TO_GUEST };

    let geom = RingGeometry {
        magic: GH_BUS_RING_MAGIC,
        version: GH_BUS_RING_VERSION,
        service_id: GH_BUS_SVC_NET,
        queue_id,
        capacity: u32::from(GH_NET_RING_ENTRIES),
        entry_size: size_of::<GhNetDesc>() as u32,
        desc_offset: GH_NET_RING_DESC_OFF,
        data_offset: 0,
        data_size: 0,
        flags: GH_BUS_RING_F_IRQ_COALESCE | dir_flag,
        msix_vector: u32::from(msix_vector),
        doorbell_offset: doorbell_offset(GH_BUS_SVC_NET, queue_id).expect("net doorbell offset in range"),
        region_size: u64::from(GH_NET_RING_REGION_SIZE),
    };
    debug_assert_eq!(geom.validate(), Ok(()));
    hdr.publish_geometry(&geom);
}

/// Initializes a single Net TX or RX ring region (`GhRingHdr` + `GhNetRingCtrl`).
pub(crate) fn init_net_ring(shm: &ShmRegion, ring_off: u32, queue_id: u32, msix_vector: u16, is_tx: bool) {
    let hdr = shm.ring_hdr_at(ring_off as usize);
    let ctrl = shm.net_ring_ctrl_at((ring_off + GH_NET_RING_CTRL_OFF) as usize);
    init_net_ring_headers(hdr, ctrl, queue_id, msix_vector, is_tx);
}

fn init_net_ring_shm(shm: &NetShm, ring_off: u32, queue_id: u32, msix_vector: u16, is_tx: bool) {
    let hdr = shm.ring_hdr_at(ring_off as usize);
    let ctrl = shm.net_ring_ctrl_at((ring_off + GH_NET_RING_CTRL_OFF) as usize);
    init_net_ring_headers(hdr, ctrl, queue_id, msix_vector, is_tx);
}

#[derive(Clone, Copy)]
struct TxQueueState {
    q: u32,
    ring_off: usize,
    ctrl_off: usize,
    desc_base_off: usize,
    arena_off: usize,
    arena_size: u32,
    msix_vector: u32,
    // Host-private authoritative cursors and epoch (never reloaded from guest-writable BAR 4).
    tx_tail: u64,
    epoch: u32,
    last_arena_tail: u32,
    /// Set when guest `head` violates monotonic ring capacity (`avail > cap`, including backward
    /// cursor rewinds). Cleared only on explicit `reset_all()`.
    desynced: bool,
}

#[derive(Clone, Copy)]
struct RxQueueState {
    q: u32,
    ring_off: usize,
    ctrl_off: usize,
    desc_base_off: usize,
    arena_off: usize,
    arena_size: u32,
    msix_vector: u32,
    // Host-private authoritative cursors and epoch (never reloaded from guest-writable BAR 4).
    rx_head: u64,
    epoch: u32,
    arena_head: u32,
    cached_tail: u64,
    cached_arena_tail: u32,
    pending_irqs: usize,
    pending_bytes: u64,
    stalled: bool,
}

/// Metadata parsed alongside a guest TX frame copied into host scratch memory.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TxFrameMeta {
    pub flags: u16,
    pub gso_size: u16,
    pub csum_start: u16,
    pub csum_offset: u16,
}

/// Guest-to-host TX ring set owned independently from `SmolShmDevice` so `drain_tx()` can
/// dispatch frames directly into `NetEngine` without an intermediate `Vec<Vec<u8>>` copy.
pub(crate) struct NetTxRings {
    shm: NetShm,
    callbacks: Arc<HostCallbacks>,
    tx: Vec<TxQueueState>,
    cap: u64,
    mask: u64,
    tx_cursor: usize,
}

/// Host-to-guest RX ring set owned by `EgressSink` inside `SmolShmDevice`.
pub(crate) struct NetRxRings {
    shm: NetShm,
    callbacks: Arc<HostCallbacks>,
    rx: Vec<RxQueueState>,
    cap: u64,
    mask: u64,
}

/// Host-side multi-queue SHM ring set (`1..=4` TX/RX pairs), splittable into independent
/// [`NetTxRings`] and [`NetRxRings`] handles (`PERF-03`).
pub(crate) struct NetRingSet {
    tx: NetTxRings,
    rx: NetRxRings,
}

impl NetRingSet {
    pub(crate) fn new(
        shm: Arc<ShmRegion>,
        callbacks: Arc<HostCallbacks>,
        num_queues: u16,
        arena_size: u32,
    ) -> Self {
        Self::from_shm(NetShm::Local(shm), callbacks, num_queues, arena_size)
    }

    pub(crate) fn from_mapped(
        shm: Arc<MappedNetShm>,
        callbacks: Arc<HostCallbacks>,
        num_queues: u16,
        arena_size: u32,
    ) -> Self {
        Self::from_shm(NetShm::Mapped(shm), callbacks, num_queues, arena_size)
    }

    fn from_shm(shm: NetShm, callbacks: Arc<HostCallbacks>, num_queues: u16, arena_size: u32) -> Self {
        let count = usize::from(num_queues);
        let mut tx = Vec::with_capacity(count);
        let mut rx = Vec::with_capacity(count);

        for q in 0..u32::from(num_queues) {
            let tx_ring = net_tx_ring_offset(q).expect("valid tx queue");
            let rx_ring = net_rx_ring_offset(q).expect("valid rx queue");
            let tx_arena = GH_NET_ARENAS_BASE_OFF + q * arena_size;
            let rx_arena = GH_NET_ARENAS_BASE_OFF + (u32::from(num_queues) + q) * arena_size;

            tx.push(TxQueueState {
                q,
                ring_off: tx_ring as usize,
                ctrl_off: (tx_ring + GH_NET_RING_CTRL_OFF) as usize,
                desc_base_off: (tx_ring + GH_NET_RING_DESC_OFF) as usize,
                arena_off: tx_arena as usize,
                arena_size,
                msix_vector: u32::from(GH_BUS_MSIX_NET_TX_BASE) + q,
                tx_tail: 0,
                epoch: 1,
                last_arena_tail: 0,
                desynced: false,
            });

            rx.push(RxQueueState {
                q,
                ring_off: rx_ring as usize,
                ctrl_off: (rx_ring + GH_NET_RING_CTRL_OFF) as usize,
                desc_base_off: (rx_ring + GH_NET_RING_DESC_OFF) as usize,
                arena_off: rx_arena as usize,
                arena_size,
                msix_vector: u32::from(GH_BUS_MSIX_NET_RX_BASE) + q,
                rx_head: 0,
                epoch: 1,
                arena_head: 0,
                cached_tail: 0,
                cached_arena_tail: 0,
                pending_irqs: 0,
                pending_bytes: 0,
                stalled: false,
            });
        }

        let cap = u64::from(GH_NET_RING_ENTRIES);
        let mask = cap - 1;
        Self {
            tx: NetTxRings {
                shm: shm.clone(),
                callbacks: Arc::clone(&callbacks),
                tx,
                cap,
                mask,
                tx_cursor: 0,
            },
            rx: NetRxRings { shm, callbacks, rx, cap, mask },
        }
    }

    pub(crate) fn into_parts(self) -> (NetTxRings, NetRxRings) {
        (self.tx, self.rx)
    }

    #[cfg(test)]
    pub(crate) fn drain_tx<F>(&mut self, scratch: &mut Vec<u8>, on_frame: F) -> (usize, bool)
    where
        F: FnMut(&[u8], TxFrameMeta) -> TxDrainAction,
    {
        self.tx.drain_tx(scratch, on_frame)
    }
}

impl NetTxRings {
    #[inline]
    fn tx_hdr(&self, q: usize) -> &GhRingHdr {
        self.shm.ring_hdr_at(self.tx[q].ring_off)
    }

    /// Reads one `GhNetDesc` atomically by value from shared memory (eliminating TOCTOU and data-race UB).
    #[inline]
    fn read_desc(&self, desc_base_off: usize, index: u64) -> GhNetDesc {
        let slot = (index & self.mask) as usize;
        let off = desc_base_off + slot * size_of::<GhNetDesc>();
        let ptr = self.shm.ptr_at(off, size_of::<GhNetDesc>()).expect("net desc slot within SHM bounds");
        // SAFETY: `desc_base_off` is 64-byte aligned, `GhNetDesc` is 32 B / 8 B aligned,
        // and `ptr_at` verified the 32-byte range lies within mapped SHM.
        unsafe { atomic_read_net_desc(ptr) }
    }

    /// Whether the guest is held, which then neither sends nor answers. Only Windows' VMM says so. On the other
    /// hosts a guest can write to this memory, and it isn't for the guest to stop this clock.
    #[cfg(windows)]
    pub(crate) fn guest_is_held(&self) -> bool {
        self.shm.net_header().held().load(Ordering::Acquire) != 0
    }

    /// Clears `cons_sleeping` on all TX rings before draining.
    pub(crate) fn clear_tx_sleeping(&self) {
        for q in 0..self.tx.len() {
            dekker_clear_sleeping(&self.tx_hdr(q).cons_sleeping);
        }
    }

    /// Arms Dekker `cons_sleeping = 1` on all TX rings and re-checks for newly produced TX work.
    /// Returns `true` if any TX queue has pending descriptors (caller must NOT sleep).
    pub(crate) fn prepare_sleep_check_tx(&self) -> bool {
        for q in 0..self.tx.len() {
            let hdr = self.tx_hdr(q);
            dekker_mark_sleeping(&hdr.cons_sleeping);
        }
        for q in 0..self.tx.len() {
            if self.tx[q].desynced {
                continue;
            }
            let hdr = self.tx_hdr(q);
            let head = hdr.head.load(Ordering::Acquire);
            if head != self.tx[q].tx_tail {
                self.clear_tx_sleeping();
                return true;
            }
        }
        false
    }

    /// Resets host-local TX cursors and bumps epochs on all TX rings.
    pub(crate) fn reset_all(&mut self) {
        for q in 0..self.tx.len() {
            let tx_ring = self.tx[q].ring_off as u32;
            let q_u32 = self.tx[q].q;
            let tx_q = net_tx_queue(q_u32).expect("valid tx queue");
            let next_tx_epoch = self.tx[q].epoch.wrapping_add(1).max(1);
            self.tx[q].epoch = next_tx_epoch;
            self.tx[q].tx_tail = 0;
            self.tx[q].last_arena_tail = 0;
            self.tx[q].desynced = false;

            init_net_ring_shm(
                &self.shm,
                tx_ring,
                tx_q,
                (GH_BUS_MSIX_NET_TX_BASE as u32 + q_u32) as u16,
                true,
            );
            self.tx_hdr(q).epoch.store(next_tx_epoch, Ordering::Release);
        }
    }

    /// Re-publishes Page 0 `GhNetHeader` from host-authoritative state after a reset.
    pub(crate) fn restore_header(&self, mtu: u32, mac: [u8; 6], host_loopback: bool) {
        let num_queues = self.tx.len() as u16;
        if let Some(arena_size) = net_arena_size_for_queues(num_queues) {
            write_net_header(self.shm.net_header(), num_queues, mtu, mac, arena_size, host_loopback);
        }
    }

    /// Drains up to `TX_BATCH_LIMIT` frames per queue across all TX queues in round-robin order.
    ///
    /// Copies each validated frame into `scratch` (avoiding aliasing guest-mutable SHM) and
    /// invokes `on_frame(frame_slice, meta)`. A short MSS goes to the GSO check with an empty
    /// slice, as the descriptor alone is enough to reject it and count the drop.
    /// Updates `ctrl.arena_tail`, `hdr.tail`, and wakes
    /// any stopped guest TX queue via `MSIX_NET_TX_BASE + q`.
    ///
    /// Returns `(total_consumed, hit_batch_stop)`.
    #[cfg(test)]
    pub(crate) fn drain_tx<F>(&mut self, scratch: &mut Vec<u8>, mut on_frame: F) -> (usize, bool)
    where
        F: FnMut(&[u8], TxFrameMeta) -> TxDrainAction,
    {
        self.drain_tx_into(|meta, len, read_into| {
            // The guest can still write to its arena. Keep the scratch space initialized between
            // frames, and only pass on what this descriptor covered.
            if scratch.len() < len {
                scratch.resize(len, 0);
            }
            let frame = &mut scratch[..len];
            read_into(frame);
            on_frame(frame, meta)
        })
    }

    /// Snapshots each validated frame directly into a caller-provided slice via `read_into`
    /// (avoiding aliasing guest-mutable SHM and eliminating intermediate scratch copies),
    /// then invokes `on_frame(meta, len, &mut read_into)`. A short MSS passes `len == 0` so
    /// the GSO check can reject it and count the drop without copying payload bytes.
    pub(crate) fn drain_tx_into<F>(&mut self, mut on_frame: F) -> (usize, bool)
    where
        F: FnMut(TxFrameMeta, usize, &mut dyn FnMut(&mut [u8])) -> TxDrainAction,
    {
        let nq = self.tx.len();
        if nq == 0 {
            return (0, false);
        }
        let mut total_consumed = 0usize;
        let mut hit_stop = false;
        let start_q = self.tx_cursor % nq;
        self.tx_cursor = (start_q + 1) % nq;

        for offset in 0..nq {
            let q = (start_q + offset) % nq;
            let (drained, stopped) = self.drain_tx_queue_into(q, TX_BATCH_LIMIT, &mut on_frame);
            total_consumed += drained;
            if stopped {
                hit_stop = true;
                break;
            }
        }
        (total_consumed, hit_stop)
    }

    fn drain_tx_queue_into<F>(&mut self, q: usize, limit: usize, on_frame: &mut F) -> (usize, bool)
    where
        F: FnMut(TxFrameMeta, usize, &mut dyn FnMut(&mut [u8])) -> TxDrainAction,
    {
        let qs = self.tx[q];
        if qs.desynced {
            return (0, false);
        }
        let hdr = self.shm.ring_hdr_at(qs.ring_off);
        let ctrl = self.shm.net_ring_ctrl_at(qs.ctrl_off);

        let mut tail = qs.tx_tail;
        let head = hdr.head.load(Ordering::Acquire);
        let avail = head.wrapping_sub(tail);
        if avail == 0 {
            return (0, false);
        }

        if avail > self.cap {
            // Untrusted guest cursor desync (backward rewind or forward overrun): keep private
            // `tx_tail` intact, drop, publish authoritative `tail`, and wait for `reset_all()`.
            self.tx[q].desynced = true;
            ctrl.drops.fetch_add(1, Ordering::Relaxed);
            hdr.tail.store(tail, Ordering::Release);
            return (0, false);
        }

        let to_drain = (avail as usize).min(limit);
        let mut new_arena_tail = qs.last_arena_tail;
        let mut good_packets = 0u64;
        let mut good_bytes = 0u64;
        let mut bad_packets = 0u64;
        let mut consumed = 0usize;
        let mut stopped = false;

        for _ in 0..to_drain {
            let desc = self.read_desc(qs.desc_base_off, tail);

            let data_off = desc.data_off as usize;
            let data_len = desc.data_len as usize;
            let arena_size = qs.arena_size as usize;

            let bounds_ok = data_len >= GH_NET_MIN_FRAME_LEN as usize
                && data_len <= MAX_ACCEPT_FRAME_LEN
                && data_off.checked_add(data_len).is_some_and(|end| end <= arena_size)
                && desc.arena_next < qs.arena_size;

            if !bounds_ok {
                tail = tail.wrapping_add(1);
                consumed += 1;
                bad_packets += 1;
                if desc.arena_next < qs.arena_size {
                    new_arena_tail = desc.arena_next;
                }
                continue;
            }

            let Some(src_ptr) = self.shm.ptr_at(qs.arena_off + data_off, data_len) else {
                tail = tail.wrapping_add(1);
                consumed += 1;
                bad_packets += 1;
                continue;
            };

            let meta = TxFrameMeta {
                flags: desc.flags,
                gso_size: desc.gso_size,
                csum_start: desc.csum_start,
                csum_offset: desc.csum_offset,
            };
            let len = if meta.small_mss() { 0 } else { data_len };
            let mut read_into = |dst: &mut [u8]| {
                debug_assert_eq!(dst.len(), len);
                // SAFETY: `ptr_at` checked the whole frame in the mapped arena.
                unsafe { shm_read_bytes(src_ptr, &mut dst[..len]) };
            };

            match on_frame(meta, len, &mut read_into) {
                TxDrainAction::Consumed => {
                    tail = tail.wrapping_add(1);
                    consumed += 1;
                    new_arena_tail = desc.arena_next;
                    good_packets += 1;
                    good_bytes += data_len as u64;
                }
                TxDrainAction::DropInvalid => {
                    tail = tail.wrapping_add(1);
                    consumed += 1;
                    new_arena_tail = desc.arena_next;
                    bad_packets += 1;
                }
                TxDrainAction::StopBatch => {
                    stopped = true;
                    break;
                }
            }
        }

        if consumed == 0 {
            return (0, stopped);
        }

        self.tx[q].tx_tail = tail;
        self.tx[q].last_arena_tail = new_arena_tail;

        // Publish arena cursor and descriptor tail once per drained batch (output stores only).
        ctrl.arena_tail.store(new_arena_tail, Ordering::Release);
        if good_packets > 0 {
            ctrl.packets.fetch_add(good_packets, Ordering::Relaxed);
            ctrl.bytes.fetch_add(good_bytes, Ordering::Relaxed);
        }
        if bad_packets > 0 {
            ctrl.drops.fetch_add(bad_packets, Ordering::Relaxed);
        }
        hdr.tail.store(tail, Ordering::Release);
        hdr.cons_batches.fetch_add(1, Ordering::Relaxed);

        // Wake guest TX queue ONLY if it marked `prod_sleeping` due to ring/arena pressure.
        if dekker_try_wake(&hdr.prod_sleeping) && irq_try_fire(&hdr.irq_state) {
            hdr.cons_irqs.fetch_add(1, Ordering::Relaxed);
            self.callbacks.raise_msix(qs.msix_vector);
        }

        (consumed, stopped)
    }
}

impl NetRxRings {
    #[inline]
    pub(crate) fn num_queues(&self) -> usize {
        self.rx.len()
    }

    #[inline]
    fn rx_hdr(&self, q: usize) -> &GhRingHdr {
        self.shm.ring_hdr_at(self.rx[q].ring_off)
    }

    /// Writes one `GhNetDesc` atomically into a host-owned RX ring slot before publishing `head`.
    #[inline]
    fn write_desc(&self, desc_base_off: usize, index: u64, desc: GhNetDesc) {
        let slot = (index & self.mask) as usize;
        let off = desc_base_off + slot * size_of::<GhNetDesc>();
        let ptr = self.shm.ptr_at(off, size_of::<GhNetDesc>()).expect("net desc slot within SHM bounds");
        // SAFETY: `off` is within mapped SHM and 8-byte aligned; atomic stores avoid data-race UB
        // even if a hostile guest concurrently touches the slot before `rx_hdr.head` is published.
        unsafe { atomic_write_net_desc(ptr, desc) };
    }

    /// Clears `prod_sleeping` on RX queue `q` when an RX replenish doorbell arrives.
    pub(crate) fn on_rx_replenish(&mut self, q: usize) {
        if q < self.rx.len() {
            dekker_clear_sleeping(&self.rx_hdr(q).prod_sleeping);
            self.rx[q].stalled = false;
        }
    }

    /// Resets host-local RX cursors and bumps epochs on all RX rings.
    pub(crate) fn reset_all(&mut self) {
        for q in 0..self.rx.len() {
            let rx_ring = self.rx[q].ring_off as u32;
            let q_u32 = self.rx[q].q;
            let rx_q = net_rx_queue(q_u32).expect("valid rx queue");
            let next_rx_epoch = self.rx[q].epoch.wrapping_add(1).max(1);
            self.rx[q].epoch = next_rx_epoch;
            self.rx[q].rx_head = 0;
            self.rx[q].arena_head = 0;
            self.rx[q].cached_tail = 0;
            self.rx[q].cached_arena_tail = 0;
            self.rx[q].pending_irqs = 0;
            self.rx[q].pending_bytes = 0;
            self.rx[q].stalled = false;

            init_net_ring_shm(
                &self.shm,
                rx_ring,
                rx_q,
                (GH_BUS_MSIX_NET_RX_BASE as u32 + q_u32) as u16,
                false,
            );
            self.rx_hdr(q).epoch.store(next_rx_epoch, Ordering::Release);
        }
    }

    /// Checks whether RX queue `q` has at least one free descriptor and `frame_len` bytes
    /// available in its circular arena.
    pub(crate) fn can_push_rx(&self, q: usize, frame_len: usize) -> bool {
        let Some(qs) = self.rx.get(q) else {
            return false;
        };
        if frame_len < GH_NET_MIN_FRAME_LEN as usize || frame_len > MAX_ACCEPT_FRAME_LEN {
            return false;
        }
        let Some(aligned) = align_arena_len(frame_len) else {
            return false;
        };
        if qs.rx_head.wrapping_sub(qs.cached_tail) < self.cap
            && alloc_arena_slot(qs.arena_head, qs.cached_arena_tail, qs.arena_size, aligned).is_some()
        {
            return true;
        }
        let hdr = self.shm.ring_hdr_at(qs.ring_off);
        let tail = hdr.tail.load(Ordering::Acquire);
        if qs.rx_head.wrapping_sub(tail) >= self.cap {
            return false;
        }
        let ctrl = self.shm.net_ring_ctrl_at(qs.ctrl_off);
        let arena_tail = ctrl.arena_tail.load(Ordering::Acquire);
        alloc_arena_slot(qs.arena_head, arena_tail, qs.arena_size, aligned).is_some()
    }

    /// Whether RX queue `q` has room for `frame_len`; if not, arms `prod_sleeping` and re-checks.
    pub(crate) fn can_push_rx_queue_or_asks(&self, q: usize, frame_len: usize) -> bool {
        if self.can_push_rx(q, frame_len) {
            return true;
        }
        if q < self.rx.len() {
            dekker_mark_sleeping(&self.rx_hdr(q).prod_sleeping);
        }
        self.can_push_rx(q, frame_len)
    }

    /// Whether some RX queue has room for `frame_len`; if none has, arms `prod_sleeping` and re-checks.
    pub(crate) fn can_push_rx_or_asks(&self, frame_len: usize) -> bool {
        let any = || (0..self.rx.len()).any(|q| self.can_push_rx(q, frame_len));
        if any() {
            return true;
        }
        (0..self.rx.len()).for_each(|q| dekker_mark_sleeping(&self.rx_hdr(q).prod_sleeping));
        any()
    }

    /// Enqueues one Ethernet frame into RX queue `q` with `GH_NET_DESC_F_DATA_VALID` set.
    ///
    /// Returns `Ok(())` on success or `Err(())` if the RX ring or arena is currently full
    /// (in which case Dekker `prod_sleeping` is armed so the guest RX NAPI wakes the host).
    pub(crate) fn push_rx(&mut self, q: usize, frame: &[u8]) -> Result<(), ()> {
        let frame_len = frame.len();
        if q >= self.rx.len() || frame_len < GH_NET_MIN_FRAME_LEN as usize || frame_len > MAX_ACCEPT_FRAME_LEN
        {
            return Err(());
        }
        let aligned = align_arena_len(frame_len).ok_or(())?;

        let qs = self.rx[q];
        let head = qs.rx_head;
        let (data_off, arena_next, wrapped) = if head.wrapping_sub(qs.cached_tail) < self.cap
            && let Some(slot) = alloc_arena_slot(qs.arena_head, qs.cached_arena_tail, qs.arena_size, aligned)
        {
            slot
        } else {
            loop {
                let hdr = self.shm.ring_hdr_at(qs.ring_off);
                let ctrl = self.shm.net_ring_ctrl_at(qs.ctrl_off);
                let tail = hdr.tail.load(Ordering::Acquire);
                let arena_tail = ctrl.arena_tail.load(Ordering::Acquire);
                self.rx[q].cached_tail = tail;
                self.rx[q].cached_arena_tail = arena_tail;
                if head.wrapping_sub(tail) < self.cap
                    && let Some(slot) = alloc_arena_slot(qs.arena_head, arena_tail, qs.arena_size, aligned)
                {
                    break slot;
                }
                self.flush_rx_irq_queue(q);
                let hdr = self.shm.ring_hdr_at(qs.ring_off);
                let ctrl = self.shm.net_ring_ctrl_at(qs.ctrl_off);
                dekker_mark_sleeping(&hdr.prod_sleeping);
                let tail2 = hdr.tail.load(Ordering::Acquire);
                let arena_tail2 = ctrl.arena_tail.load(Ordering::Acquire);
                self.rx[q].cached_tail = tail2;
                self.rx[q].cached_arena_tail = arena_tail2;
                if head.wrapping_sub(tail2) < self.cap
                    && alloc_arena_slot(qs.arena_head, arena_tail2, qs.arena_size, aligned).is_some()
                {
                    dekker_clear_sleeping(&hdr.prod_sleeping);
                    continue;
                }
                hdr.prod_full.fetch_add(1, Ordering::Relaxed);
                self.rx[q].stalled = true;
                return Err(());
            }
        };

        let hdr = self.shm.ring_hdr_at(qs.ring_off);
        let dst_ptr = self.shm.ptr_at(qs.arena_off + data_off as usize, frame_len).ok_or(())?;
        // SAFETY: `ptr_at` checked the whole range. The guest can look even before we publish it.
        unsafe { shm_write_bytes(dst_ptr, frame) };

        let flags = GH_NET_DESC_F_DATA_VALID | if wrapped { GH_NET_DESC_F_WRAPPED } else { 0 };
        let desc =
            GhNetDesc { data_off, data_len: frame_len as u32, arena_next, flags, ..Default::default() };
        self.write_desc(qs.desc_base_off, head, desc);

        let next_head = head.wrapping_add(1);
        self.rx[q].rx_head = next_head;
        self.rx[q].arena_head = arena_next;
        self.rx[q].pending_irqs += 1;
        self.rx[q].pending_bytes += frame_len as u64;
        self.rx[q].stalled = false;
        hdr.head.store(next_head, Ordering::Release);
        if self.rx[q].pending_irqs >= RX_BATCH_LIMIT {
            self.flush_rx_irq_queue(q);
        }
        Ok(())
    }

    /// Returns `true` if any RX queue is currently stalled waiting for guest NAPI drain.
    #[allow(dead_code)]
    pub(crate) fn any_rx_stalled(&self) -> bool {
        self.rx.iter().any(|r| r.stalled)
    }

    /// Raises coalesced RX MSI-X for every queue that accumulated frames in this turn.
    pub(crate) fn flush_rx_irqs(&mut self) {
        for q in 0..self.rx.len() {
            if self.rx[q].pending_irqs > 0 {
                self.flush_rx_irq_queue(q);
            }
        }
    }

    fn flush_rx_irq_queue(&mut self, q: usize) {
        let pkts = self.rx[q].pending_irqs as u64;
        if pkts == 0 {
            return;
        }
        let bytes = self.rx[q].pending_bytes;
        self.rx[q].pending_irqs = 0;
        self.rx[q].pending_bytes = 0;
        let qs = self.rx[q];
        let ctrl = self.shm.net_ring_ctrl_at(qs.ctrl_off);
        ctrl.packets.fetch_add(pkts, Ordering::Relaxed);
        ctrl.bytes.fetch_add(bytes, Ordering::Relaxed);
        let hdr = self.shm.ring_hdr_at(qs.ring_off);
        if irq_try_fire(&hdr.irq_state) {
            hdr.cons_irqs.fetch_add(1, Ordering::Relaxed);
            self.callbacks.raise_msix(qs.msix_vector);
        }
    }

    /// Picks a flow-consistent RX queue index for an outbound Ethernet frame so each TCP
    /// stream stays strictly in order on a single NAPI queue while multi-stream traffic
    /// distributes across queues.
    pub(crate) fn select_rx_queue(&self, frame: &[u8]) -> usize {
        let nq = self.rx.len();
        if nq <= 1 || frame.len() < 34 {
            return 0;
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        match ethertype {
            0x0800 => {
                let ihl = usize::from(frame[14] & 0x0f) * 4;
                let proto = frame[23];
                if ihl < 20 || (proto != 6 && proto != 17) || frame.len() < 14 + ihl + 4 {
                    return 0;
                }
                let src = u32::from_be_bytes([frame[26], frame[27], frame[28], frame[29]]);
                let dst = u32::from_be_bytes([frame[30], frame[31], frame[32], frame[33]]);
                let ports = u32::from_be_bytes([
                    frame[14 + ihl],
                    frame[14 + ihl + 1],
                    frame[14 + ihl + 2],
                    frame[14 + ihl + 3],
                ]);
                ((src ^ dst ^ ports ^ (ports >> 16)) as usize) % nq
            }
            0x86dd => {
                if frame.len() < 14 + 40 + 4 || (frame[20] != 6 && frame[20] != 17) {
                    return 0;
                }
                let src = u32::from_be_bytes([frame[34], frame[35], frame[36], frame[37]]);
                let dst = u32::from_be_bytes([frame[50], frame[51], frame[52], frame[53]]);
                let ports = u32::from_be_bytes([frame[54], frame[55], frame[56], frame[57]]);
                ((src ^ dst ^ ports ^ (ports >> 16)) as usize) % nq
            }
            _ => 0,
        }
    }
}

/// Pure circular arena slot allocator shared conceptually with `guesthouse_net.c`.
///
/// Maintains a strict empty-vs-full invariant: `arena_next` never collides with `arena_tail`
/// on a non-empty ring (`arena_next < arena_tail` whenever behind `arena_tail`), and
/// `arena_next` is always `< arena_size` (wrapping exact-end allocations to `0` iff `arena_tail > 0`).
///
/// Returns `Some((data_off, arena_next, wrapped))` on success.
#[inline]
pub(crate) fn alloc_arena_slot(
    arena_head: u32,
    arena_tail: u32,
    arena_size: u32,
    aligned_len: u32,
) -> Option<(u32, u32, bool)> {
    if aligned_len == 0 || aligned_len >= arena_size || arena_head >= arena_size || arena_tail >= arena_size {
        return None;
    }

    if arena_head >= arena_tail {
        let end = arena_head.checked_add(aligned_len)?;
        if end < arena_size {
            return Some((arena_head, end, false));
        }
        if end == arena_size && arena_tail > 0 {
            return Some((arena_head, 0, false));
        }
        // Wrap to offset 0; strict `<` preserves empty-vs-full distinction.
        if aligned_len < arena_tail {
            return Some((0, aligned_len, true));
        }
        None
    } else {
        let end = arena_head.checked_add(aligned_len)?;
        if end < arena_tail { Some((arena_head, end, false)) } else { None }
    }
}

#[cfg(test)]
mod tests;
