// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `smoltcp 0.14` device adapter backed by BAR 4 SHM rings and interface/socket builders.

use super::fragments::send_in_pieces;
use super::tcp::TcpFourTuple;
use super::thrown::{Repeats, outgoing_tcp_end};
use super::window::keep_a_step_back;
use crate::net::dhcp_dns::{ETH_HLEN, GW_IPV4, GW_IPV6_LL, GW_IPV6_ULA, GW_MAC};
use crate::net::ring::NetRxRings;
use smoltcp::iface::{Config as IfaceConfig, Interface};
use smoltcp::phy::{Checksum, ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;

/// Maximum pooled reusable ingress buffers (matches `MAX_BATCH_SEGMENTS` for zero allocs).
pub(super) const BUF_POOL_CAP: usize = 256;

/// Maximum deferred egress frames when guest RX ring is temporarily full.
/// Sized to hold `DEFERRED_BATCH` egress frames plus replies to a full `TX_BATCH_LIMIT` (64)
/// guest TX burst without dropping ACKs or retransmits.
const DEFERRED_EGRESS_CAP: usize = 128;
/// Leave headroom for answers to a full guest TX batch (`TX_BATCH_LIMIT`).
const DEFERRED_BATCH: usize = 32;
/// Going through that queue costs a copy. Send eight batches straight to the ring between two of them.
const DIRECT_FRAMES: usize = 8 * DEFERRED_BATCH;

// ---------------------------------------------------------------------------
// smoltcp Device Adapter Backed by BAR 4 SHM Rings
// ---------------------------------------------------------------------------

pub(super) struct EgressSink {
    mtu: usize,
    /// The number that the pieces of the last long datagram share.
    pieces_id: u32,
    pub(super) rings: NetRxRings,
    scratch: Vec<u8>,
    pub(super) deferred: VecDeque<Vec<u8>>,
    deferred_pool: Vec<Vec<u8>>,
    direct_left: usize,
    /// Whether smoltcp had more to send in its last turn than the guest has room for.
    pub(super) kept_back: bool,
    pub(super) repeats: Repeats,
    /// Highest host->guest TCP sequence end emitted per active 4-tuple, used to bound stale-ACK
    /// clamping on concurrent multi-vCPU guest TX data segments.
    pub(super) sent_end: HashMap<TcpFourTuple, u32>,
}

impl EgressSink {
    fn new(mtu: usize, rings: NetRxRings) -> Self {
        Self {
            mtu,
            pieces_id: crate::net::egress::random_u64() as u32,
            rings,
            scratch: vec![0u8; 65_568],
            deferred: VecDeque::with_capacity(DEFERRED_EGRESS_CAP),
            deferred_pool: Vec::with_capacity(DEFERRED_EGRESS_CAP),
            direct_left: 0,
            kept_back: false,
            repeats: Repeats::default(),
            sent_end: HashMap::new(),
        }
    }

    /// Keeps a datagram for later. Of these there may be more than the guest ever takes, so they don't get the room
    /// that is for replies to the guest: without it, nothing more is taken of what the guest itself sends.
    fn push_deferred(&mut self, frame: &[u8]) {
        if self.deferred.len() >= DEFERRED_EGRESS_CAP - crate::net::ring::TX_BATCH_LIMIT {
            return;
        }
        let mut buf = self.deferred_pool.pop().unwrap_or_else(|| Vec::with_capacity(frame.len()));
        buf.clear();
        buf.extend_from_slice(frame);
        self.deferred.push_back(buf);
    }

    pub(super) fn clear_deferred(&mut self) {
        self.direct_left = 0;
        self.sent_end.clear();
        while let Some(buf) = self.deferred.pop_front() {
            if self.deferred_pool.len() < DEFERRED_EGRESS_CAP {
                self.deferred_pool.push(buf);
            }
        }
    }

    pub(super) fn drain_deferred(&mut self) {
        while let Some(front) = self.deferred.front() {
            let q = self.rings.select_rx_queue(front);
            if self.rings.push_rx(q, front).is_ok() {
                if let Some(buf) = self.deferred.pop_front()
                    && self.deferred_pool.len() < DEFERRED_EGRESS_CAP
                {
                    self.deferred_pool.push(buf);
                }
            } else {
                break;
            }
        }
    }

    #[inline]
    fn has_reply_headroom(&self) -> bool {
        self.deferred.len() + crate::net::ring::TX_BATCH_LIMIT <= DEFERRED_EGRESS_CAP
    }

    #[inline]
    pub(super) fn can_accept_rx_reply(&self) -> bool {
        self.deferred.len() + 2 <= DEFERRED_EGRESS_CAP
    }

    /// Whether `deferred.front()` can now enter its RX queue; if not, arms its RX replenish wake.
    pub(super) fn can_drain_deferred_or_asks(&self) -> bool {
        let Some(front) = self.deferred.front() else {
            return true;
        };
        let q = self.rings.select_rx_queue(front);
        self.rings.can_push_rx_queue_or_asks(q, front.len())
    }

    pub(super) fn has_space_for(&self, frame_len: usize) -> bool {
        if !self.deferred.is_empty() {
            return false;
        }
        for q in 0..self.rings.num_queues() {
            if self.rings.can_push_rx(q, frame_len) {
                return true;
            }
        }
        false
    }

    /// [`Self::has_space_for`] before a wait: without space, the guest rings once it has made some.
    pub(super) fn has_space_or_asks_for_it(&self, frame_len: usize) -> bool {
        // The frames in `deferred` have asked for it already.
        self.deferred.is_empty() && self.rings.can_push_rx_or_asks(frame_len)
    }

    pub(super) fn send_frame(&mut self, frame: &[u8]) {
        let mut id = self.pieces_id;
        send_in_pieces(frame, self.mtu, &mut id, |piece| self.send_piece(piece));
        self.pieces_id = id;
    }

    #[cfg(test)]
    pub(super) fn set_mtu(&mut self, mtu: usize) {
        self.mtu = mtu;
    }

    fn send_piece(&mut self, frame: &[u8]) {
        if !self.deferred.is_empty() {
            self.drain_deferred();
        }
        if self.deferred.is_empty() {
            let q = self.rings.select_rx_queue(frame);
            if self.rings.push_rx(q, frame).is_ok() {
                return;
            }
        }
        self.push_deferred(frame);
    }
}

pub(super) struct SmolShmDevice {
    mtu: usize,
    pool_buf_len: usize,
    tcp_tx_csum: bool,
    current_rx: (Vec<u8>, usize),
    pub(super) ingress: VecDeque<(Vec<u8>, usize)>,
    pub(super) buf_pool: Vec<Vec<u8>>,
    pub(super) tx_sink: EgressSink,
}

impl SmolShmDevice {
    pub(super) fn new(mtu: usize, rx_rings: NetRxRings, tcp_tx_csum: bool) -> Self {
        Self {
            mtu,
            pool_buf_len: (mtu + 22).max(2048),
            tcp_tx_csum,
            current_rx: (Vec::new(), 0),
            ingress: VecDeque::with_capacity(BUF_POOL_CAP),
            buf_pool: Vec::with_capacity(BUF_POOL_CAP),
            tx_sink: EgressSink::new(mtu, rx_rings),
        }
    }

    /// Whether to take another batch of frames from the guest. One batch can be cut into more segments than there
    /// is room for replies, and those that are left wait in `ingress`. A guest that takes no replies must not have
    /// us keep more and more of them.
    #[inline]
    pub(super) fn takes_more_of_guest(&self) -> bool {
        self.tx_sink.has_reply_headroom() && self.ingress.len() < BUF_POOL_CAP
    }

    #[inline]
    pub(super) fn pool_buf_len(&self) -> usize {
        self.pool_buf_len
    }

    /// Returns a pre-initialized standard-sized buffer (`len == pool_buf_len`), avoiding any
    /// per-frame zero-fill on reuse.
    #[inline]
    pub(super) fn take_pool_buf(&mut self) -> Vec<u8> {
        self.buf_pool.pop().unwrap_or_else(|| vec![0u8; self.pool_buf_len])
    }

    #[inline]
    pub(super) fn take_pool_buf_for(&mut self, len: usize) -> Vec<u8> {
        if len <= self.pool_buf_len { self.take_pool_buf() } else { vec![0u8; len] }
    }

    #[inline]
    pub(super) fn put_pool_buf(&mut self, buf: Vec<u8>) {
        // Keep only homogeneous pre-initialized buffers in the pool so small frames never shrink
        // storage and oversized frames never bloat the pool (filling them with zeros costs more than the copy they save).
        if self.buf_pool.len() < BUF_POOL_CAP && buf.len() == self.pool_buf_len {
            self.buf_pool.push(buf);
        }
    }

    #[inline]
    pub(super) fn push_ingress_owned(&mut self, buf: Vec<u8>, len: usize) {
        debug_assert!(len <= buf.len());
        self.ingress.push_back((buf, len));
    }

    pub(super) fn push_ingress(&mut self, frame: &[u8]) {
        let len = frame.len();
        let mut buf = self.take_pool_buf_for(len);
        buf[..len].copy_from_slice(frame);
        self.ingress.push_back((buf, len));
    }

    pub(super) fn clear_ingress(&mut self) {
        while let Some((buf, _)) = self.ingress.pop_front() {
            self.put_pool_buf(buf);
        }
    }
}

pub(super) struct SmolRxToken<'a> {
    buf: &'a [u8],
}

