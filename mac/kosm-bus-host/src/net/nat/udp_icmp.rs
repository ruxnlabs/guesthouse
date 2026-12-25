// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Peer-pinned outbound UDP NAT, and bounded `hostfwd` UDP sessions.

use super::dns_udp::DNS_IDLE_TIMEOUT;
use super::sockets::{open_udp_client, recvfrom_addr, sendto_addr};
use super::tags::{TAG_UDP_NAT, make_tag};
use super::{ConnectionInstant, NetEngine};
use crate::fd::{AsRawFd, OwnedFd};
use crate::net::dhcp_dns::{GUEST_IPV4, GW_IPV4, GW_MAC, build_ipv4_udp_frame, build_ipv6_udp_frame};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::time::Duration;

const MAX_HOSTFWD_UDP_SESSIONS: usize = 256;

/// RFC 4787 asks for two minutes at least.
pub(super) const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const ICMP_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct HostFwdUdpSocket {
    pub(super) id: usize,
    pub(super) fd: OwnedFd,
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) host_port: u16,
    pub(super) guest_port: u16,
    /// Maps ephemeral virtual gateway source port -> remote host SocketAddr + last activity.
    pub(super) sessions: HashMap<u16, (SocketAddr, ConnectionInstant)>,
}

/// Strictly peer-pinned UDP NAT flow key `(guest_ip, guest_port, target_peer)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct UdpNatKey {
    guest_ip: IpAddr,
    guest_port: u16,
    target: SocketAddr,
}

pub(super) struct UdpNatEntry {
    id: usize,
    key: UdpNatKey,
    orig_dst_ip: IpAddr,
    pub(super) fd: OwnedFd,
    is_ipv6: bool,
    pub(super) last_used: ConnectionInstant,
}

impl NetEngine {
    // -----------------------------------------------------------------------
    // Peer-Pinned Outbound UDP NAT & Bounded HostFwd UDP
    // -----------------------------------------------------------------------

