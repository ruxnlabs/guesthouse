// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A guest that is held, as its machine is paused. It answers nothing, and after two minutes of that all its
//! connections would be cut. So their clock stands still with it.

use super::{ConnectionInstant, NetEngine};
use smoltcp::time::Instant as SmolInstant;

pub(super) struct Held {
    since: ConnectionInstant,
    /// What the clock of the connections says until the guest goes on.
    pub(super) time: SmolInstant,
}

impl NetEngine {
    /// Stops the clock of the connections with the guest, or has it go on where it was.
    pub(super) fn look_whether_the_guest_is_held(&mut self) {
        #[cfg(unix)]
        let is_held = self.paused.load(std::sync::atomic::Ordering::Acquire);
        #[cfg(windows)]
        let is_held = self.tx_rings.as_ref().expect("tx_rings present").guest_is_held();
        match (&self.held, is_held) {
            (None, true) => {
                self.held = Some(Held { since: ConnectionInstant::now(), time: self.smol_now() });
            }
            (Some(held), false) => {
                let stood = held.since.elapsed();
                self.held = None;
                self.start_time += stood;
                // What came meanwhile was just now.
                for conn in self.tcp_conns.values_mut() {
                    conn.last_activity += stood.min(conn.last_activity.elapsed());
                    if let Some(pending) = &mut conn.pending_syn {
                        pending.deadline += stood;
                    }
                }
                let sessions = self.hostfwd_udp.iter_mut().flat_map(|forward| forward.sessions.values_mut());
                let others = (self.udp_by_id.values_mut().map(|entry| &mut entry.last_used))
                    .chain(self.icmp_by_id.values_mut().map(|entry| &mut entry.last_used))
                    .chain(self.dns_pending.values_mut().map(|entry| &mut entry.created))
                    .chain(sessions.map(|(_, last)| last));
                for time in others {
                    *time += stood.min(time.elapsed());
                }
                #[cfg(windows)]
                if let Some(carried) = &mut self.carried {
                    carried.stood_still(stood);
                }
            }
            _ => {}
        }
        #[cfg(all(unix, test))]
        self.stats.clock_stopped.store(self.held.is_some(), std::sync::atomic::Ordering::Release);
    }
}

#[cfg(all(unix, test))]
#[test]
fn only_the_vmm_can_stop_datagram_lookup_and_connect_deadlines() {
    use super::tcp::PendingSyn;
    use super::tests_v6::Nat;
    use crate::net::dhcp_dns::{DNS_IPV4, GUEST_IPV4, GW_IPV4, GW_IPV6_ULA, GW_MAC, build_ipv4_udp_frame};
    use std::net::{TcpListener, UdpSocket};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let mut nat = Nat::new(true);
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = server.local_addr().unwrap();
    nat.engine.apply_test_overrides(Vec::new(), Some(vec![to]));
    let query = b"\x00\x01\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x01a\x00\x00\x01\x00\x01";
    for (address, port) in [(GW_IPV4, to.port()), (DNS_IPV4, 53)] {
        let frame =
            build_ipv4_udp_frame(nat.engine.guest_mac, GW_MAC, GUEST_IPV4, address, 20_000, port, 1, query)
                .unwrap();
        nat.engine.process_guest_frame(&frame);
    }
    let tcp = TcpListener::bind("[::1]:0").unwrap();
    nat.tcp_pkt(GW_IPV6_ULA, tcp.local_addr().unwrap().port(), 41_000, 100, 0x02);
    nat.shm.net_header().held().store(1, Ordering::Release);
    let engine = &mut nat.engine;
    let past = ConnectionInstant::now() - Duration::from_secs(200);
    engine.start_time = past;
    engine.udp_by_id.values_mut().next().unwrap().last_used = past;
    engine.dns_pending.values_mut().next().unwrap().created = past;
    engine.tcp_conns.values_mut().next().unwrap().pending_syn =
        Some(PendingSyn { frame: Box::default(), isn: 100, deadline: past + Duration::from_secs(5) });
    engine.look_whether_the_guest_is_held();
    assert!(engine.held.is_none());
    engine.paused.store(true, Ordering::Release);
    engine.look_whether_the_guest_is_held();
    assert_eq!(engine.compute_wait_timeout(), None);
    engine.held.as_mut().unwrap().since = past;
    engine.look_whether_the_guest_is_held();
    engine.reap_expired_dgrams();
    engine.paused.store(false, Ordering::Release);
    engine.look_whether_the_guest_is_held();
    engine.reap_expired_dgrams();
    engine.reap_closed_tcp();
    assert_eq!((engine.udp_by_id.len(), engine.dns_pending.len(), engine.tcp_conns.len()), (1, 1, 1));
    let syn = engine.tcp_conns.values().next().unwrap().pending_syn.as_ref().unwrap();
    assert!(syn.deadline > ConnectionInstant::now());
    assert!(engine.compute_wait_timeout().is_some());
}
