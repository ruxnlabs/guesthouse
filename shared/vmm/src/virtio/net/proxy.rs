// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Wire-validated IPv4/IPv6 DNS proxy, peer-pinned outbound IPv4/IPv6 UDP NAT,
//! bounded UDP `hostfwd`, `guestfwd` TCP -> Unix stream proxy (with `getpeereid()` verification),
//! and 256 KiB adaptive-buffer TCP proxying dispatched from `kqueue` readiness events.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use guesthouse_bus_host::net::egress::{validate_dns_query, validate_dns_response};
use smoltcp::socket::tcp::{self, Socket as TcpSocket, State as TcpState};
use smoltcp::time::Duration as SmolDuration;
use smoltcp::wire::{IpAddress, IpEndpoint, TcpPacket, TcpSeqNumber};

use super::ipv6::ICMP6_IDLE_TIMEOUT;
use super::stack::{HostFwdUdpListener, NetStack, TcpProxy, UdpFlow, UdpFlowKey};
use super::sys::{
    ConnectStatus, HostStream, MAX_TX_TO_GUEST_FRAMES, TAG_TCP_PROXY, TAG_UDP_FLOW, check_connect_status,
    connect_nonblocking_ipv4, connect_nonblocking_ipv6, connect_nonblocking_unix, make_tag, open_udp_client,
    recvfrom_addr, sendto_addr, set_sock_buf_sizes, set_sock_nosigpipe,
};
use super::{DNS_IP, DNS_IPV6, GATEWAY_IP, GATEWAY_IPV6, GATEWAY_IPV6_LL, GUEST_IP};

/// Per-direction `smoltcp` TCP buffer size (256 KiB RX + 256 KiB TX = 512 KiB/socket).
pub(super) const TCP_BUF_SIZE: usize = 256 * 1024;
/// Fallback per-direction buffer size when approaching aggregate memory budget.
const TCP_BUF_SMALL: usize = 64 * 1024;
/// Aggregate `smoltcp` TCP RX+TX buffer memory budget across all active proxies (32 MiB).
const MAX_TOTAL_TCP_BUF_BYTES: usize = 32 * 1024 * 1024;
const MAX_HOSTFWD_UDP_SESSIONS: usize = 256;

const UDP_NAT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const DNS_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const TCP_HALF_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_PENDING_DNS_IDS_PER_FLOW: usize = 16;

/// Keep just the first SYN until the upstream connect has completed. A closed
/// smoltcp socket has no endpoints yet, so remember the tuple for retransmits.
pub(super) struct PendingSyn {
    guest: IpEndpoint,
    target: IpEndpoint,
    isn: TcpSeqNumber,
    frame: Box<[u8]>,
}

impl TcpProxy {
    pub(super) fn idle_limit(&self, state: TcpState) -> Option<Duration> {
        if self.pending_syn.is_some()
            || matches!(state, TcpState::Listen | TcpState::SynSent | TcpState::SynReceived)
        {
            Some(TCP_HALF_OPEN_TIMEOUT)
        } else if state == TcpState::Established {
            // smoltcp keep-alives check the peer even when no payload moves.
            None
        } else {
            Some(TCP_IDLE_TIMEOUT)
        }
    }
}

fn configure_smol_tcp_socket(sock: &mut TcpSocket<'static>) {
    sock.set_nagle_enabled(false);
    sock.set_ack_delay(None);
    sock.set_timeout(Some(SmolDuration::from_secs(120)));
    sock.set_keep_alive(Some(SmolDuration::from_secs(30)));
}

impl NetStack {
    fn tcp_buffer_size(&self) -> usize {
        let remaining = MAX_TOTAL_TCP_BUF_BYTES.saturating_sub(self.tcp_buf_bytes);
        if TCP_BUF_SIZE * 2 <= remaining { TCP_BUF_SIZE } else { TCP_BUF_SMALL }
    }

    fn has_tcp_capacity(&mut self, per_dir_buf: usize) -> bool {
        let needs = per_dir_buf * 2;
        if self.tcp_proxies.len() < self.budget.max_tcp
            && self.total_nat_sockets() < self.budget.total_sockets
            && self.tcp_buf_bytes.saturating_add(needs) <= MAX_TOTAL_TCP_BUF_BYTES
        {
            return true;
        }
        self.reap_idle_dgrams();
        self.tcp_proxies.len() < self.budget.max_tcp
            && self.total_nat_sockets() < self.budget.total_sockets
            && self.tcp_buf_bytes.saturating_add(needs) <= MAX_TOTAL_TCP_BUF_BYTES
    }

    // -----------------------------------------------------------------------
    // Outbound UDP NAT & Wire-Validated DNS Proxy (IPv4 & IPv6)
    // -----------------------------------------------------------------------

