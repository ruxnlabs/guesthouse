// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit and integration tests for `NetService`, BAR 4 SHM rings, GSO, DHCPv4, ARP, and local ICMP.

mod nat;
mod security;

pub(super) use security::prepare_test_engine;

use super::*;
use crate::net::dhcp_dns::{
    DHCP_CLIENT_PORT, DHCP_SERVER_PORT, DNS_IPV4, ETH_HLEN, ETH_P_ARP, ETH_P_IP, ETH_P_IPV6, GUEST_IPV4,
    GW_IPV4, GW_MAC, IPPROTO_ICMP, IPPROTO_TCP, MASK_IPV4, build_ipv4_icmp_frame, build_ipv4_udp_frame,
};
use crate::net::ring::{TxDrainAction, TxFrameMeta, align_arena_len, alloc_arena_slot, segment_gso_frame};
use crate::{NetGuestFwd, RaiseMsixHandler};
use guesthouse_bus_proto::{
    GH_NET_DESC_F_DATA_VALID, GH_NET_DESC_F_GSO_TCPV4, GH_NET_DESC_F_GSO_TCPV6, GH_NET_DESC_F_WRAPPED,
    GH_NET_RING_CTRL_OFF, GH_NET_RING_DESC_OFF, GhNetDesc, GhNetHeader, GhNetRingCtrl, GhRingHdr,
};
use std::mem::size_of;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile,
};