impl RxToken for SmolRxToken<'_> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(self.buf)
    }
}

pub(super) struct SmolTxToken<'a> {
    sink: &'a mut EgressSink,
}

impl TxToken for SmolTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        if self.sink.scratch.len() < len {
            self.sink.scratch.resize(len, 0);
        }
        let res = f(&mut self.sink.scratch[..len]);
        keep_a_step_back(&mut self.sink.scratch[..len]);
        if let Some((tuple, end, is_syn)) = outgoing_tcp_end(&self.sink.scratch[..len]) {
            if is_syn {
                self.sink.sent_end.insert(tuple, end);
            } else {
                self.sink.sent_end.entry(tuple).and_modify(|cur| {
                    if end.wrapping_sub(*cur) as i32 > 0 {
                        *cur = end;
                    }
                });
            }
        }
        let goes_twice = self.sink.repeats.goes_out(&self.sink.scratch[..len]);
        let q = self.sink.rings.select_rx_queue(&self.sink.scratch[..len]);
        if !self.sink.deferred.is_empty() {
            self.sink.drain_deferred();
        }
        let need_defer = if self.sink.deferred.is_empty() {
            self.sink.rings.push_rx(q, &self.sink.scratch[..len]).is_err()
        } else {
            true
        };
        if need_defer && self.sink.deferred.len() < DEFERRED_EGRESS_CAP {
            let mut buf = self.sink.deferred_pool.pop().unwrap_or_else(|| Vec::with_capacity(len));
            buf.clear();
            buf.extend_from_slice(&self.sink.scratch[..len]);
            self.sink.deferred.push_back(buf);
        }
        if goes_twice {
            let frame = std::mem::take(&mut self.sink.scratch);
            self.sink.send_piece(&frame[..len]);
            self.sink.scratch = frame;
        }
        res
    }
}