    pub(super) fn handle_udp_outbound(
        &mut self,
        guest_ip: IpAddr,
        guest_port: u16,
        dst_ip: IpAddr,
        dst_port: u16,
        payload: &[u8],
        is_dns: bool,
    ) {
        let dns_tx_id = if is_dns {
            match validate_dns_query(payload) {
                Some(id) => Some(id),
                None => {
                    self.dns_invalid_dropped = self.dns_invalid_dropped.saturating_add(1);
                    return;
                }
            }
        } else {
            None
        };

        let expected_peer: SocketAddr = if is_dns {
            SocketAddr::V4(self.upstream_dns())
        } else {
            match dst_ip {
                IpAddr::V4(v4) => {
                    let target = if v4 == GATEWAY_IP { Ipv4Addr::LOCALHOST } else { v4 };
                    SocketAddr::new(IpAddr::V4(target), dst_port)
                }
                IpAddr::V6(v6) => {
                    let target =
                        if v6 == GATEWAY_IPV6 || v6 == GATEWAY_IPV6_LL { Ipv6Addr::LOCALHOST } else { v6 };
                    SocketAddr::new(IpAddr::V6(target), dst_port)
                }
            }
        };

        let key = UdpFlowKey { guest_ip, guest_port, remote_ip: dst_ip, remote_port: dst_port };
        let id = if let Some(&existing_id) = self.udp_by_key.get(&key) {
            existing_id
        } else {
            if self.udp_flows.len() >= self.budget.max_udp
                || self.total_nat_sockets() >= self.budget.total_sockets
            {
                self.reap_idle_dgrams();
                if (self.udp_flows.len() >= self.budget.max_udp
                    || self.total_nat_sockets() >= self.budget.total_sockets)
                    && let Some(oldest_id) =
                        self.udp_flows.iter().min_by_key(|(_, f)| f.last_active).map(|(&id, _)| id)
                    && let Some(old) = self.udp_flows.remove(&oldest_id)
                {
                    self.kq.del(old.fd.as_raw_fd(), libc::EVFILT_READ);
                    self.udp_by_key.remove(&old.key);
                }
                if self.total_nat_sockets() >= self.budget.total_sockets {
                    return;
                }
            }
            let Ok(fd) = open_udp_client(expected_peer.is_ipv6()) else {
                return;
            };
            let id = self.alloc_id();
            self.kq.add_tagged(fd.as_raw_fd(), libc::EVFILT_READ, 0, make_tag(TAG_UDP_FLOW, id));
            self.udp_by_key.insert(key, id);
            self.udp_flows.insert(
                id,
                UdpFlow {
                    key,
                    fd,
                    guest_ip,
                    guest_port,
                    remote_ip: dst_ip,
                    remote_port: dst_port,
                    expected_peer,
                    is_dns,
                    pending_dns_ids: VecDeque::new(),
                    last_active: Instant::now(),
                },
            );
            id
        };

        if let Some(flow) = self.udp_flows.get_mut(&id) {
            flow.last_active = Instant::now();
            if flow.expected_peer != expected_peer {
                // A new resolver cannot answer queries sent to the old one.
                flow.pending_dns_ids.clear();
                flow.expected_peer = expected_peer;
            }
            if let Some(tx_id) = dns_tx_id {
                if flow.pending_dns_ids.len() >= MAX_PENDING_DNS_IDS_PER_FLOW {
                    flow.pending_dns_ids.pop_front();
                }
                flow.pending_dns_ids.push_back(tx_id);
            }
            let _ = sendto_addr(flow.fd.as_raw_fd(), payload, expected_peer);
        }
    }

