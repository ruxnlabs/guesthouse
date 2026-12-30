// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared Ethernet bridge for Darwin vmnet, Linux TAP and a port of Hyper-V's switch.
//! Bypasses `smoltcp` NAT entirely and relays raw Ethernet frames directly between
//! the BAR 4 SHM packet rings (`NetTxRings` / `NetRxRings`) and the physical LAN
//! interface. GSO/TSO super-frames are segmented in software and L3/L4 checksums
//! are completed for offloaded descriptors before transmission.

use super::dhcp_dns::{
    ETH_HLEN, ETH_P_IP, ETH_P_IPV6, IPPROTO_ICMPV6, IPPROTO_TCP, IPPROTO_UDP, checksum_add, checksum_finish,
    internet_checksum, ipv6_pseudo_checksum, udp_v4_checksum,
};
use super::nat::NetStats;
use super::ring::{
    MAX_ACCEPT_FRAME_LEN, MAX_BATCH_SEGMENTS, NetRingSet, NetRxRings, NetTxRings, RX_BATCH_LIMIT,
    TxDrainAction, segment_gso_frame, validate_gso_segment_count,
};
use crate::fd::RawFd;
use crate::os_poll::Poller;
use crate::shm::{Doorbell, PipePair};
use guesthouse_bus_proto::{
    GH_NET_DESC_F_GSO_TCPV4, GH_NET_DESC_F_GSO_TCPV6, GH_NET_DESC_F_NEEDS_CSUM, GH_NET_MAX_DOORBELL_QUEUES,
    GH_NET_MIN_FRAME_LEN, GH_NET_RX_QUEUE_BASE,
};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::ops::Range;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const TAG_STOP: usize = 1;
const TAG_BACKEND: usize = 2;
const TAG_BACKEND_WRITE: usize = 3;
const TAG_DB_BASE: usize = 16; // 16..24 map to queue_id 0..8

const ETH_P_8021Q: u16 = 0x8100;
const ETH_P_8021AD: u16 = 0x88a8;
const IPV6_NEXT_HOP_BY_HOP: u8 = 0;
const IPV6_NEXT_ROUTING: u8 = 43;
const IPV6_NEXT_FRAGMENT: u8 = 44;
const IPV6_NEXT_DEST_OPTS: u8 = 60;

pub(super) const MIN_RX_BUF_LEN: usize = 2048;

/// Maximum number of Ethernet frames buffered per TX `write_packets_batch` flush.
const TX_WRITE_BATCH_LIMIT: usize = 64;

/// Nonblocking layer-2 packet source and sink for a bridged network helper.
pub trait BridgedBackend: Send + 'static {
    fn wake_fd(&self) -> RawFd;
    /// Optional descriptor polled for write readiness (`EPOLLOUT`/`EVFILT_WRITE`) while TX frames
    /// wait after `WouldBlock`. Backends that signal TX readiness on `wake_fd` or rely on a
    /// bounded timer return `None`.
    fn write_wake_fd(&self) -> Option<RawFd> {
        None
    }
    fn drain_wake(&self);
    fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>>;
    fn write_packet(&mut self, frame: &[u8]) -> io::Result<()>;

    /// Reads up to `lengths.len()` packets into contiguous `slot_len`-byte slots in `buf`,
    /// recording each received frame's byte length in `lengths[i]` and returning the number of
    /// packets received (`0` when no packets are ready).
    ///
    /// Returning fewer than `lengths.len()` packets indicates that no further packets are
    /// immediately available without blocking.
    fn read_packets_batch(
        &mut self,
        buf: &mut [u8],
        slot_len: usize,
        lengths: &mut [usize],
    ) -> io::Result<usize> {
        if slot_len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "batch slot_len must be non-zero"));
        }
        let mut read = 0usize;
        for len_out in lengths.iter_mut() {
            let start = read * slot_len;
            let Some(slot) = buf.get_mut(start..start + slot_len) else {
                break;
            };
            match self.read_packet(slot) {
                Ok(Some(n)) => {
                    *len_out = n;
                    read += 1;
                }
                Ok(None) => break,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => {
                    if read > 0 {
                        break;
                    }
                    return Err(err);
                }
            }
        }
        Ok(read)
    }

    /// Writes a batch of Ethernet frames, returning the number of leading frames accepted
    /// (`<= frames.len()`). Backends may return a partial count on short writes or transient
    /// buffer exhaustion.
    fn write_packets_batch(&mut self, frames: &[&[u8]]) -> io::Result<usize> {
        let mut written = 0usize;
        for frame in frames {
            match self.write_packet(frame) {
                Ok(()) => written += 1,
                Err(_) if written > 0 => return Ok(written),
                Err(err) => return Err(err),
            }
        }
        Ok(written)
    }

    fn max_packet_size(&self) -> usize;
    fn mtu(&self) -> u32;
    /// Whether nothing will come from it any more, which ends the engine.
    fn gone(&self) -> bool {
        false
    }
}