impl Device for SmolShmDevice {
    type RxToken<'a>
        = SmolRxToken<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = SmolTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if !self.tx_sink.can_accept_rx_reply() {
            return None;
        }
        let pkt = self.ingress.pop_front()?;
        let (old, _) = std::mem::replace(&mut self.current_rx, pkt);
        self.put_pool_buf(old);
        let (ref buf, len) = self.current_rx;
        Some((SmolRxToken { buf: &buf[..len] }, SmolTxToken { sink: &mut self.tx_sink }))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        // smoltcp starts at the first socket each time. If the guest makes just one place at a time,
        // let the later sockets queue their frames behind the first one.
        let sink = &mut self.tx_sink;
        if sink.deferred.len() >= DEFERRED_BATCH {
            sink.direct_left = DIRECT_FRAMES;
            sink.kept_back = true;
            sink.repeats.is_one_refused = true;
            return None;
        }
        if sink.direct_left > 0 {
            if !sink.has_space_for(self.mtu + ETH_HLEN) {
                sink.kept_back = true;
                sink.repeats.is_one_refused = true;
                return None;
            }
            sink.direct_left -= 1;
        }
        Some(SmolTxToken { sink })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.mtu + ETH_HLEN;
        caps.max_burst_size = None;
        let mut csum = ChecksumCapabilities::default();
        // Always compute the 20 B IPv4 header checksum (required by Linux ip_rcv_core).
        // Skip software TCP TX checksums for native Guesthouse-Net (which sets GH_NET_DESC_F_DATA_VALID
        // -> CHECKSUM_UNNECESSARY), but compute valid TCP TX checksums for frame bridges such as
        // `virtio-net-pci` that do not negotiate `VIRTIO_NET_F_GUEST_CSUM`.
        csum.ipv4 = Checksum::Tx;
        csum.udp = Checksum::Tx;
        csum.tcp = if self.tcp_tx_csum { Checksum::Tx } else { Checksum::None };
        csum.icmpv4 = Checksum::Tx;
        csum.icmpv6 = Checksum::Tx;
        caps.checksum = csum;
        caps
    }
}