pub(super) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = PathBuf::from(format!(
            "/tmp/knet_{}_{}_{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        // Nothing is ever put there on Windows, where a section has no file.
        #[cfg(unix)]
        {
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).expect("create temp dir");
        }
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(unix)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Guest-side SHM view simulating the Linux `guesthouse_net.ko` ring consumer/producer.
struct GuestShm {
    ptr: *mut u8,
    #[cfg(unix)]
    len: usize,
    num_queues: usize,
    tx_arena_head: [u32; 4],
}

impl GuestShm {
    fn map(fd: RawFd) -> Self {
        let len = GH_BUS_BAR4_NET_SIZE as usize;
        #[cfg(unix)]
        // SAFETY: mapping our anonymous net SHM fd for test verification.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        #[cfg(unix)]
        assert_ne!(ptr, libc::MAP_FAILED);
        #[cfg(windows)]
        // SAFETY: Windows picks the address, and checks the section and its size.
        let ptr = unsafe { MapViewOfFile(fd.handle(), FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, len) }.Value;
        #[cfg(windows)]
        assert!(!ptr.is_null());
        let hdr = unsafe { &*ptr.cast::<GhNetHeader>() };
        assert_eq!(hdr.magic.load(Ordering::Acquire), GH_NET_MAGIC);
        let nq = usize::from(hdr.num_queues.load(Ordering::Acquire));
        Self {
            ptr: ptr.cast(),
            #[cfg(unix)]
            len,
            num_queues: nq,
            tx_arena_head: [0; 4],
        }
    }

    fn hdr(&self) -> &GhNetHeader {
        unsafe { &*self.ptr.cast::<GhNetHeader>() }
    }

    fn ring_hdr(&self, off: u32) -> &GhRingHdr {
        unsafe { &*self.ptr.add(off as usize).cast::<GhRingHdr>() }
    }

    fn ring_ctrl(&self, ring_off: u32) -> &GhNetRingCtrl {
        unsafe { &*self.ptr.add((ring_off + GH_NET_RING_CTRL_OFF) as usize).cast::<GhNetRingCtrl>() }
    }

    fn send_tx(&mut self, svc: &NetService, q: usize, frame: &[u8], flags: u16, gso_size: u16) -> bool {
        let tx_ring_off = self.hdr().tx_ring_off[q].load(Ordering::Relaxed);
        let tx_arena_off = self.hdr().tx_arena_off[q].load(Ordering::Relaxed);
        let arena_size = self.hdr().tx_arena_size.load(Ordering::Relaxed);
        let cap = u64::from(GH_NET_RING_ENTRIES);
        let mask = cap - 1;

        let head = self.ring_hdr(tx_ring_off).head.load(Ordering::Relaxed);
        let tail = self.ring_hdr(tx_ring_off).tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= cap {
            return false;
        }
        let aligned = align_arena_len(frame.len()).unwrap();
        let arena_tail = self.ring_ctrl(tx_ring_off).arena_tail.load(Ordering::Acquire);
        let Some((data_off, arena_next, wrapped)) =
            alloc_arena_slot(self.tx_arena_head[q], arena_tail, arena_size, aligned)
        else {
            return false;
        };

        unsafe {
            std::ptr::copy_nonoverlapping(
                frame.as_ptr(),
                self.ptr.add((tx_arena_off + data_off) as usize),
                frame.len(),
            );
        }
        let desc = GhNetDesc {
            data_off,
            data_len: frame.len() as u32,
            arena_next,
            flags: flags | if wrapped { GH_NET_DESC_F_WRAPPED } else { 0 },
            hdr_len: 0,
            csum_start: 0,
            csum_offset: 0,
            gso_size,
            _pad: 0,
            _reserved: 0,
        };
        let slot = (head & mask) as usize;
        let desc_off = (tx_ring_off + GH_NET_RING_DESC_OFF) as usize + slot * size_of::<GhNetDesc>();
        unsafe {
            std::ptr::write_volatile(self.ptr.add(desc_off).cast::<GhNetDesc>(), desc);
        }
        self.tx_arena_head[q] = arena_next;
        let ring = self.ring_hdr(tx_ring_off);
        ring.head.store(head.wrapping_add(1), Ordering::Release);
        std::sync::atomic::fence(Ordering::SeqCst);
        if ring.cons_sleeping.load(Ordering::Acquire) != 0 {
            svc.kick_doorbell(q as u32);
        }
        true
    }

    fn try_recv_rx(&self, svc: &NetService) -> Option<(usize, Vec<u8>, u16)> {
        let hdr = self.hdr();
        let arena_size = hdr.rx_arena_size.load(Ordering::Relaxed);
        let mask = u64::from(GH_NET_RING_ENTRIES) - 1;

        for q in 0..self.num_queues {
            let rx_ring_off = hdr.rx_ring_off[q].load(Ordering::Relaxed);
            let rx_arena_off = hdr.rx_arena_off[q].load(Ordering::Relaxed);
            let ring = self.ring_hdr(rx_ring_off);
            let ctrl = self.ring_ctrl(rx_ring_off);

            let tail = ring.tail.load(Ordering::Relaxed);
            let head = ring.head.load(Ordering::Acquire);
            if head == tail {
                continue;
            }
            let slot = (tail & mask) as usize;
            let desc_off = (rx_ring_off + GH_NET_RING_DESC_OFF) as usize + slot * size_of::<GhNetDesc>();
            let desc = unsafe { std::ptr::read_volatile(self.ptr.add(desc_off).cast::<GhNetDesc>()) };
            assert!(desc.data_off + desc.data_len <= arena_size);
            let mut out = vec![0u8; desc.data_len as usize];
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.ptr.add((rx_arena_off + desc.data_off) as usize),
                    out.as_mut_ptr(),
                    desc.data_len as usize,
                );
            }
            ctrl.arena_tail.store(desc.arena_next, Ordering::Release);
            ring.tail.store(tail.wrapping_add(1), Ordering::Release);
            std::sync::atomic::fence(Ordering::SeqCst);
            if ring.prod_sleeping.load(Ordering::Acquire) != 0 {
                svc.kick_doorbell((4 + q) as u32);
            }
            return Some((q, out, desc.flags));
        }
        None
    }

    fn recv_rx_timeout(&self, svc: &NetService, timeout: Duration) -> Option<(usize, Vec<u8>, u16)> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(pkt) = self.try_recv_rx(svc) {
                return Some(pkt);
            }
            thread::sleep(Duration::from_millis(1));
        }
        None
    }
}

impl Drop for GuestShm {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::munmap(self.ptr.cast(), self.len)
        };
        #[cfg(windows)]
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ptr.cast() })
        };
    }
}