/// Contiguous reusable TX batch buffer holding frames packed for a single
/// [`BridgedBackend::write_packets_batch`] call, allowing in-place L3/L4 checksum completion
/// with zero extra frame copies.
struct TxBatchBuf {
    data: Vec<u8>,
    used: usize,
    ranges: Vec<Range<usize>>,
}

impl TxBatchBuf {
    fn with_capacity(frame_hint: usize) -> Self {
        Self {
            data: Vec::with_capacity(frame_hint.saturating_mul(TX_WRITE_BATCH_LIMIT)),
            used: 0,
            ranges: Vec::with_capacity(TX_WRITE_BATCH_LIMIT),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.ranges.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    #[inline]
    fn clear(&mut self) {
        self.used = 0;
        self.ranges.clear();
    }

    fn discard_prefix(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        if count >= self.ranges.len() {
            self.clear();
            return;
        }
        let shift = self.ranges[count].start;
        self.data.copy_within(shift..self.used, 0);
        self.used -= shift;
        self.ranges.drain(..count);
        for range in &mut self.ranges {
            range.start -= shift;
            range.end -= shift;
        }
    }

    #[inline]
    fn alloc_frame(&mut self, len: usize) -> &mut [u8] {
        let start = self.used;
        let end = start + len;
        if self.data.len() < end {
            self.data.resize(end, 0);
        }
        self.used = end;
        self.ranges.push(start..end);
        &mut self.data[start..end]
    }

    #[inline]
    fn push_copy(&mut self, frame: &[u8]) -> &mut [u8] {
        let dst = self.alloc_frame(frame.len());
        dst.copy_from_slice(frame);
        dst
    }

    /// Attempts to write all queued frames to `backend`. On Linux backends exposing a pollable
    /// `write_wake_fd` (such as TAP), any unsent suffix after `WouldBlock` (or `Ok(0)`) is
    /// preserved in order for the next write-readiness wakeup; returns `true` while unsent frames
    /// remain buffered. On macOS and Windows (or backends without `write_wake_fd`), preserves the
    /// prior clear-on-flush behavior without adding timer polling.
    fn flush(&mut self, backend: &mut dyn BridgedBackend) -> bool {
        let count = self.ranges.len();
        if count == 0 {
            return false;
        }
        let keep_unsent = cfg!(target_os = "linux") && backend.write_wake_fd().is_some();
        debug_assert!(count <= TX_WRITE_BATCH_LIMIT);
        let mut slices: [&[u8]; TX_WRITE_BATCH_LIMIT] = [&[]; TX_WRITE_BATCH_LIMIT];
        for (slot, range) in slices.iter_mut().zip(self.ranges.iter()) {
            *slot = &self.data[range.clone()];
        }
        let mut offset = 0usize;
        while offset < count {
            let batch = &slices[offset..count];
            match backend.write_packets_batch(batch) {
                Ok(0) => break,
                Ok(written) => {
                    offset = offset.saturating_add(written).min(count);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    // `vmnet_write` uses all-or-nothing validation: a single bad frame anywhere
                    // in the batch rejects the whole batch with 0 sent. Isolate offending frames
                    // by sending this batch frame-by-frame so valid frames before and after it
                    // are still delivered, while preserving any remaining suffix on `WouldBlock`.
                    if batch.len() == 1 {
                        offset += 1;
                    } else {
                        while offset < count {
                            match backend.write_packet(slices[offset]) {
                                Ok(()) => offset += 1,
                                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                                Err(_) => offset += 1,
                            }
                        }
                        break;
                    }
                }
            }
        }
        if keep_unsent {
            self.discard_prefix(offset);
            !self.is_empty()
        } else {
            self.clear();
            false
        }
    }
}

/// Computes RFC 1071 TCP checksum over an IPv4 pseudo-header and TCP segment.
#[inline]
fn tcp_v4_checksum(src: Ipv4Addr, dst: Ipv4Addr, tcp_pkt: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum = checksum_add(sum, &src.octets());
    sum = checksum_add(sum, &dst.octets());
    sum = sum.wrapping_add(u32::from(IPPROTO_TCP));
    sum = sum.wrapping_add(tcp_pkt.len() as u32);
    sum = checksum_add(sum, tcp_pkt);
    checksum_finish(sum)
}

/// Complete a VirtIO/Linux `CHECKSUM_PARTIAL` packet at the exact `(start, offset)` requested
/// by the guest. The checksum field already holds the folded pseudo-header sum, so include it
/// in the checksum of the segment.
pub fn complete_partial_checksum(frame: &mut [u8], start: u16, offset: u16) -> io::Result<()> {
    let offset = usize::from(offset);
    let Some(segment) = frame.get_mut(usize::from(start)..).filter(|s| offset + 2 <= s.len()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "TAP checksum outside frame"));
    };
    let mut checksum = internet_checksum(segment);
    // UDP's checksum is at byte 6, where zero on the wire means no checksum.
    // Using the transport-relative offset also covers VLAN and IPv6 extension headers.
    if offset == 6 && checksum == 0 {
        checksum = 0xffff;
    }
    segment[offset..offset + 2].copy_from_slice(&checksum.to_be_bytes());
    Ok(())
}