    /// Reads datagrams ONLY from the specific ready UDP flow `id` returned by `kevent`,
    /// reusing `self.dgram_scratch` with zero per-poll heap allocation.
    pub(super) fn read_udp_flow(&mut self, id: usize) {
        let Some((fd, expected_peer, is_dns, guest_ip, guest_port, remote_ip, remote_port)) =
            self.udp_flows.get(&id).map(|f| {
                (
                    f.fd.as_raw_fd(),
                    f.expected_peer,
                    f.is_dns,
                    f.guest_ip,
                    f.guest_port,
                    f.remote_ip,
                    f.remote_port,
                )
            })
        else {
            return;
        };

        let mut scratch = std::mem::take(&mut self.dgram_scratch);
        let dst_mac = self.guest_mac;

        for _ in 0..32 {
            let Some((n, from)) = recvfrom_addr(fd, &mut scratch) else {
                break;
            };
            // Strict UDP peer pinning: drop datagrams from any third-party (ip, port).
            if from != expected_peer {
                self.udp_spoof_dropped = self.udp_spoof_dropped.saturating_add(1);
                continue;
            }
            if is_dns {
                let matched = self.udp_flows.get_mut(&id).and_then(|flow| {
                    let pos = flow
                        .pending_dns_ids
                        .iter()
                        .position(|&tx_id| validate_dns_response(&scratch[..n], tx_id))?;
                    flow.pending_dns_ids.remove(pos)
                });
                if matched.is_none() {
                    self.dns_invalid_dropped = self.dns_invalid_dropped.saturating_add(1);
                    continue;
                }
            }
            if let Some(flow) = self.udp_flows.get_mut(&id) {
                flow.last_active = Instant::now();
            }
            if self.phy.tx_to_guest.len() >= MAX_TX_TO_GUEST_FRAMES {
                self.phy.tx_to_guest.record_drop();
                continue;
            }
            match guest_ip {
                IpAddr::V4(g_v4) => {
                    let src_v4 = if is_dns {
                        DNS_IP
                    } else if let IpAddr::V4(r_v4) = remote_ip {
                        r_v4
                    } else {
                        continue;
                    };
                    self.emit_udp_frame(dst_mac, src_v4, remote_port, g_v4, guest_port, &scratch[..n]);
                }
                IpAddr::V6(g_v6) => {
                    let src_v6 = if is_dns {
                        DNS_IPV6
                    } else if let IpAddr::V6(r_v6) = remote_ip {
                        r_v6
                    } else {
                        continue;
                    };
                    self.emit_ipv6_udp_frame(dst_mac, src_v6, remote_port, g_v6, guest_port, &scratch[..n]);
                }
            }
        }

        self.dgram_scratch = scratch;
    }

    // -----------------------------------------------------------------------
    // Bounded Inbound UDP `hostfwd` (No SO_REUSEADDR)
    // -----------------------------------------------------------------------

    pub(super) fn read_hostfwd_udp(&mut self, idx: usize) {
        let Some((fd, guest_port)) = self.udp_listeners.get(idx).map(|u| (u.fd.as_raw_fd(), u.guest_port))
        else {
            return;
        };

        let mut scratch = std::mem::take(&mut self.dgram_scratch);
        let dst_mac = self.guest_mac;

        for _ in 0..32 {
            let Some((len, peer)) = recvfrom_addr(fd, &mut scratch) else {
                break;
            };
            if self.phy.tx_to_guest.len() >= MAX_TX_TO_GUEST_FRAMES {
                self.phy.tx_to_guest.record_drop();
                continue;
            }
            let gw_port = {
                let u = &mut self.udp_listeners[idx];
                if let Some((&existing_port, _)) = u.sessions.iter().find(|(_, (sa, _))| *sa == peer) {
                    if let Some(entry) = u.sessions.get_mut(&existing_port) {
                        entry.1 = Instant::now();
                    }
                    existing_port
                } else {
                    if u.sessions.len() >= MAX_HOSTFWD_UDP_SESSIONS
                        && let Some(oldest_port) =
                            u.sessions.iter().min_by_key(|(_, (_, ts))| *ts).map(|(&p, _)| p)
                    {
                        u.sessions.remove(&oldest_port);
                    }
                    let Some(port) =
                        alloc_unused_udp_session_port(&mut self.next_udp_session_port, &self.udp_listeners)
                    else {
                        continue;
                    };
                    self.udp_listeners[idx].sessions.insert(port, (peer, Instant::now()));
                    port
                }
            };
            self.emit_udp_frame(dst_mac, GATEWAY_IP, gw_port, GUEST_IP, guest_port, &scratch[..len]);
        }

        self.dgram_scratch = scratch;
    }

    pub(super) fn try_send_hostfwd_udp_reply(
        &mut self,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
    ) -> bool {
        for u in &mut self.udp_listeners {
            if u.guest_port != src_port {
                continue;
            }
            if let Some((peer, last)) = u.sessions.get_mut(&dst_port) {
                *last = Instant::now();
                let _ = sendto_addr(u.fd.as_raw_fd(), payload, *peer);
                return true;
            }
        }
        false
    }

    pub(super) fn reap_idle_dgrams(&mut self) {
        if self.udp_flows.is_empty() && self.icmp6_flows.is_empty() && self.udp_listeners.is_empty() {
            return;
        }
        let now = Instant::now();

        if !self.udp_flows.is_empty() {
            let mut expired = Vec::new();
            for (&id, flow) in &self.udp_flows {
                let limit = if flow.is_dns { DNS_IDLE_TIMEOUT } else { UDP_NAT_IDLE_TIMEOUT };
                if now.saturating_duration_since(flow.last_active) >= limit {
                    expired.push(id);
                }
            }
            for id in expired {
                if let Some(flow) = self.udp_flows.remove(&id) {
                    self.kq.del(flow.fd.as_raw_fd(), libc::EVFILT_READ);
                    self.udp_by_key.remove(&flow.key);
                }
            }
        }

        if !self.icmp6_flows.is_empty() {
            let mut expired = Vec::new();
            for (&id, flow) in &self.icmp6_flows {
                if now.saturating_duration_since(flow.last_active) >= ICMP6_IDLE_TIMEOUT {
                    expired.push(id);
                }
            }
            for id in expired {
                if let Some(flow) = self.icmp6_flows.remove(&id) {
                    self.kq.del(flow.fd.as_raw_fd(), libc::EVFILT_READ);
                    self.icmp6_by_key.remove(&flow.key);
                }
            }
        }

        for u in &mut self.udp_listeners {
            u.sessions.retain(|_, (_, last)| now.saturating_duration_since(*last) < UDP_NAT_IDLE_TIMEOUT);
        }
    }