fn make_callbacks(rx_irqs: Arc<AtomicU64>) -> Arc<HostCallbacks> {
    Arc::new(HostCallbacks {
        raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
            if (u32::from(GH_BUS_MSIX_NET_RX_BASE)..u32::from(GH_BUS_MSIX_NET_TX_BASE)).contains(&vec) {
                rx_irqs.fetch_add(1, Ordering::Relaxed);
            }
        })),
        clock_offset: crate::ClockOffsetHandler::None,
    })
}

/// A frame is in the ring before its interrupt is sent, and a test that keeps looking there can be the first.
pub(super) fn came_with_an_interrupt(rx_irqs: &AtomicU64) {
    let end = Instant::now() + Duration::from_secs(5);
    while rx_irqs.load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < end, "the frames came without an interrupt");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn ring_wraparound_and_malformed_bounds() {
    // 1. Pure circular arena wrap-around & empty-vs-full invariant tests
    let size = 1024u32;
    assert_eq!(alloc_arena_slot(0, 0, size, 256), Some((0, 256, false)));
    assert_eq!(alloc_arena_slot(768, 0, size, 256), None); // exact-end requires tail > 0
    assert_eq!(alloc_arena_slot(768, 64, size, 256), Some((768, 0, false)));
    assert_eq!(alloc_arena_slot(896, 256, size, 192), Some((0, 192, true))); // wrap
    assert_eq!(alloc_arena_slot(896, 192, size, 192), None); // strict < prevents collision
    assert_eq!(alloc_arena_slot(128, 256, size, 128), None); // strict < behind tail
    assert_eq!(alloc_arena_slot(128, 320, size, 128), Some((128, 256, false)));

    // 2. Malformed guest descriptors in SHM are dropped cleanly without panicking
    let dir = TempDir::new("ring_malformed");
    let shm = Arc::new(
        ShmRegion::create_anonymous_unlinked(dir.path(), "net-ring-test", GH_BUS_BAR4_NET_SIZE as usize)
            .unwrap(),
    );
    shm.zero_range(0, (GH_BUS_PAGE_SIZE + 8 * GH_NET_RING_REGION_SIZE) as usize);
    let arena_size = net_arena_size_for_queues(2).unwrap();
    for q in 0..2u32 {
        init_net_ring(&shm, net_tx_ring_offset(q).unwrap(), q, 20 + q as u16, true);
        init_net_ring(&shm, net_rx_ring_offset(q).unwrap(), 4 + q, 16 + q as u16, false);
    }
    let mut rings = NetRingSet::new(Arc::clone(&shm), Arc::new(HostCallbacks::default()), 2, arena_size);

    let tx0_off = net_tx_ring_offset(0).unwrap();
    let tx0_hdr = shm.ring_hdr_at(tx0_off as usize);
    let tx0_ctrl = shm.net_ring_ctrl_at((tx0_off + GH_NET_RING_CTRL_OFF) as usize);

    let bad_descs = [
        // OOB data_off + data_len
        GhNetDesc { data_off: arena_size - 32, data_len: 128, arena_next: 64, ..Default::default() },
        // Too short (< 14 B)
        GhNetDesc { data_off: 0, data_len: 8, arena_next: 64, ..Default::default() },
        // OOB arena_next
        GhNetDesc { data_off: 0, data_len: 64, arena_next: arena_size + 64, ..Default::default() },
    ];
    for (i, d) in bad_descs.iter().enumerate() {
        let slot_off = (tx0_off + GH_NET_RING_DESC_OFF) as usize + i * size_of::<GhNetDesc>();
        let ptr = shm.ptr_at(slot_off, size_of::<GhNetDesc>()).unwrap();
        unsafe { std::ptr::write_volatile(ptr.cast::<GhNetDesc>(), *d) };
    }
    tx0_hdr.head.store(bad_descs.len() as u64, Ordering::Release);

    let mut scratch = Vec::new();
    let mut seen = 0usize;
    let (drained, stopped) = rings.drain_tx(&mut scratch, |_, _| {
        seen += 1;
        TxDrainAction::Consumed
    });
    assert_eq!(drained, 3);
    assert!(!stopped);
    assert_eq!(seen, 0);
    assert_eq!(tx0_ctrl.drops.load(Ordering::Acquire), 3);
    assert_eq!(tx0_hdr.tail.load(Ordering::Acquire), 3);
}