/// Computes the checksum of the outer IPv4 header, behind up to two VLAN tags. One that was right stays the same.
fn complete_ipv4_header_checksum(frame: &mut [u8]) {
    let mut at = ETH_HLEN;
    for _ in 0..2 {
        match frame.get(at - 2..at).and_then(<[u8]>::first_chunk) {
            Some(kind) if [ETH_P_8021Q, ETH_P_8021AD].contains(&u16::from_be_bytes(*kind)) => at += 4,
            _ => break,
        }
    }
    if frame.get(at - 2..at) != Some(&ETH_P_IP.to_be_bytes()) {
        return;
    }
    let Some(first) = frame.get(at).copied().filter(|first| first >> 4 == 4) else { return };
    let len = usize::from(first & 0x0f) * 4;
    let Some(header) = frame.get_mut(at..at + len).filter(|_| len >= 20) else { return };
    header[10..12].fill(0);
    let checksum = internet_checksum(header);
    header[10..12].copy_from_slice(&checksum.to_be_bytes());
}

/// Recomputes IPv4/IPv6 TCP checksum in place (without altering non-TCP frames), used as a
/// fallback when a NAT helper omits software TCP TX checksums for a guest driver that did not
/// negotiate checksum offload.
pub fn complete_tcp_checksum(frame: &mut [u8]) {
    if frame.len() < ETH_HLEN {
        return;
    }
    let mut l3_off = ETH_HLEN;
    let mut ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    for _ in 0..2 {
        if ethertype != ETH_P_8021Q && ethertype != ETH_P_8021AD {
            break;
        }
        if l3_off + 4 > frame.len() {
            return;
        }
        ethertype = u16::from_be_bytes([frame[l3_off + 2], frame[l3_off + 3]]);
        l3_off += 4;
    }
    match ethertype {
        ETH_P_IP => {
            let ip_off = l3_off;
            if ip_off + 20 > frame.len() || (frame[ip_off] >> 4) != 4 {
                return;
            }
            let ihl = usize::from(frame[ip_off] & 0x0f) * 4;
            let total_len = usize::from(u16::from_be_bytes([frame[ip_off + 2], frame[ip_off + 3]]));
            if ihl < 20 || total_len < ihl || ip_off + total_len > frame.len() {
                return;
            }
            let frag_field = u16::from_be_bytes([frame[ip_off + 6], frame[ip_off + 7]]);
            if (frag_field & 0x3fff) != 0 || frame[ip_off + 9] != IPPROTO_TCP {
                return;
            }
            let src =
                Ipv4Addr::new(frame[ip_off + 12], frame[ip_off + 13], frame[ip_off + 14], frame[ip_off + 15]);
            let dst =
                Ipv4Addr::new(frame[ip_off + 16], frame[ip_off + 17], frame[ip_off + 18], frame[ip_off + 19]);
            let l4 = &mut frame[ip_off + ihl..ip_off + total_len];
            if l4.len() >= 20 {
                l4[16] = 0;
                l4[17] = 0;
                let csum = tcp_v4_checksum(src, dst, l4);
                l4[16..18].copy_from_slice(&csum.to_be_bytes());
            }
        }
        ETH_P_IPV6 => {
            let ip_off = l3_off;
            if ip_off + 40 > frame.len() || (frame[ip_off] >> 4) != 6 {
                return;
            }
            let plen = usize::from(u16::from_be_bytes([frame[ip_off + 4], frame[ip_off + 5]]));
            let Some(payload_end) = (ip_off + 40).checked_add(plen) else {
                return;
            };
            if payload_end > frame.len() {
                return;
            }
            let src = Ipv6Addr::from(<[u8; 16]>::try_from(&frame[ip_off + 8..ip_off + 24]).unwrap());
            let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&frame[ip_off + 24..ip_off + 40]).unwrap());
            let mut next_hdr = frame[ip_off + 6];
            let mut l4_off = ip_off + 40;
            loop {
                match next_hdr {
                    IPV6_NEXT_HOP_BY_HOP | IPV6_NEXT_ROUTING | IPV6_NEXT_DEST_OPTS => {
                        if l4_off + 8 > payload_end {
                            return;
                        }
                        let ext_next = frame[l4_off];
                        let ext_len = (usize::from(frame[l4_off + 1]) + 1) * 8;
                        if l4_off + ext_len > payload_end {
                            return;
                        }
                        next_hdr = ext_next;
                        l4_off += ext_len;
                    }
                    IPV6_NEXT_FRAGMENT => {
                        if l4_off + 8 > payload_end {
                            return;
                        }
                        let frag_field = u16::from_be_bytes([frame[l4_off + 2], frame[l4_off + 3]]);
                        if (frag_field & 0xfff9) != 0 {
                            return;
                        }
                        next_hdr = frame[l4_off];
                        l4_off += 8;
                    }
                    _ => break,
                }
            }
            if next_hdr == IPPROTO_TCP {
                let l4 = &mut frame[l4_off..payload_end];
                if l4.len() >= 20 {
                    l4[16] = 0;
                    l4[17] = 0;
                    let csum = ipv6_pseudo_checksum(src, dst, IPPROTO_TCP, l4);
                    l4[16..18].copy_from_slice(&csum.to_be_bytes());
                }
            }
        }
        _ => {}
    }
}