    // -----------------------------------------------------------------------
    // Outbound TCP (IPv4, IPv6, & `guestfwd` Unix) + Inbound TCP `hostfwd`
    // -----------------------------------------------------------------------

    pub(super) fn handle_tcp(&mut self, frame: &[u8], src: IpAddress, dst: IpAddress, segment: &[u8]) {
        let Ok(tcp) = TcpPacket::new_checked(segment) else {
            return;
        };
        let guest = IpEndpoint::new(src, tcp.src_port());
        let target = IpEndpoint::new(dst, tcp.dst_port());
        let syn = tcp.syn() && !tcp.ack() && !tcp.rst();
        let existing = self.tcp_proxies.iter().find(|(_, proxy)| {
            if let Some(pending) = &proxy.pending_syn {
                return pending.guest == guest && pending.target == target;
            }
            let sock = self.sockets.get::<TcpSocket>(proxy.handle);
            sock.local_endpoint() == Some(target) && sock.remote_endpoint() == Some(guest)
        });
        if let Some((&id, proxy)) = existing {
            let Some(pending) = &proxy.pending_syn else {
                let handle = proxy.handle;
                let _ = self.phy.rx_from_guest.push_slice(frame);
                if tcp.rst() {
                    // A reset in SynReceived can return smoltcp to Listen. This
                    // host stream must never be reused for a different tuple.
                    self.drain_ingress();
                    if self.sockets.get::<TcpSocket>(handle).state() == TcpState::Listen {
                        self.remove_tcp_proxy(id);
                    }
                }
                return;
            };
            if tcp.rst() {
                self.remove_tcp_proxy(id);
                return;
            }
            if !syn || pending.isn == tcp.seq_number() {
                return;
            }
            // The guest reused the tuple for a different connection attempt.
            self.remove_tcp_proxy(id);
        }

        let guest_fwd = match dst {
            IpAddress::Ipv4(ip) => self
                .cfg
                .guest_fwds
                .iter()
                .position(|f| f.guest_ipv4 == u32::from(ip) && f.guest_port == target.port),
            IpAddress::Ipv6(_) => None,
        };
        let blocked = match dst {
            IpAddress::Ipv4(ip) => guest_fwd.is_none() && self.egress.is_blocked_v4(ip),
            IpAddress::Ipv6(ip) => self.is_ipv6_egress_blocked(ip),
        };
        if blocked {
            self.egress_blocked = self.egress_blocked.saturating_add(1);
            return;
        }
        let buf_sz = self.tcp_buffer_size();
        if !syn || frame.len() > usize::from(self.cfg.mtu) + 14 || !self.has_tcp_capacity(buf_sz) {
            // No listener: smoltcp can reset a stray segment or refused SYN.
            let _ = self.phy.rx_from_guest.push_slice(frame);
            return;
        }

        let result = match dst {
            IpAddress::Ipv4(_) if let Some(index) = guest_fwd => {
                connect_nonblocking_unix(&self.cfg.guest_fwds[index].unix_path)
            }
            IpAddress::Ipv4(ip) => {
                let ip = if ip == GATEWAY_IP { Ipv4Addr::LOCALHOST } else { ip };
                connect_nonblocking_ipv4(ip, target.port)
            }
            IpAddress::Ipv6(ip) => {
                let ip = if ip == GATEWAY_IPV6 || ip == GATEWAY_IPV6_LL { Ipv6Addr::LOCALHOST } else { ip };
                connect_nonblocking_ipv6(ip, target.port)
            }
        };
        let Ok((stream, connecting)) = result else {
            let _ = self.phy.rx_from_guest.push_slice(frame);
            return;
        };
        let pending = PendingSyn { guest, target, isn: tcp.seq_number(), frame: frame.into() };
        self.register_outbound_tcp(pending, stream, connecting, buf_sz);
    }