#[test]
fn ring_tx_and_rx_copy_all_alignments_under_concurrent_shm_mutation() {
    use std::sync::atomic::{AtomicBool, AtomicU8};
    use std::thread;

    let dir = TempDir::new("ring_atomic_copy");
    let shm = Arc::new(
        ShmRegion::create_anonymous_unlinked(dir.path(), "bus-net", GH_BUS_BAR4_NET_SIZE as usize).unwrap(),
    );
    let arena_size = net_arena_size_for_queues(1).unwrap();
    init_net_ring(&shm, net_tx_ring_offset(0).unwrap(), 0, 20, true);
    init_net_ring(&shm, net_rx_ring_offset(0).unwrap(), 4, 16, false);
    let (mut tx, mut rx) =
        NetRingSet::new(Arc::clone(&shm), Arc::new(HostCallbacks::default()), 1, arena_size).into_parts();

    let tx0_off = net_tx_ring_offset(0).unwrap();
    let tx0_hdr = shm.ring_hdr_at(tx0_off as usize);
    let rx0_off = net_rx_ring_offset(0).unwrap();
    let rx0_hdr = shm.ring_hdr_at(rx0_off as usize);
    let rx0_ctrl = shm.net_ring_ctrl_at((rx0_off + GH_NET_RING_CTRL_OFF) as usize);

    // Exercise prologue, 32-byte unrolled body, 8-byte tail, and epilogue at odd offsets/lengths.
    let mut scratch = Vec::new();
    let mut tx_head = 0u64;
    for (idx, &len) in
        [14usize, 15, 16, 23, 31, 32, 33, 47, 63, 64, 65, 95, 129, 1500, 4097].iter().enumerate()
    {
        let payload: Vec<u8> = (0..len).map(|i| ((i * 13 + idx * 7) & 0xff) as u8).collect();
        let data_off = (idx % 8) as u32;
        let arena_next = align_arena_len(data_off as usize + len).unwrap();
        let ptr = shm.ptr_at(GH_NET_ARENAS_BASE_OFF as usize + data_off as usize, len).unwrap();
        // SAFETY: `ptr` lies within the mapped TX arena for `len` bytes.
        unsafe { crate::shm::shm_write_bytes(ptr, &payload) };
        let desc = GhNetDesc {
            data_off,
            data_len: len as u32,
            arena_next,
            flags: GH_NET_DESC_F_DATA_VALID,
            ..Default::default()
        };
        let slot = (tx_head & (u64::from(GH_NET_RING_ENTRIES) - 1)) as usize;
        let dptr = shm
            .ptr_at(
                (tx0_off + GH_NET_RING_DESC_OFF) as usize + slot * size_of::<GhNetDesc>(),
                size_of::<GhNetDesc>(),
            )
            .unwrap();
        // SAFETY: aligned descriptor slot within TX ring.
        unsafe { std::ptr::write_volatile(dptr.cast::<GhNetDesc>(), desc) };
        tx_head += 1;
        tx0_hdr.head.store(tx_head, Ordering::Release);

        let mut got = Vec::new();
        let (drained, _) = tx.drain_tx(&mut scratch, |frame, _| {
            got.extend_from_slice(frame);
            TxDrainAction::Consumed
        });
        assert_eq!(drained, 1);
        assert_eq!(got, payload, "TX mismatch for len={len} off={data_off}");

        // Round-trip through RX ring and read back atomically.
        rx.push_rx(0, &payload).unwrap();
        let h = rx0_hdr.head.load(Ordering::Acquire);
        let rslot = ((h - 1) & (u64::from(GH_NET_RING_ENTRIES) - 1)) as usize;
        let rdptr = shm
            .ptr_at(
                (rx0_off + GH_NET_RING_DESC_OFF) as usize + rslot * size_of::<GhNetDesc>(),
                size_of::<GhNetDesc>(),
            )
            .unwrap();
        // SAFETY: aligned descriptor slot within RX ring.
        let rdesc = unsafe { std::ptr::read_volatile(rdptr.cast::<GhNetDesc>()) };
        let mut back = vec![0u8; rdesc.data_len as usize];
        let rx_arena = GH_NET_ARENAS_BASE_OFF as usize + arena_size as usize;
        let rptr = shm.ptr_at(rx_arena + rdesc.data_off as usize, back.len()).unwrap();
        // SAFETY: `rptr` covers `back.len()` bytes inside the RX arena.
        unsafe { crate::shm::shm_read_bytes(rptr, &mut back) };
        assert_eq!(back, payload, "RX mismatch for len={len}");
        rx0_hdr.tail.store(h, Ordering::Release);
        rx0_ctrl.arena_tail.store(rdesc.arena_next, Ordering::Release);
    }

    // Concurrent guest mutation of the TX arena during drain_tx uses atomic accesses throughout.
    let stop = Arc::new(AtomicBool::new(false));
    let mut_stop = Arc::clone(&stop);
    let mut_shm = Arc::clone(&shm);
    let mutator = thread::spawn(move || {
        let ptr = mut_shm.ptr_at(GH_NET_ARENAS_BASE_OFF as usize, 256).unwrap();
        let mut v = 0u8;
        while !mut_stop.load(Ordering::Relaxed) {
            for i in 0..256 {
                // SAFETY: `ptr + i` is within the live mapped TX arena.
                unsafe { AtomicU8::from_ptr(ptr.add(i)).store(v, Ordering::Relaxed) };
            }
            v = v.wrapping_add(1);
        }
    });
    for _ in 0..128 {
        let slot = (tx_head & (u64::from(GH_NET_RING_ENTRIES) - 1)) as usize;
        let dptr = shm
            .ptr_at(
                (tx0_off + GH_NET_RING_DESC_OFF) as usize + slot * size_of::<GhNetDesc>(),
                size_of::<GhNetDesc>(),
            )
            .unwrap();
        let desc = GhNetDesc {
            data_off: 3,
            data_len: 197,
            arena_next: 256,
            flags: GH_NET_DESC_F_DATA_VALID,
            ..Default::default()
        };
        // SAFETY: aligned descriptor slot within TX ring.
        unsafe { std::ptr::write_volatile(dptr.cast::<GhNetDesc>(), desc) };
        tx_head += 1;
        tx0_hdr.head.store(tx_head, Ordering::Release);
        let (drained, _) = tx.drain_tx(&mut scratch, |frame, _| {
            assert_eq!(frame.len(), 197);
            TxDrainAction::Consumed
        });
        assert_eq!(drained, 1);
    }
    stop.store(true, Ordering::Relaxed);
    mutator.join().unwrap();
}