// ---------------------------------------------------------------------------
// smoltcp Interface & Socket Construction Helpers
// ---------------------------------------------------------------------------

/// The gateway's addresses, whose prefixes are also the only ones an answer has a way back to.
const GATEWAY_ADDRESSES: [IpCidr; 3] = [
    IpCidr::new(IpAddress::Ipv4(GW_IPV4), 24),
    IpCidr::new(IpAddress::Ipv6(GW_IPV6_LL), 64),
    IpCidr::new(IpAddress::Ipv6(GW_IPV6_ULA), 64),
];

// smoltcp has room for two unless a feature asks for more. Without the last one a guest's IPv6
// connections open on the host's side and are never answered.
const _: () = assert!(smoltcp::config::IFACE_MAX_ADDR_COUNT >= GATEWAY_ADDRESSES.len());

pub(super) fn build_smoltcp_iface(dev: &mut SmolShmDevice, now: SmolInstant) -> Interface {
    let mut cfg = IfaceConfig::new(HardwareAddress::Ethernet(GW_MAC));
    // CSPRNG seed per boot for unpredictable TCP ISNs.
    cfg.random_seed = crate::net::egress::random_u64();

    let mut iface = Interface::new(cfg, dev, now);
    iface.set_any_ip(true);
    iface.update_ip_addrs(|addrs| {
        addrs.extend(GATEWAY_ADDRESSES);
    });
    iface
}

pub(super) fn new_smoltcp_tcp_socket(buf_size: usize) -> tcp::Socket<'static> {
    let rx = tcp::SocketBuffer::new(vec![0u8; buf_size]);
    let tx = tcp::SocketBuffer::new(vec![0u8; buf_size]);
    let mut sock = tcp::Socket::new(rx, tx);
    sock.set_nagle_enabled(false);
    sock.set_ack_delay(None);
    // Keep RFC 5382's two hours and four minutes on Unix. Older VMMs never tell the NAT
    // the guest is paused, so they still need the longer timeout.
    #[cfg(windows)]
    let (timeout, keep_alive) = (120, 30);
    #[cfg(unix)]
    let (timeout, keep_alive) = (124 * 60, 120);
    sock.set_timeout(Some(SmolDuration::from_secs(timeout)));
    sock.set_keep_alive(Some(SmolDuration::from_secs(keep_alive)));
    sock
}

#[inline]
pub(super) fn ip_addr_to_smol(ip: IpAddr) -> IpAddress {
    match ip {
        IpAddr::V4(v4) => IpAddress::Ipv4(v4),
        IpAddr::V6(v6) => IpAddress::Ipv6(v6),
    }
}