    pub(super) fn forward_guest_udp(
        &mut self,
        guest_ip: IpAddr,
        guest_port: u16,
        orig_dst_ip: IpAddr,
        target: SocketAddr,
        payload: &[u8],
    ) {
        let key = UdpNatKey { guest_ip, guest_port, target };
        let fd = if let Some(&id) = self.udp_by_key.get(&key) {
            if let Some(entry) = self.udp_by_id.get_mut(&id) {
                entry.last_used = ConnectionInstant::now();
                entry.fd.as_raw_fd()
            } else {
                return;
            }
        } else {
            if self.udp_by_id.len() >= self.budget.max_udp
                || self.total_nat_sockets() >= self.budget.total_sockets
            {
                self.reap_expired_dgrams();
                if (self.udp_by_id.len() >= self.budget.max_udp
                    || self.total_nat_sockets() >= self.budget.total_sockets)
                    && let Some(oldest_id) = self.udp_by_id.values().min_by_key(|e| e.last_used).map(|e| e.id)
                    && let Some(old) = self.udp_by_id.remove(&oldest_id)
                {
                    self.kq.delete_read(old.fd.as_raw_fd());
                    self.udp_by_key.remove(&old.key);
                }
                if self.total_nat_sockets() >= self.budget.total_sockets {
                    return;
                }
            }

            let is_ipv6 = target.is_ipv6();
            let Ok(sock_fd) = open_udp_client(is_ipv6, self.reach.interface()) else {
                return;
            };
            let id = self.alloc_id();
            if self.kq.add_read(sock_fd.as_raw_fd(), make_tag(TAG_UDP_NAT, id)).is_err() {
                return;
            }
            let raw = sock_fd.as_raw_fd();
            self.udp_by_key.insert(key, id);
            self.udp_by_id.insert(
                id,
                UdpNatEntry {
                    id,
                    key,
                    orig_dst_ip,
                    fd: sock_fd,
                    is_ipv6,
                    last_used: ConnectionInstant::now(),
                },
            );
            raw
        };

        match sendto_addr(fd, payload, target) {
            Ok(_) => {
                self.stats.udp_packets_nat.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => self.note_if_cut(&err),
        }
    }

    pub(super) fn read_udp_nat(&mut self, id: usize) {
        let Some((fd, key, orig_dst_ip, is_ipv6)) = self.udp_by_id.get_mut(&id).map(|e| {
            e.last_used = ConnectionInstant::now();
            (e.fd.as_raw_fd(), e.key, e.orig_dst_ip, e.is_ipv6)
        }) else {
            return;
        };

        for _ in 0..32 {
            let Some((len, peer)) = recvfrom_addr(fd, &mut self.dgram_scratch) else {
                break;
            };
            // Strict peer pinning: drop spoofed datagrams from any third-party (ip, port).
            if peer != key.target {
                self.stats.udp_spoof_dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let payload = &self.dgram_scratch[..len];
            let frame_opt = match (is_ipv6, key.guest_ip, orig_dst_ip) {
                (false, IpAddr::V4(g_ip), IpAddr::V4(src_ip)) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    build_ipv4_udp_frame(
                        GW_MAC,
                        self.guest_mac,
                        src_ip,
                        g_ip,
                        key.target.port(),
                        key.guest_port,
                        self.ip_id,
                        payload,
                    )
                }
                (true, IpAddr::V6(g_ip), IpAddr::V6(src_ip)) => build_ipv6_udp_frame(
                    GW_MAC,
                    self.guest_mac,
                    src_ip,
                    g_ip,
                    key.target.port(),
                    key.guest_port,
                    payload,
                ),
                _ => None,
            };
            if let Some(frame) = frame_opt {
                self.dev.tx_sink.send_frame(&frame);
            }
        }
    }

    fn alloc_hostfwd_udp_gw_port(&mut self) -> Option<u16> {
        for _ in 0..16_384 {
            let port = self.next_ephemeral_port;
            self.next_ephemeral_port = if port >= 65_534 { 49_152 } else { port + 1 };
            if !self.hostfwd_udp.iter().any(|rule| rule.sessions.contains_key(&port)) {
                return Some(port);
            }
        }
        None
    }

    pub(super) fn read_hostfwd_udp(&mut self, id: usize) {
        let Some(pos) = self.hostfwd_udp.iter().position(|u| u.id == id) else {
            return;
        };
        let (fd, guest_port) = (self.hostfwd_udp[pos].fd.as_raw_fd(), self.hostfwd_udp[pos].guest_port);

        for _ in 0..32 {
            let Some((len, peer)) = recvfrom_addr(fd, &mut self.dgram_scratch) else {
                break;
            };
            let existing = self.hostfwd_udp[pos].sessions.iter_mut().find(|(_, (sa, _))| *sa == peer).map(
                |(&port, (_, last))| {
                    *last = ConnectionInstant::now();
                    port
                },
            );
            let gw_port = if let Some(port) = existing {
                port
            } else {
                {
                    let u = &mut self.hostfwd_udp[pos];
                    if u.sessions.len() >= MAX_HOSTFWD_UDP_SESSIONS
                        && let Some(oldest_port) =
                            u.sessions.iter().min_by_key(|(_, (_, ts))| *ts).map(|(&p, _)| p)
                    {
                        u.sessions.remove(&oldest_port);
                    }
                }
                // Allocate a gateway port unique across all `hostfwd_udp` rules so wrap-around
                // or multiple rules can never collide on the same virtual gateway port.
                let Some(port) = self.alloc_hostfwd_udp_gw_port() else {
                    continue;
                };
                self.hostfwd_udp[pos].sessions.insert(port, (peer, ConnectionInstant::now()));
                port
            };
            let payload = &self.dgram_scratch[..len];
            self.ip_id = self.ip_id.wrapping_add(1);
            if let Some(frame) = build_ipv4_udp_frame(
                GW_MAC,
                self.guest_mac,
                GW_IPV4,
                GUEST_IPV4,
                gw_port,
                guest_port,
                self.ip_id,
                payload,
            ) {
                self.dev.tx_sink.send_frame(&frame);
            }
        }
    }

    pub(super) fn try_send_hostfwd_udp_reply(
        &mut self,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
    ) -> bool {
        for u in &mut self.hostfwd_udp {
            if u.guest_port == src_port
                && let Some((peer, last)) = u.sessions.get_mut(&dst_port)
            {
                *last = ConnectionInstant::now();
                let _ = sendto_addr(u.fd.as_raw_fd(), payload, *peer);
                return true;
            }
        }
        false
    }

    pub(super) fn reap_expired_dgrams(&mut self) {
        if self.held.is_some() {
            return;
        }
        #[cfg(windows)]
        if let Some(carried) = &mut self.carried {
            carried.forget_idle();
        }
        if self.dns_pending.is_empty()
            && self.udp_by_id.is_empty()
            && self.icmp_by_id.is_empty()
            && self.hostfwd_udp.is_empty()
        {
            return;
        }
        let now = ConnectionInstant::now();
        let mut expired = std::mem::take(&mut self.reap_id_scratch);

        if !self.dns_pending.is_empty() {
            expired.clear();
            expired.extend(
                self.dns_pending
                    .values()
                    .filter(|e| now.duration_since(e.created) >= DNS_IDLE_TIMEOUT)
                    .map(|e| e.id),
            );
            for &id in &expired {
                if let Some(entry) = self.dns_pending.remove(&id) {
                    self.kq.delete_read(entry.fd.as_raw_fd());
                }
            }
        }

        if !self.udp_by_id.is_empty() {
            expired.clear();
            expired.extend(
                self.udp_by_id
                    .values()
                    .filter(|e| now.duration_since(e.last_used) >= UDP_IDLE_TIMEOUT)
                    .map(|e| e.id),
            );
            for &id in &expired {
                if let Some(entry) = self.udp_by_id.remove(&id) {
                    self.kq.delete_read(entry.fd.as_raw_fd());
                    self.udp_by_key.remove(&entry.key);
                }
            }
        }

        if !self.icmp_by_id.is_empty() {
            expired.clear();
            expired.extend(
                self.icmp_by_id
                    .values()
                    .filter(|e| now.duration_since(e.last_used) >= ICMP_IDLE_TIMEOUT)
                    .map(|e| e.id),
            );
            for &id in &expired {
                if let Some(entry) = self.icmp_by_id.remove(&id) {
                    self.kq.delete_read(entry.fd.as_raw_fd());
                    self.icmp_by_key.remove(&(entry.guest_ip, entry.target_ip, entry.orig_ident));
                }
            }
        }

        expired.clear();
        self.reap_id_scratch = expired;

        for u in &mut self.hostfwd_udp {
            u.sessions.retain(|_, (_, last)| now.duration_since(*last) < UDP_IDLE_TIMEOUT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetHostFwd;
    use crate::net::nat::PreboundHostFwds;
    use crate::net::tests::{TempDir, prepare_test_engine};
    use std::net::{Ipv4Addr, UdpSocket};
    use std::time::Instant;

    #[test]
    fn hostfwd_udp_allocates_unique_gw_ports_across_rules_and_enforces_src_port() {
        let dir = TempDir::new("hostfwd_udp_multi");
        let (_shm, stats, mut engine, _) = prepare_test_engine(&dir, 1);
        let forwards = PreboundHostFwds::bind(&[
            NetHostFwd { host_port: 0, guest_port: 9001, udp: true },
            NetHostFwd { host_port: 0, guest_port: 9002, udp: true },
        ])
        .unwrap();
        let host_port_0 = forwards.bound_ports()[0].0;
        let host_port_1 = forwards.bound_ports()[1].0;
        engine.hostfwd_udp = forwards.udp;

        let client0 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client1 = UdpSocket::bind("127.0.0.1:0").unwrap();
        client0.set_read_timeout(Some(Duration::from_millis(80))).unwrap();
        client1.set_read_timeout(Some(Duration::from_millis(80))).unwrap();

        // Force both rules to start from the exact same `next_ephemeral_port` so rule 1
        // must skip the gateway port already held by rule 0.
        engine.next_ephemeral_port = 55_000;
        client0.send_to(b"hello-0", (Ipv4Addr::LOCALHOST, host_port_0)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while engine.hostfwd_udp[0].sessions.is_empty() {
            assert!(Instant::now() < deadline, "rule 0 never received datagram");
            engine.read_hostfwd_udp(0);
            std::thread::sleep(Duration::from_millis(2));
        }
        let gw_port_0 = *engine.hostfwd_udp[0].sessions.keys().next().unwrap();
        assert_eq!(gw_port_0, 55_000);

        engine.next_ephemeral_port = gw_port_0;
        client1.send_to(b"hello-1", (Ipv4Addr::LOCALHOST, host_port_1)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while engine.hostfwd_udp[1].sessions.is_empty() {
            assert!(Instant::now() < deadline, "rule 1 never received datagram");
            engine.read_hostfwd_udp(1);
            std::thread::sleep(Duration::from_millis(2));
        }
        let gw_port_1 = *engine.hostfwd_udp[1].sessions.keys().next().unwrap();
        assert_ne!(gw_port_1, gw_port_0, "two UDP hostfwd rules must never collide on gw_port");
        assert_eq!(gw_port_1, 55_001);

        let guest_mac = engine.guest_mac;
        let send_guest_udp = |engine: &mut NetEngine, src_port: u16, dst_port: u16, payload: &[u8]| {
            let frame =
                build_ipv4_udp_frame(guest_mac, GW_MAC, GUEST_IPV4, GW_IPV4, src_port, dst_port, 1, payload)
                    .unwrap();
            engine.process_guest_frame(&frame);
        };

        // Replies from the wrong guest source port must NOT match either hostfwd rule.
        let blocked_before = stats.blocked_loopback.load(Ordering::Relaxed);
        send_guest_udp(&mut engine, 9002, gw_port_0, b"wrong-port-for-0");
        send_guest_udp(&mut engine, 12345, gw_port_0, b"random-port-for-0");
        send_guest_udp(&mut engine, 9001, gw_port_1, b"wrong-port-for-1");
        assert_eq!(stats.blocked_loopback.load(Ordering::Relaxed), blocked_before + 3);
        let mut buf = [0u8; 64];
        assert!(client0.recv_from(&mut buf).is_err(), "mismatched src_port must not reach client0");
        assert!(client1.recv_from(&mut buf).is_err(), "mismatched src_port must not reach client1");

        // Replies from each rule's matching `guest_port` must reach only the right host client.
        send_guest_udp(&mut engine, 9001, gw_port_0, b"reply-0");
        send_guest_udp(&mut engine, 9002, gw_port_1, b"reply-1");

        client0.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        client1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (n0, _) = client0.recv_from(&mut buf).expect("valid reply for rule 0");
        assert_eq!(&buf[..n0], b"reply-0");
        let (n1, _) = client1.recv_from(&mut buf).expect("valid reply for rule 1");
        assert_eq!(&buf[..n1], b"reply-1");
    }
}