/// Recomputes IPv4 header checksum and IPv4/IPv6 TCP/UDP/ICMPv6 checksums in place so
/// GSO-segmented or `GH_NET_DESC_F_NEEDS_CSUM` frames carry valid L3/L4 checksums
/// before transmission onto a bridged physical interface. Supports up to two
/// 802.1Q/802.1ad VLAN tags and standard IPv6 extension headers.
pub(crate) fn complete_l3_l4_checksums(frame: &mut [u8]) {
    if frame.len() < ETH_HLEN {
        return;
    }
    let mut l3_off = ETH_HLEN;
    let mut ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    for _ in 0..2 {
        if ethertype != ETH_P_8021Q && ethertype != ETH_P_8021AD {
            break;
        }
        if l3_off + 4 > frame.len() {
            return;
        }
        ethertype = u16::from_be_bytes([frame[l3_off + 2], frame[l3_off + 3]]);
        l3_off += 4;
    }
    match ethertype {
        ETH_P_IP => {
            let ip_off = l3_off;
            if ip_off + 20 > frame.len() || (frame[ip_off] >> 4) != 4 {
                return;
            }
            let ihl = usize::from(frame[ip_off] & 0x0f) * 4;
            let total_len = usize::from(u16::from_be_bytes([frame[ip_off + 2], frame[ip_off + 3]]));
            if ihl < 20 || total_len < ihl || ip_off + total_len > frame.len() {
                return;
            }
            let proto = frame[ip_off + 9];
            let frag_field = u16::from_be_bytes([frame[ip_off + 6], frame[ip_off + 7]]);
            let is_fragment = (frag_field & 0x3fff) != 0;
            let src =
                Ipv4Addr::new(frame[ip_off + 12], frame[ip_off + 13], frame[ip_off + 14], frame[ip_off + 15]);
            let dst =
                Ipv4Addr::new(frame[ip_off + 16], frame[ip_off + 17], frame[ip_off + 18], frame[ip_off + 19]);

            frame[ip_off + 10] = 0;
            frame[ip_off + 11] = 0;
            let hdr_csum = internet_checksum(&frame[ip_off..ip_off + ihl]);
            frame[ip_off + 10..ip_off + 12].copy_from_slice(&hdr_csum.to_be_bytes());

            if is_fragment {
                return;
            }
            let l4 = &mut frame[ip_off + ihl..ip_off + total_len];
            match proto {
                IPPROTO_TCP if l4.len() >= 20 => {
                    l4[16] = 0;
                    l4[17] = 0;
                    let csum = tcp_v4_checksum(src, dst, l4);
                    l4[16..18].copy_from_slice(&csum.to_be_bytes());
                }
                IPPROTO_UDP if l4.len() >= 8 => {
                    l4[6] = 0;
                    l4[7] = 0;
                    let csum = udp_v4_checksum(src, dst, l4);
                    l4[6..8].copy_from_slice(&csum.to_be_bytes());
                }
                _ => {}
            }
        }
        ETH_P_IPV6 => {
            let ip_off = l3_off;
            if ip_off + 40 > frame.len() || (frame[ip_off] >> 4) != 6 {
                return;
            }
            let plen = usize::from(u16::from_be_bytes([frame[ip_off + 4], frame[ip_off + 5]]));
            let Some(payload_end) = (ip_off + 40).checked_add(plen) else {
                return;
            };
            if payload_end > frame.len() {
                return;
            }
            let src = Ipv6Addr::from(<[u8; 16]>::try_from(&frame[ip_off + 8..ip_off + 24]).unwrap());
            let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&frame[ip_off + 24..ip_off + 40]).unwrap());

            let mut next_hdr = frame[ip_off + 6];
            let mut l4_off = ip_off + 40;
            loop {
                match next_hdr {
                    IPV6_NEXT_HOP_BY_HOP | IPV6_NEXT_ROUTING | IPV6_NEXT_DEST_OPTS => {
                        if l4_off + 8 > payload_end {
                            return;
                        }
                        let ext_next = frame[l4_off];
                        let ext_len = (usize::from(frame[l4_off + 1]) + 1) * 8;
                        if l4_off + ext_len > payload_end {
                            return;
                        }
                        next_hdr = ext_next;
                        l4_off += ext_len;
                    }
                    IPV6_NEXT_FRAGMENT => {
                        if l4_off + 8 > payload_end {
                            return;
                        }
                        let frag_field = u16::from_be_bytes([frame[l4_off + 2], frame[l4_off + 3]]);
                        // Non-zero fragment offset or More-Fragments bit means we lack the full L4 payload.
                        if (frag_field & 0xfff9) != 0 {
                            return;
                        }
                        next_hdr = frame[l4_off];
                        l4_off += 8;
                    }
                    _ => break,
                }
            }

            let l4 = &mut frame[l4_off..payload_end];
            match next_hdr {
                IPPROTO_TCP if l4.len() >= 20 => {
                    l4[16] = 0;
                    l4[17] = 0;
                    let csum = ipv6_pseudo_checksum(src, dst, IPPROTO_TCP, l4);
                    l4[16..18].copy_from_slice(&csum.to_be_bytes());
                }
                IPPROTO_UDP if l4.len() >= 8 => {
                    l4[6] = 0;
                    l4[7] = 0;
                    let csum = ipv6_pseudo_checksum(src, dst, IPPROTO_UDP, l4);
                    l4[6..8].copy_from_slice(&csum.to_be_bytes());
                }
                IPPROTO_ICMPV6 if l4.len() >= 4 => {
                    l4[2] = 0;
                    l4[3] = 0;
                    let csum = ipv6_pseudo_checksum(src, dst, IPPROTO_ICMPV6, l4);
                    l4[2..4].copy_from_slice(&csum.to_be_bytes());
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Tells the helper's loop that the engine's thread has ended, also by a panic.
#[cfg(unix)]
pub(super) struct ExitKick(pub(super) Arc<PipePair>);

#[cfg(unix)]
impl Drop for ExitKick {
    fn drop(&mut self) {
        self.0.kick();
    }
}

/// Raw L2 bridged packet pump connecting BAR 4 SHM rings to a [`BridgedBackend`].
pub(crate) struct BridgedNetEngine {
    kq: Poller,
    stop_pipe: Arc<PipePair>,
    stop_flag: Arc<AtomicBool>,
    doorbells: Arc<[Option<Doorbell>; GH_NET_MAX_DOORBELL_QUEUES as usize]>,
    reset_flag: Arc<AtomicBool>,
    stats: Arc<NetStats>,
    tx_rings: NetTxRings,
    rx_rings: NetRxRings,
    backend: Box<dyn BridgedBackend>,
    mtu: u32,
    guest_mac: [u8; 6],
    host_loopback: bool,
    max_frame_len: usize,
    tx_scratch: Vec<u8>,
    seg_scratch: Vec<u8>,
    tx_batch: TxBatchBuf,
    write_armed: bool,
    rx_slot_len: usize,
    rx_batch_buf: Vec<u8>,
    rx_batch_lens: [usize; RX_BATCH_LIMIT],
}

impl BridgedNetEngine {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        rings: NetRingSet,
        doorbells: Arc<[Option<Doorbell>; GH_NET_MAX_DOORBELL_QUEUES as usize]>,
        stop_pipe: Arc<PipePair>,
        stop_flag: Arc<AtomicBool>,
        reset_flag: Arc<AtomicBool>,
        stats: Arc<NetStats>,
        backend: Box<dyn BridgedBackend>,
        header: (u32, [u8; 6], bool),
    ) -> Result<Self, (Box<dyn BridgedBackend>, io::Error)> {
        let (mtu, guest_mac, host_loopback) = header;
        let kq = match Poller::new() {
            Ok(k) => k,
            Err(e) => return Err((backend, e)),
        };
        if let Err(e) = kq.add_read(stop_pipe.read_fd(), TAG_STOP) {
            return Err((backend, e));
        }
        if let Err(e) = kq.add_read(backend.wake_fd(), TAG_BACKEND) {
            return Err((backend, e));
        }
        for (q, slot) in doorbells.iter().enumerate() {
            if let Some(db) = slot
                && let Err(e) = kq.add_read(db.read_fd(), TAG_DB_BASE + q)
            {
                return Err((backend, e));
            }
        }

        let (tx_rings, rx_rings) = rings.into_parts();
        let mtu_frame_cap = (mtu as usize).saturating_add(22);
        let max_frame_len = backend.max_packet_size().min(mtu_frame_cap).min(MAX_ACCEPT_FRAME_LEN);
        // Reserve one guard byte beyond the backend's packet ceiling (and at least
        // `MIN_RX_BUF_LEN`) so backends that fill it signal oversize instead of clipping.
        let rx_slot_len = backend.max_packet_size().max(MIN_RX_BUF_LEN).saturating_add(1);
        Ok(Self {
            kq,
            stop_pipe,
            stop_flag,
            doorbells,
            reset_flag,
            stats,
            tx_rings,
            rx_rings,
            backend,
            mtu,
            guest_mac,
            host_loopback,
            max_frame_len,
            tx_scratch: Vec::with_capacity(MIN_RX_BUF_LEN),
            seg_scratch: Vec::with_capacity(MIN_RX_BUF_LEN),
            tx_batch: TxBatchBuf::with_capacity(MIN_RX_BUF_LEN),
            write_armed: false,
            rx_slot_len,
            rx_batch_buf: vec![0u8; rx_slot_len.saturating_mul(RX_BATCH_LIMIT)],
            rx_batch_lens: [0usize; RX_BATCH_LIMIT],
        })
    }

    #[cfg(unix)]
    pub(crate) fn into_backend(self) -> Box<dyn BridgedBackend> {
        self.backend
    }

    fn sync_write_interest(&mut self) {
        let want = !self.tx_batch.is_empty();
        if want && !self.write_armed {
            if let Some(fd) = self.backend.write_wake_fd()
                && self.kq.add_write(fd, TAG_BACKEND_WRITE).is_ok()
            {
                self.write_armed = true;
            }
        } else if !want && self.write_armed {
            if let Some(fd) = self.backend.write_wake_fd() {
                self.kq.delete_write(fd);
            }
            self.write_armed = false;
        }
    }

    pub(crate) fn run(mut self) -> Box<dyn BridgedBackend> {
        let mut events = [crate::os_poll::Event::default(); 16];

        loop {
            if self.stop_flag.load(Ordering::Acquire) {
                break;
            }
            if self.reset_flag.swap(false, Ordering::AcqRel) {
                self.tx_batch.clear();
                self.sync_write_interest();
                self.tx_rings.restore_header(self.mtu, self.guest_mac, self.host_loopback);
                self.tx_rings.reset_all();
                self.rx_rings.reset_all();
            }

            self.tx_rings.clear_tx_sleeping();
            let (_drained, tx_truncated) = self.drain_guest_tx_batch();
            if self.stop_flag.load(Ordering::Acquire) {
                break;
            }
            let rx_truncated = self.drain_host_rx_batch();
            self.rx_rings.flush_rx_irqs();
            if self.backend.gone() {
                break;
            }

            if self.stop_flag.load(Ordering::Acquire) {
                break;
            }

            self.sync_write_interest();
            let tx_blocked = self.write_armed && !self.tx_batch.is_empty();

            // Always poll `TAG_STOP`, backend EOF, and doorbells between batches.
            // On Linux, while `tx_batch` waits for `TAG_BACKEND_WRITE` (`EPOLLOUT`) after
            // `WouldBlock`, avoid busy-spinning on further guest TX frames.
            let timeout = if rx_truncated || self.reset_flag.load(Ordering::Acquire) {
                Some(Duration::ZERO)
            } else if tx_blocked {
                None
            } else if tx_truncated || self.tx_rings.prepare_sleep_check_tx() {
                Some(Duration::ZERO)
            } else {
                None
            };

            let Ok(n) = self.kq.wait(&mut events, timeout) else {
                break;
            };
            let mut should_stop = false;
            for ev in &events[..n] {
                let tag = ev.tag;
                match tag {
                    TAG_STOP => {
                        self.stop_pipe.drain();
                        should_stop = true;
                        break;
                    }
                    TAG_BACKEND => {
                        #[cfg(target_os = "linux")]
                        if ev.eof {
                            should_stop = true;
                            break;
                        }
                        self.backend.drain_wake();
                    }
                    TAG_BACKEND_WRITE =>
                    {
                        #[cfg(target_os = "linux")]
                        if ev.eof {
                            should_stop = true;
                            break;
                        }
                    }
                    t if (TAG_DB_BASE..TAG_DB_BASE + GH_NET_MAX_DOORBELL_QUEUES as usize).contains(&t) => {
                        let q = t - TAG_DB_BASE;
                        if let Some(Some(db)) = self.doorbells.get(q) {
                            db.drain();
                        }
                        if q >= GH_NET_RX_QUEUE_BASE as usize {
                            let rx_idx = q - GH_NET_RX_QUEUE_BASE as usize;
                            self.rx_rings.on_rx_replenish(rx_idx);
                        }
                    }
                    _ => {}
                }
            }
            if should_stop {
                break;
            }
        }
        self.backend
    }

    fn drain_guest_tx_batch(&mut self) -> (usize, bool) {
        let mut tx_batch = std::mem::replace(
            &mut self.tx_batch,
            TxBatchBuf { data: Vec::new(), used: 0, ranges: Vec::new() },
        );
        if !tx_batch.is_empty() && tx_batch.flush(self.backend.as_mut()) {
            // Backend is still backpressured: keep the bounded remainder and leave further guest
            // TX descriptors in SHM until write readiness returns.
            self.tx_batch = tx_batch;
            return (0, false);
        }

        let mut tx_scratch = std::mem::take(&mut self.tx_scratch);
        let mut seg_scratch = std::mem::take(&mut self.seg_scratch);
        let stats = Arc::clone(&self.stats);
        let backend = self.backend.as_mut();
        let max_frame_len = self.max_frame_len;
        let mut batch_segments = 0usize;

        let (drained, hit_stop) = self.tx_rings.drain_tx_into(|meta, len, read_into| {
            let is_gso = (meta.flags & (GH_NET_DESC_F_GSO_TCPV4 | GH_NET_DESC_F_GSO_TCPV6)) != 0;
            let needs_csum = (meta.flags & GH_NET_DESC_F_NEEDS_CSUM) != 0 || is_gso;

            if !is_gso {
                if len < GH_NET_MIN_FRAME_LEN as usize || len > max_frame_len {
                    return TxDrainAction::DropInvalid;
                }
                if needs_csum && meta.csum_start != 0 {
                    let start = usize::from(meta.csum_start);
                    let valid = start >= ETH_HLEN
                        && start
                            .checked_add(usize::from(meta.csum_offset))
                            .and_then(|o| o.checked_add(2))
                            .is_some_and(|end| end <= len);
                    if !valid {
                        return TxDrainAction::DropInvalid;
                    }
                }
                if batch_segments > 0 && batch_segments.saturating_add(1) > MAX_BATCH_SEGMENTS {
                    return TxDrainAction::StopBatch;
                }
                if tx_batch.len() >= TX_WRITE_BATCH_LIMIT && tx_batch.flush(backend) {
                    return TxDrainAction::StopBatch;
                }
                // Snapshot directly from guest SHM into the TX batch slab and complete checksums
                // in place with zero extra frame copy. When the guest provided explicit
                // `csum_start`/`csum_offset`, honor those exact coordinates instead of guessing
                // where TCP or UDP is. They say nothing about the outer IPv4 header, which the
                // Windows driver leaves to the host with a checksum of 0.
                let dst = tx_batch.alloc_frame(len);
                read_into(dst);
                if needs_csum {
                    if meta.csum_start != 0 {
                        let _ = complete_partial_checksum(dst, meta.csum_start, meta.csum_offset);
                        complete_ipv4_header_checksum(dst);
                    } else {
                        complete_l3_l4_checksums(dst);
                    }
                }
                batch_segments += 1;
                return TxDrainAction::Consumed;
            }

            if len == 0 {
                stats.gso_drops.fetch_add(1, Ordering::Relaxed);
                return TxDrainAction::DropInvalid;
            }
            if tx_scratch.len() < len {
                tx_scratch.resize(len, 0);
            }
            read_into(&mut tx_scratch[..len]);
            let frame = &tx_scratch[..len];

            let needed = match validate_gso_segment_count(frame, meta) {
                Ok(n) => n,
                Err(_) => {
                    stats.gso_drops.fetch_add(1, Ordering::Relaxed);
                    return TxDrainAction::DropInvalid;
                }
            };
            if batch_segments > 0 && batch_segments.saturating_add(needed) > MAX_BATCH_SEGMENTS {
                return TxDrainAction::StopBatch;
            }
            // Ensure all GSO segments fit within the fixed `TX_WRITE_BATCH_LIMIT` cap without
            // splitting a super-frame across a `WouldBlock` stall.
            if tx_batch.len().saturating_add(needed) > TX_WRITE_BATCH_LIMIT
                && (tx_batch.flush(backend) || tx_batch.len().saturating_add(needed) > TX_WRITE_BATCH_LIMIT)
            {
                return TxDrainAction::StopBatch;
            }

            let res = segment_gso_frame(frame, meta, &mut seg_scratch, |seg| {
                if seg.len() < GH_NET_MIN_FRAME_LEN as usize || seg.len() > max_frame_len {
                    return;
                }
                let dst = tx_batch.push_copy(seg);
                complete_l3_l4_checksums(dst);
                batch_segments += 1;
            });
            if res.is_err() {
                stats.gso_drops.fetch_add(1, Ordering::Relaxed);
                return TxDrainAction::DropInvalid;
            }
            TxDrainAction::Consumed
        });

        if !tx_batch.is_empty() {
            let _ = tx_batch.flush(backend);
        }

        self.tx_scratch = tx_scratch;
        self.seg_scratch = seg_scratch;
        self.tx_batch = tx_batch;
        (drained, hit_stop)
    }

    fn drain_host_rx_batch(&mut self) -> bool {
        let mut count = 0usize;
        while count < RX_BATCH_LIMIT {
            let want = RX_BATCH_LIMIT - count;
            let buf_bytes = want * self.rx_slot_len;
            let n = match self.backend.read_packets_batch(
                &mut self.rx_batch_buf[..buf_bytes],
                self.rx_slot_len,
                &mut self.rx_batch_lens[..want],
            ) {
                Ok(0) => return false,
                Ok(n) => n.min(want),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return false,
                Err(_) => return false,
            };
            for i in 0..n {
                let len = self.rx_batch_lens[i];
                if len < GH_NET_MIN_FRAME_LEN as usize || len > self.max_frame_len || len > self.rx_slot_len {
                    continue;
                }
                let start = i * self.rx_slot_len;
                let frame = &self.rx_batch_buf[start..start + len];
                let q = self.rx_rings.select_rx_queue(frame);
                let _ = self.rx_rings.push_rx(q, frame);
            }
            count += n;
            if n < want {
                return false;
            }
        }
        true
    }
}

#[cfg(all(test, unix))]
mod tests;
#[cfg(all(test, unix))]
mod tests_checksum_reset;