#[test]
fn gso_tcpv4_and_tcpv6_segmentation() {
    // Build a 3500-byte TCPv4 GSO super-frame (14 Eth + 20 IP + 20 TCP + 3446 payload), MSS = 1000
    let payload_len = 3446usize;
    let mut v4 = vec![0u8; 54 + payload_len];
    v4[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
    v4[14] = 0x45;
    v4[18..20].copy_from_slice(&100u16.to_be_bytes()); // IP id = 100
    v4[23] = IPPROTO_TCP;
    v4[34 + 4..34 + 8].copy_from_slice(&10_000u32.to_be_bytes()); // seq = 10000
    v4[34 + 12] = 0x50; // TCP hdr len = 20
    v4[34 + 13] = 0x80 | 0x10 | 0x08 | 0x01; // CWR | ACK | PSH | FIN
    for (i, b) in v4[54..].iter_mut().enumerate() {
        *b = (i & 0xff) as u8;
    }

    let mut seg_buf = Vec::new();
    let mut segs: Vec<Vec<u8>> = Vec::new();
    let n4 = segment_gso_frame(
        &v4,
        TxFrameMeta { flags: GH_NET_DESC_F_GSO_TCPV4, gso_size: 1000, ..Default::default() },
        &mut seg_buf,
        |s| segs.push(s.to_vec()),
    )
    .expect("valid IPv4 GSO");
    assert_eq!(n4, 4);
    assert_eq!(segs.len(), 4);
    assert_eq!(segs[0].len(), 54 + 1000);
    assert_eq!(segs[3].len(), 54 + 446);
    assert_eq!(u16::from_be_bytes([segs[0][18], segs[0][19]]), 100);
    assert_eq!(u16::from_be_bytes([segs[3][18], segs[3][19]]), 103);
    assert_eq!(u32::from_be_bytes([segs[0][38], segs[0][39], segs[0][40], segs[0][41]]), 10_000);
    assert_eq!(u32::from_be_bytes([segs[2][38], segs[2][39], segs[2][40], segs[2][41]]), 12_000);
    // CWR only on first segment; PSH|FIN only on last segment
    assert_eq!(segs[0][47], 0x80 | 0x10);
    assert_eq!(segs[1][47], 0x10);
    assert_eq!(segs[3][47], 0x10 | 0x08 | 0x01);

    // IPv6 GSO: 14 Eth + 40 IPv6 + 20 TCP + 2500 payload, MSS = 1200 -> 3 segments
    let mut v6 = vec![0u8; 74 + 2500];
    v6[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());
    v6[14] = 0x60;
    v6[20] = IPPROTO_TCP;
    v6[54 + 4..54 + 8].copy_from_slice(&5000u32.to_be_bytes());
    v6[54 + 12] = 0x50;
    v6[54 + 13] = 0x18; // ACK | PSH
    let mut segs6: Vec<Vec<u8>> = Vec::new();
    let n6 = segment_gso_frame(
        &v6,
        TxFrameMeta { flags: GH_NET_DESC_F_GSO_TCPV6, gso_size: 1200, ..Default::default() },
        &mut seg_buf,
        |s| segs6.push(s.to_vec()),
    )
    .expect("valid IPv6 GSO");
    assert_eq!(n6, 3);
    assert_eq!(segs6.len(), 3);
    assert_eq!(u16::from_be_bytes([segs6[0][18], segs6[0][19]]), 1220);
    assert_eq!(u16::from_be_bytes([segs6[2][18], segs6[2][19]]), 120);
    assert_eq!(segs6[0][67], 0x10);
    assert_eq!(segs6[2][67], 0x18);
}

#[test]
fn dhcpv4_discover_offer_request_ack_with_mtu() {
    let dir = TempDir::new("dhcp");
    let rx_irqs = Arc::new(AtomicU64::new(0));
    let cfg = NetConfig::default();
    let guest_mac = EthernetAddress(cfg.mac);
    let svc = NetService::start(dir.path(), &cfg, make_callbacks(Arc::clone(&rx_irqs))).unwrap();
    let mut shm = GuestShm::map(svc.shm_fd());

    let build_dhcp = |msg_type: u8, xid: [u8; 4]| -> Vec<u8> {
        let mut p = vec![0u8; 250];
        p[0] = 1; // BOOTREQUEST
        p[1] = 1;
        p[2] = 6;
        p[4..8].copy_from_slice(&xid);
        p[28..34].copy_from_slice(&guest_mac.0);
        p[236..240].copy_from_slice(&[0x63, 0x82, 0x53, 0x63]);
        p[240] = 53;
        p[241] = 1;
        p[242] = msg_type;
        p[243] = 255;
        build_ipv4_udp_frame(
            guest_mac,
            EthernetAddress::BROADCAST,
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::BROADCAST,
            DHCP_CLIENT_PORT,
            DHCP_SERVER_PORT,
            1,
            &p,
        )
        .unwrap()
    };

    // 1. DHCPDISCOVER -> DHCPOFFER
    assert!(shm.send_tx(&svc, 0, &build_dhcp(1, [0x11, 0x22, 0x33, 0x44]), 0, 0));
    let (_, offer, flags) = shm.recv_rx_timeout(&svc, Duration::from_secs(2)).expect("expected DHCPOFFER");
    assert_ne!(flags & GH_NET_DESC_F_DATA_VALID, 0);
    came_with_an_interrupt(&rx_irqs);

    let dhcp = &offer[ETH_HLEN + 20 + 8..];
    assert_eq!(dhcp[0], 2); // BOOTREPLY
    assert_eq!(&dhcp[4..8], &[0x11, 0x22, 0x33, 0x44]);
    assert_eq!(&dhcp[16..20], &GUEST_IPV4.octets());
    assert_eq!(&dhcp[20..24], &GW_IPV4.octets());

    // Parse DHCP options from OFFER
    let mut saw_type = None;
    let mut saw_router = None;
    let mut saw_dns = None;
    let mut saw_mask = None;
    let mut saw_mtu = None;
    let mut pos = 240;
    while pos < dhcp.len() {
        let code = dhcp[pos];
        pos += 1;
        if code == 255 {
            break;
        }
        if code == 0 {
            continue;
        }
        let len = usize::from(dhcp[pos]);
        pos += 1;
        let val = &dhcp[pos..pos + len];
        match code {
            53 => saw_type = Some(val[0]),
            1 => saw_mask = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            3 => saw_router = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            6 => saw_dns = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            26 => saw_mtu = Some(u16::from_be_bytes([val[0], val[1]])),
            _ => {}
        }
        pos += len;
    }
    assert_eq!(saw_type, Some(2)); // DHCPOFFER
    assert_eq!(saw_mask, Some(MASK_IPV4));
    assert_eq!(saw_router, Some(GW_IPV4));
    assert_eq!(saw_dns, Some(DNS_IPV4));
    assert_eq!(saw_mtu, Some(GH_NET_DEFAULT_MTU as u16));

    // 2. DHCPREQUEST -> DHCPACK
    assert!(shm.send_tx(&svc, 0, &build_dhcp(3, [0xaa, 0xbb, 0xcc, 0xdd]), 0, 0));
    let (_, ack, _) = shm.recv_rx_timeout(&svc, Duration::from_secs(2)).expect("expected DHCPACK");
    let dhcp_ack = &ack[ETH_HLEN + 20 + 8..];
    assert_eq!(&dhcp_ack[4..8], &[0xaa, 0xbb, 0xcc, 0xdd]);
    assert_eq!(&dhcp_ack[16..20], &GUEST_IPV4.octets());
    assert_eq!(dhcp_ack[240], 53);
    assert_eq!(dhcp_ack[242], 5); // DHCPACK
}

#[test]
fn arp_dad_and_local_icmp_ping() {
    let dir = TempDir::new("arp_icmp");
    let guest_fwd_ip = Ipv4Addr::new(10, 0, 2, 4);
    let cfg = NetConfig {
        guest_fwds: vec![NetGuestFwd {
            guest_ipv4: u32::from(guest_fwd_ip),
            guest_port: 80,
            unix_path: dir.path().join("share.sock"),
        }],
        ..NetConfig::default()
    };
    let guest_mac = EthernetAddress(cfg.mac);
    let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
    let mut shm = GuestShm::map(svc.shm_fd());

    let make_arp_req = |spa: Ipv4Addr, tpa: Ipv4Addr| -> [u8; 42] {
        let mut f = [0u8; 42];
        f[0..6].copy_from_slice(&[0xff; 6]);
        f[6..12].copy_from_slice(&guest_mac.0);
        f[12..14].copy_from_slice(&ETH_P_ARP.to_be_bytes());
        f[14..16].copy_from_slice(&1u16.to_be_bytes());
        f[16..18].copy_from_slice(&ETH_P_IP.to_be_bytes());
        f[18] = 6;
        f[19] = 4;
        f[20..22].copy_from_slice(&1u16.to_be_bytes());
        f[22..28].copy_from_slice(&guest_mac.0);
        f[28..32].copy_from_slice(&spa.octets());
        f[38..42].copy_from_slice(&tpa.octets());
        f
    };

    // ARP for 10.0.2.2, 10.0.2.3, and guestfwd 10.0.2.4 -> reply GW_MAC
    for target in [GW_IPV4, DNS_IPV4, guest_fwd_ip] {
        assert!(shm.send_tx(&svc, 0, &make_arp_req(GUEST_IPV4, target), 0, 0));
        let (_, reply, _) = shm.recv_rx_timeout(&svc, Duration::from_secs(2)).expect("expected ARP reply");
        assert_eq!(u16::from_be_bytes([reply[12], reply[13]]), ETH_P_ARP);
        assert_eq!(&reply[22..28], &GW_MAC.0);
        assert_eq!(&reply[28..32], &target.octets());
    }

    // ARP DAD probe for guest's own IP 10.0.2.15 -> MUST NOT reply!
    assert!(shm.send_tx(&svc, 0, &make_arp_req(Ipv4Addr::UNSPECIFIED, GUEST_IPV4), 0, 0));
    assert!(shm.recv_rx_timeout(&svc, Duration::from_millis(80)).is_none());

    // Local ICMPv4 Echo Request to 10.0.2.2 -> Echo Reply!
    let mut echo = vec![0u8; 16];
    echo[0] = 8; // Echo Request
    echo[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
    echo[6..8].copy_from_slice(&1u16.to_be_bytes());
    echo[8..16].copy_from_slice(b"bus-ping");
    let ping_frame = build_ipv4_icmp_frame(guest_mac, GW_MAC, GUEST_IPV4, GW_IPV4, 7, 0, &echo).unwrap();
    assert!(shm.send_tx(&svc, 0, &ping_frame, 0, 0));
    let (_, pong, _) = shm.recv_rx_timeout(&svc, Duration::from_secs(2)).expect("expected ICMP echo reply");
    assert_eq!(pong[ETH_HLEN + 9], IPPROTO_ICMP);
    assert_eq!(pong[ETH_HLEN + 20], 0); // Echo Reply
    assert_eq!(&pong[ETH_HLEN + 28..ETH_HLEN + 36], b"bus-ping");
}

#[test]
fn ring_copies_use_the_shared_memory_accessors_in_both_directions() {
    let dir = TempDir::new("copies");
    let (shm, _, _, arena) = prepare_test_engine(&dir, 1);
    let callbacks = Arc::new(HostCallbacks::default());
    let (mut tx, mut rx) = NetRingSet::new(shm.clone(), callbacks, 1, arena).into_parts();
    let ring = net_tx_ring_offset(0).unwrap();
    let mut scratch = Vec::new();

    let mut dst = GH_NET_ARENAS_BASE_OFF + arena;
    for (slot, len) in [1514, 17, 64, 197, 1499, 37, 1024, 65].into_iter().enumerate() {
        let data: Vec<u8> = (0..len).map(|i| (i + slot) as u8).collect();
        let start = GH_NET_ARENAS_BASE_OFF as usize + slot;
        let from = shm.ptr_at(start, len).unwrap();
        let desc = GhNetDesc { data_off: slot as u32, data_len: len as u32, ..Default::default() };
        let at = (ring + GH_NET_RING_DESC_OFF) as usize + slot * size_of::<GhNetDesc>();
        let entry = shm.ptr_at(at, size_of::<GhNetDesc>()).unwrap();
        // SAFETY: both ranges are checked, the descriptor is aligned and the guest owns both.
        unsafe {
            crate::shm::shm_write_bytes(from, &data);
            std::ptr::write_volatile(entry.cast::<GhNetDesc>(), desc);
        }
        shm.ring_hdr_at(ring as usize).head.store(slot as u64 + 1, Ordering::Release);
        ShmRegion::take_copy_counts();
        let (taken, _) = tx.drain_tx(&mut scratch, |frame, _| {
            assert_eq!(frame, data);
            rx.push_rx(0, frame).unwrap();
            TxDrainAction::Consumed
        });
        assert_eq!(taken, 1);
        assert_eq!(ShmRegion::take_copy_counts(), (len, len));

        let to = shm.ptr_at(dst as usize, len).unwrap();
        let mut received = vec![0; len];
        // SAFETY: the receive buffer is mapped for the whole frame.
        unsafe { crate::shm::shm_read_bytes(to, &mut received) };
        assert_eq!(received, data);
        dst += align_arena_len(len).unwrap();
    }
}