    fn register_outbound_tcp(
        &mut self,
        syn: PendingSyn,
        stream: HostStream,
        connecting: bool,
        buf_sz: usize,
    ) {
        let mut sock = TcpSocket::new(
            tcp::SocketBuffer::new(vec![0u8; buf_sz]),
            tcp::SocketBuffer::new(vec![0u8; buf_sz]),
        );
        configure_smol_tcp_socket(&mut sock);
        let host_fd = stream.as_raw_fd();
        let handle = self.sockets.add(sock);
        let id = self.alloc_id();
        let total_buf = buf_sz * 2;
        self.tcp_buf_bytes = self.tcp_buf_bytes.saturating_add(total_buf);
        self.tcp_proxies.insert(
            id,
            TcpProxy {
                handle,
                host: stream,
                host_fd,
                buf_bytes: total_buf,
                pending_syn: Some(syn),
                host_eof: false,
                guest_eof: false,
                read_interest: false,
                write_interest: connecting,
                last_activity: Instant::now(),
            },
        );
        if connecting {
            self.kq.add_tagged(host_fd, libc::EVFILT_WRITE, 0, make_tag(TAG_TCP_PROXY, id));
        } else {
            self.finish_tcp_connect(id, true);
        }
    }

    fn finish_tcp_connect(&mut self, id: usize, connected: bool) {
        // Drain older frames before creating a listener. Then consume exactly
        // this SYN before another connection to the same port can be opened.
        self.drain_ingress();
        let proxy = self.tcp_proxies.get_mut(&id).unwrap();
        let syn = proxy.pending_syn.take().unwrap();
        if proxy.write_interest {
            self.kq.del(proxy.host_fd, libc::EVFILT_WRITE);
            proxy.write_interest = false;
        }
        proxy.last_activity = Instant::now();
        let handle = proxy.handle;
        let listening = connected && self.sockets.get_mut::<TcpSocket>(handle).listen(syn.target).is_ok();
        if !listening {
            // Processing the saved SYN without a listener sends a reset.
            self.remove_tcp_proxy(id);
        }
        let _ = self.phy.rx_from_guest.push_slice(&syn.frame);
        self.drain_ingress();
        if listening && self.sockets.get::<TcpSocket>(handle).remote_endpoint() != Some(syn.guest) {
            // A malformed SYN must not leave a listener for a different guest port.
            self.remove_tcp_proxy(id);
        }
    }

    pub(super) fn accept_hostfwd_tcp(&mut self, idx: usize) -> bool {
        let mut accepted_any = false;
        loop {
            let buf_sz = self.tcp_buffer_size();
            if !self.has_tcp_capacity(buf_sz) {
                break;
            }
            let Some(listener) = self.listeners.get(idx) else {
                break;
            };
            let guest_port = listener.guest_port;
            let (stream, _peer) = match listener.listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(true);
            let _ = stream.set_nodelay(true);
            set_sock_nosigpipe(stream.as_raw_fd());
            set_sock_buf_sizes(stream.as_raw_fd());

            let local_port = self.alloc_ephemeral_port();
            let mut sock = TcpSocket::new(
                tcp::SocketBuffer::new(vec![0u8; buf_sz]),
                tcp::SocketBuffer::new(vec![0u8; buf_sz]),
            );
            configure_smol_tcp_socket(&mut sock);
            if sock.connect(self.iface.context(), (GUEST_IP, guest_port), (GATEWAY_IP, local_port)).is_err() {
                continue;
            }
            let host_fd = stream.as_raw_fd();
            let handle = self.sockets.add(sock);
            let id = self.alloc_id();
            let total_buf = buf_sz * 2;
            self.tcp_buf_bytes = self.tcp_buf_bytes.saturating_add(total_buf);
            // Arm EVFILT_READ once the guest completes the TCP handshake (`can_send()`),
            // preventing kevent spinning while in SynSent.
            self.tcp_proxies.insert(
                id,
                TcpProxy {
                    handle,
                    host: HostStream::Tcp(stream),
                    host_fd,
                    buf_bytes: total_buf,
                    pending_syn: None,
                    host_eof: false,
                    guest_eof: false,
                    read_interest: false,
                    write_interest: false,
                    last_activity: Instant::now(),
                },
            );
            accepted_any = true;
        }
        accepted_any
    }

    fn remove_tcp_proxy(&mut self, id: usize) {
        if let Some(proxy) = self.tcp_proxies.remove(&id) {
            if proxy.read_interest {
                self.kq.del(proxy.host_fd, libc::EVFILT_READ);
            }
            if proxy.write_interest {
                self.kq.del(proxy.host_fd, libc::EVFILT_WRITE);
            }
            self.tcp_buf_bytes = self.tcp_buf_bytes.saturating_sub(proxy.buf_bytes);
            self.sockets.remove(proxy.handle);
        }
    }

    /// Pumps a single TCP proxy `id`. When `try_host_read` is `true`, reads from the host
    /// socket (either because `kevent` reported `EVFILT_READ` or because `read_interest` just
    /// transitioned on); otherwise avoids redundant `read()` syscalls on idle sockets!
    pub(super) fn pump_one_tcp_proxy(&mut self, id: usize, try_host_read: bool) -> bool {
        let now = Instant::now();
        let mut remove = false;
        let mut smol_changed = false;

        if let Some(proxy) = self.tcp_proxies.get_mut(&id) {
            if proxy.pending_syn.is_some() {
                let connected = if now.duration_since(proxy.last_activity) >= TCP_HALF_OPEN_TIMEOUT {
                    false
                } else {
                    match check_connect_status(proxy.host_fd, proxy.host.is_unix()) {
                        ConnectStatus::Pending => return false,
                        ConnectStatus::Connected => true,
                        ConnectStatus::Failed => false,
                    }
                };
                self.finish_tcp_connect(id, connected);
                smol_changed = true;
            } else {
                let tag = make_tag(TAG_TCP_PROXY, id);
                let scratch = &mut self.tcp_scratch;
                let sock = self.sockets.get_mut::<TcpSocket>(proxy.handle);
                let state = sock.state();

                // 1. Guest -> Host (`smoltcp` recv -> BSD write).
                let mut want_write = false;
                while sock.can_recv() {
                    let mut wrote_any = false;
                    let mut host_err = false;
                    let _ = sock.recv(|data| {
                        if data.is_empty() {
                            return (0, ());
                        }
                        match proxy.host.write_bytes(data) {
                            Ok(0) => {
                                host_err = true;
                                (0, ())
                            }
                            Ok(n) => {
                                wrote_any = true;
                                (n, ())
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                want_write = true;
                                (0, ())
                            }
                            Err(_) => {
                                host_err = true;
                                (0, ())
                            }
                        }
                    });
                    if host_err {
                        sock.abort();
                        smol_changed = true;
                        break;
                    }
                    if wrote_any {
                        proxy.last_activity = now;
                        smol_changed = true;
                    } else {
                        break;
                    }
                }
                if want_write && !proxy.write_interest {
                    self.kq.add_tagged(proxy.host_fd, libc::EVFILT_WRITE, 0, tag);
                    proxy.write_interest = true;
                } else if !want_write && proxy.write_interest {
                    self.kq.del(proxy.host_fd, libc::EVFILT_WRITE);
                    proxy.write_interest = false;
                }

                // Guest half-closed (FIN received).
                if !proxy.guest_eof
                    && matches!(
                        state,
                        TcpState::CloseWait
                            | TcpState::LastAck
                            | TcpState::Closing
                            | TcpState::TimeWait
                            | TcpState::Closed
                    )
                {
                    proxy.guest_eof = true;
                    proxy.last_activity = now;
                    proxy.host.shutdown_write();
                }

                // 2. Host -> Guest: read when `kevent` reported readability OR when `can_send()`
                //    just unblocked an unarmed socket (e.g., newly established `hostfwd`).
                let just_unblocked = !proxy.host_eof
                    && !proxy.read_interest
                    && sock.can_send()
                    && sock.send_queue() < sock.send_capacity();
                if !proxy.host_eof && sock.can_send() && (try_host_read || just_unblocked) {
                    loop {
                        let space = sock.send_capacity().saturating_sub(sock.send_queue());
                        if space == 0 {
                            break;
                        }
                        let want = space.min(scratch.len());
                        match proxy.host.read_bytes(&mut scratch[..want]) {
                            Ok(0) => {
                                proxy.host_eof = true;
                                proxy.last_activity = now;
                                if proxy.read_interest {
                                    self.kq.del(proxy.host_fd, libc::EVFILT_READ);
                                    proxy.read_interest = false;
                                }
                                sock.close();
                                smol_changed = true;
                                break;
                            }
                            Ok(n) => {
                                proxy.last_activity = now;
                                let _ = sock.send_slice(&scratch[..n]);
                                smol_changed = true;
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => {
                                proxy.host_eof = true;
                                if proxy.read_interest {
                                    self.kq.del(proxy.host_fd, libc::EVFILT_READ);
                                    proxy.read_interest = false;
                                }
                                sock.abort();
                                smol_changed = true;
                                break;
                            }
                        }
                    }
                }

                // Manage EVFILT_READ backpressure so kevent never busy-spins when smoltcp TX is full.
                if !proxy.host_eof {
                    let want_read = sock.can_send() && sock.send_queue() < sock.send_capacity();
                    if want_read && !proxy.read_interest {
                        self.kq.add_tagged(proxy.host_fd, libc::EVFILT_READ, 0, tag);
                        proxy.read_interest = true;
                    } else if !want_read && proxy.read_interest {
                        self.kq.del(proxy.host_fd, libc::EVFILT_READ);
                        proxy.read_interest = false;
                    }
                }

                let final_state = sock.state();
                let idle = now.saturating_duration_since(proxy.last_activity);
                if proxy.idle_limit(final_state).is_some_and(|limit| idle >= limit) {
                    sock.abort();
                    smol_changed = true;
                    remove = true;
                } else if final_state == TcpState::Closed
                    || (final_state == TcpState::TimeWait && proxy.guest_eof && proxy.host_eof)
                {
                    remove = true;
                }
            }
        }

        if remove {
            self.remove_tcp_proxy(id);
        }
        smol_changed
    }

    /// Pumps only TCP proxies that have pending guest data, newly available TX capacity,
    /// or closed/expired states (zero `read()` syscalls on idle established sockets!).
    pub(super) fn pump_guest_dirty_tcp_proxies(&mut self) -> bool {
        if self.tcp_proxies.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut to_pump = Vec::new();
        for (&id, proxy) in &self.tcp_proxies {
            let sock = self.sockets.get::<TcpSocket>(proxy.handle);
            let state = sock.state();
            let idle = now.saturating_duration_since(proxy.last_activity);
            let expired = proxy.idle_limit(state).is_some_and(|limit| idle >= limit);
            if proxy.pending_syn.is_some() {
                // Its smoltcp socket stays Closed until EVFILT_WRITE confirms connect.
                if expired {
                    to_pump.push(id);
                }
                continue;
            }
            let needs_guest_drain = sock.can_recv();
            let needs_eof_sync = !proxy.guest_eof
                && matches!(
                    state,
                    TcpState::CloseWait
                        | TcpState::LastAck
                        | TcpState::Closing
                        | TcpState::TimeWait
                        | TcpState::Closed
                );
            let needs_read_rearm = !proxy.host_eof
                && !proxy.read_interest
                && sock.can_send()
                && sock.send_queue() < sock.send_capacity();
            let needs_reap = state == TcpState::Closed
                || (state == TcpState::TimeWait && proxy.guest_eof && proxy.host_eof)
                || expired;
            if needs_guest_drain || needs_eof_sync || needs_read_rearm || needs_reap {
                to_pump.push(id);
            }
        }
        let mut any_smol_changed = false;
        for id in to_pump {
            if self.pump_one_tcp_proxy(id, false) {
                any_smol_changed = true;
            }
        }
        any_smol_changed
    }
}

fn alloc_unused_udp_session_port(cursor: &mut u16, listeners: &[HostFwdUdpListener]) -> Option<u16> {
    for _ in 0..16_384 {
        let port = *cursor;
        *cursor = if port >= 65_534 { 49_152 } else { port + 1 };
        if !listeners.iter().any(|u| u.sessions.contains_key(&port)) {
            return Some(port);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::net::tests::{build_arp_request, build_guest_tcp};
    use crate::virtio::net::{DEFAULT_GUEST_MAC, GATEWAY_MAC, VirtioNetConfig};
    use smoltcp::wire::{EthernetAddress, EthernetFrame, EthernetProtocol, Ipv4Packet, TcpControl, TcpRepr};
    use std::os::unix::net::UnixStream;

    fn segment(port: u16, control: TcpControl) -> Vec<u8> {
        build_guest_tcp(
            EthernetAddress(DEFAULT_GUEST_MAC),
            GATEWAY_MAC,
            GUEST_IP,
            GATEWAY_IP,
            TcpRepr {
                src_port: port,
                dst_port: 443,
                control,
                seq_number: TcpSeqNumber(123),
                ack_number: None,
                window_len: 4096,
                window_scale: None,
                max_seg_size: Some(1460),
                sack_permitted: false,
                sack_ranges: [None; 3],
                timestamp: None,
                payload: &[],
            },
        )
    }

    /// Keep completion under test control, independent of how fast a local connect finishes.
    fn pending(stack: &mut NetStack, port: u16) -> (usize, UnixStream) {
        let (host, peer) = UnixStream::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        let guest = IpEndpoint::new(GUEST_IP.into(), port);
        let syn = PendingSyn {
            guest,
            target: IpEndpoint::new(GATEWAY_IP.into(), 443),
            isn: TcpSeqNumber(123),
            frame: segment(port, TcpControl::Syn).into(),
        };
        stack.register_outbound_tcp(syn, HostStream::Unix(host), true, TCP_BUF_SMALL);
        let (&id, _) = stack
            .tcp_proxies
            .iter()
            .find(|(_, p)| p.pending_syn.as_ref().is_some_and(|s| s.guest == guest))
            .unwrap();
        (id, peer)
    }

    #[test]
    fn only_a_connected_upstream_gets_a_syn_ack_even_with_earlier_queued_frames() {
        let mut stack = NetStack::new(VirtioNetConfig { host_loopback: true, ..Default::default() }).unwrap();
        let (first, _peer1) = pending(&mut stack, 50001);
        let (second, _peer2) = pending(&mut stack, 50002);
        stack.ingest_guest_frame(&segment(50001, TcpControl::Syn));
        stack.poll_after_tx(true, false);
        assert!(stack.tx_to_guest_is_empty());
        assert_eq!(stack.tcp_proxies.len(), 2, "SYN retransmission opened another host stream");

        let arp = build_arp_request(EthernetAddress(DEFAULT_GUEST_MAC), GUEST_IP, GATEWAY_IP);
        stack.ingest_guest_frame(&arp);
        stack.ingest_guest_frame(&arp);
        stack.finish_tcp_connect(second, true);
        assert!(stack.phy.rx_from_guest.is_empty());
        let socket = stack.sockets.get::<TcpSocket>(stack.tcp_proxies[&second].handle);
        assert_eq!(socket.state(), TcpState::SynReceived);
        assert_eq!(socket.remote_endpoint().unwrap().port, 50002);
        stack.finish_tcp_connect(first, false);
        stack.poll_after_tx(true, false);
        assert_eq!(stack.tcp_proxies.len(), 1);
        for _ in 0..2 {
            let frame = stack.pop_tx_to_guest().unwrap();
            assert_eq!(EthernetFrame::new_checked(&frame).unwrap().ethertype(), EthernetProtocol::Arp);
        }
        let mut replies = Vec::new();
        for frame in stack.drain_tx_to_guest() {
            let ip = Ipv4Packet::new_checked(&frame[14..]).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            replies.push((tcp.dst_port(), tcp.syn() && tcp.ack(), tcp.rst()));
        }
        replies.sort_unstable();
        assert_eq!(replies, [(50001, false, true), (50002, true, false)]);
    }

    #[test]
    fn pending_connect_cancellation_and_timeout_release_the_tcp_budget() {
        let mut stack = NetStack::new(VirtioNetConfig::default()).unwrap();
        let (_, _peer1) = pending(&mut stack, 50001);
        stack.ingest_guest_frame(&segment(50001, TcpControl::Rst));
        assert!(stack.tcp_proxies.is_empty());
        assert!(stack.tx_to_guest_is_empty());
        let (id, _peer2) = pending(&mut stack, 50002);
        stack.tcp_proxies.get_mut(&id).unwrap().last_activity -= TCP_HALF_OPEN_TIMEOUT;
        assert_eq!(stack.poll_timeout(), Some(Duration::ZERO));
        stack.poll_after_tx(false, false);
        assert!(stack.tcp_proxies.is_empty());
        assert_eq!(stack.tcp_buf_bytes, 0);
        let frame = stack.pop_tx_to_guest().unwrap();
        let ip = Ipv4Packet::new_checked(&frame[14..]).unwrap();
        let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
        assert!(tcp.rst() && !tcp.syn());
        assert_eq!(tcp.dst_port(), 50002);
    }

    #[test]
    fn hostfwd_udp_enforces_src_port_and_allocates_unique_gw_ports_across_rules() {
        use std::collections::HashMap;
        use std::net::UdpSocket;
        use std::os::fd::OwnedFd;

        let mut stack = NetStack::new(VirtioNetConfig::default()).unwrap();
        let sock_a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client_a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client_b = UdpSocket::bind("127.0.0.1:0").unwrap();
        client_a.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        client_b.set_read_timeout(Some(Duration::from_millis(200))).unwrap();

        let bound_a = sock_a.local_addr().unwrap().port();
        let bound_b = sock_b.local_addr().unwrap().port();
        let fd_a = OwnedFd::from(sock_a);
        let fd_b = OwnedFd::from(sock_b);
        stack.udp_listeners.push(HostFwdUdpListener {
            fd: fd_a,
            bound_port: bound_a,
            guest_port: 5353,
            sessions: HashMap::new(),
        });
        stack.udp_listeners.push(HostFwdUdpListener {
            fd: fd_b,
            bound_port: bound_b,
            guest_port: 6363,
            sessions: HashMap::new(),
        });

        let gw_a = alloc_unused_udp_session_port(&mut stack.next_udp_session_port, &stack.udp_listeners)
            .expect("allocate gw port a");
        stack.udp_listeners[0].sessions.insert(gw_a, (client_a.local_addr().unwrap(), Instant::now()));

        // Rewind cursor to gw_a; allocator must skip gw_a used by listener 0 when allocating for listener 1.
        stack.next_udp_session_port = gw_a;
        let gw_b = alloc_unused_udp_session_port(&mut stack.next_udp_session_port, &stack.udp_listeners)
            .expect("allocate gw port b");
        assert_ne!(gw_a, gw_b, "gw_port must be unique across all hostfwd UDP listeners");
        stack.udp_listeners[1].sessions.insert(gw_b, (client_b.local_addr().unwrap(), Instant::now()));

        // Wrong guest src_port must be rejected and never reach client_a.
        assert!(!stack.try_send_hostfwd_udp_reply(6363, gw_a, b"spoofed"));
        let mut buf = [0u8; 32];
        assert!(client_a.recv(&mut buf).is_err());

        // Matching guest src_port succeeds and delivers payload to client_a.
        assert!(stack.try_send_hostfwd_udp_reply(5353, gw_a, b"legit"));
        let n = client_a.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"legit");
    }
}
