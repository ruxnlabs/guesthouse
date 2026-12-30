// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Regression tests for bridged partial TX checksum placement and reset cleanup.

use super::super::bridge::{NetHelperFrameBridge, TxOffload};
use super::super::dhcp_dns::{ETH_P_IP, IPPROTO_TCP, internet_checksum};
use super::super::helper::{BoundNetHelper, NetHelperConfig};
use super::super::helper_test_support::TempDir;
use super::*;
use crate::NetConfig;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn wait_until(what: &str, limit: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

fn fold_u32(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

fn sum_be_words(bytes: &[u8]) -> u32 {
    bytes.as_chunks::<2>().0.iter().fold(0u32, |acc, &c| acc.wrapping_add(u32::from(u16::from_be_bytes(c))))
}

/// Builds an Ethernet + outer IPv4(GRE proto 47) + 4B GRE + inner IPv4 + inner TCP frame where
/// the inner TCP checksum field holds the folded pseudo-header sum (standard VirtIO NEEDS_CSUM).
fn build_gre_inner_tcp_partial_frame() -> (Vec<u8>, u16, u16) {
    let inner_tcp_len = 20 + 6;
    let inner_ip_len = 20 + inner_tcp_len;
    let gre_len = 4;
    let outer_ip_len = 20 + gre_len + inner_ip_len;
    let mut f = vec![0u8; 14 + outer_ip_len];
    // Outer Ethernet + IPv4 (proto = 47 GRE) with valid outer IPv4 header checksum.
    f[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
    let oip = 14;
    f[oip] = 0x45;
    f[oip + 2..oip + 4].copy_from_slice(&(outer_ip_len as u16).to_be_bytes());
    f[oip + 8] = 64;
    f[oip + 9] = 47; // GRE
    f[oip + 12..oip + 16].copy_from_slice(&[10, 0, 2, 15]);
    f[oip + 16..oip + 20].copy_from_slice(&[198, 51, 100, 1]);
    let ocsum = internet_checksum(&f[oip..oip + 20]);
    f[oip + 10..oip + 12].copy_from_slice(&ocsum.to_be_bytes());

    // 4-byte GRE header carrying IPv4 (0x0800).
    let gre = oip + 20;
    f[gre + 2..gre + 4].copy_from_slice(&ETH_P_IP.to_be_bytes());

    // Inner IPv4 (proto = TCP) with valid inner IPv4 header checksum.
    let iip = gre + gre_len;
    f[iip] = 0x45;
    f[iip + 2..iip + 4].copy_from_slice(&(inner_ip_len as u16).to_be_bytes());
    f[iip + 8] = 64;
    f[iip + 9] = IPPROTO_TCP;
    f[iip + 12..iip + 16].copy_from_slice(&[172, 16, 0, 1]);
    f[iip + 16..iip + 20].copy_from_slice(&[172, 16, 0, 2]);
    let icsum = internet_checksum(&f[iip..iip + 20]);
    f[iip + 10..iip + 12].copy_from_slice(&icsum.to_be_bytes());

    // Inner TCP segment seeded with folded inner pseudo-header sum at offset 16.
    let itcp = iip + 20;
    f[itcp..itcp + 2].copy_from_slice(&40000u16.to_be_bytes());
    f[itcp + 2..itcp + 4].copy_from_slice(&80u16.to_be_bytes());
    f[itcp + 12] = 0x50;
    f[itcp + 20..itcp + 26].copy_from_slice(b"gre123");
    let pseudo = fold_u32(
        sum_be_words(&f[iip + 12..iip + 20])
            .wrapping_add(u32::from(IPPROTO_TCP))
            .wrapping_add(inner_tcp_len as u32),
    );
    f[itcp + 16..itcp + 18].copy_from_slice(&pseudo.to_be_bytes());
    (f, itcp as u16, 16)
}

/// Sends these frames with their `(csum_start, csum_offset)` through a bridged helper, and gives the first `count`
/// that come out.
fn sent_to_the_network(frames: &[(&[u8], u16, u16)], count: usize) -> Vec<Vec<u8>> {
    struct CaptureBackend {
        wake: PipePair,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
    }
    impl BridgedBackend for CaptureBackend {
        fn wake_fd(&self) -> RawFd {
            self.wake.read_fd()
        }
        fn drain_wake(&self) {
            self.wake.drain();
        }
        fn read_packet(&mut self, _buf: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }
        fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
            self.sent.lock().unwrap().push(frame.to_vec());
            Ok(())
        }
        fn max_packet_size(&self) -> usize {
            1514
        }
        fn mtu(&self) -> u32 {
            1500
        }
    }

    let sent = Arc::new(Mutex::new(Vec::new()));
    let backend = Box::new(CaptureBackend { wake: PipePair::new().unwrap(), sent: Arc::clone(&sent) });
    let dir = TempDir::new("bridged_csum");
    let sock_path = dir.path().join("net.sock");
    let bound = BoundNetHelper::bind_with_bridged(
        NetHelperConfig {
            socket_path: sock_path.clone(),
            net: NetConfig { num_queues: 1, ..NetConfig::default() },
            bridge_interface: Some("mock0".to_owned()),
        },
        backend,
    )
    .unwrap();
    let stop = bound.stop_handle();
    let worker = thread::spawn(move || bound.run());
    let bridge = NetHelperFrameBridge::connect(
        dir.path(),
        &sock_path,
        [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
        1500,
        false,
        Arc::new(|| {}),
    )
    .unwrap();
    {
        let mut batch = bridge.tx_batch();
        for &(frame, csum_start, csum_offset) in frames {
            let offload = TxOffload {
                flags: GH_NET_DESC_F_NEEDS_CSUM,
                hdr_len: 0,
                csum_start,
                csum_offset,
                gso_size: 0,
            };
            assert_eq!(batch.push_with_offload(frame, offload), crate::net::FramePush::Sent);
        }
    }
    wait_until("the frames", Duration::from_secs(2), || sent.lock().unwrap().len() >= count);
    thread::sleep(Duration::from_millis(20));
    let frames = std::mem::take(&mut *sent.lock().unwrap());
    drop(bridge);
    stop.stop();
    assert!(worker.join().unwrap().is_ok());
    assert_eq!(frames.len(), count);
    frames
}

/// Whether the checksum of the TCP segment at `tcp` is right for the IPv4 header at `ip`.
fn is_tcp_sum_right(frame: &[u8], ip: usize, tcp: usize) -> bool {
    let segment = &frame[tcp..];
    let mut sum = sum_be_words(&frame[ip + 12..ip + 20])
        .wrapping_add(u32::from(IPPROTO_TCP))
        .wrapping_add(segment.len() as u32)
        .wrapping_add(sum_be_words(segment));
    if segment.len() % 2 == 1 {
        sum = sum.wrapping_add(u32::from(*segment.last().unwrap()) << 8);
    }
    !fold_u32(sum) == 0
}

#[test]
fn bridged_needs_csum_completes_at_guest_csum_start_and_drops_out_of_bounds() {
    let (frame, start, offset) = build_gre_inner_tcp_partial_frame();
    // Out-of-bounds csum_start/csum_offset in the SHM descriptor must be dropped before the LAN.
    let outside = (&frame[..], (frame.len() - 1) as u16, 0);
    let sent = sent_to_the_network(&[outside, (&frame, start, offset)], 1);
    let ip = 14 + 20 + 4;
    assert!(is_tcp_sum_right(&sent[0], ip, usize::from(start)), "must be completed at the place it names");
    assert_eq!(sent[0][..ip], frame[..ip], "the outer header was right already");
}

/// The Windows driver names the place of the TCP checksum, and Windows leaves the one of the IPv4 header at 0.
#[test]
fn a_windows_guest_gets_its_ipv4_header_checksum_too() {
    let (gre, inner_tcp, offset) = build_gre_inner_tcp_partial_frame();
    let inner_ip = usize::from(inner_tcp) - 20;
    for tags in [&[][..], &[0x81, 0, 0, 5], &[0x88, 0xa8, 0, 5, 0x81, 0, 0, 6]] {
        let mut frame = [&gre[..12], tags, &ETH_P_IP.to_be_bytes(), &gre[inner_ip..]].concat();
        let ip = 14 + tags.len();
        let right = [frame[ip + 10], frame[ip + 11]];
        frame[ip + 10..ip + 12].fill(0);
        let sent = sent_to_the_network(&[(&frame, (ip + 20) as u16, offset)], 1);
        assert_eq!(sent[0][ip + 10..ip + 12], right, "{} bytes of VLAN tags", tags.len());
        assert!(is_tcp_sum_right(&sent[0], ip, ip + 20));
    }
}

#[test]
fn a_header_that_is_cut_off_or_no_ipv4_stays_as_it_is() {
    let (gre, ..) = build_gre_inner_tcp_partial_frame();
    let mut wrong = gre[..34].to_vec();
    wrong[24..26].fill(0);
    let mut others: Vec<_> = (0..34).map(|len| wrong[..len].to_vec()).collect();
    for first in [0x44, 0x4f, 0x65] {
        others.push([&wrong[..14], &[first], &wrong[15..]].concat());
    }
    others.push([&wrong[..12], &[0x86, 0xdd], &wrong[14..]].concat());
    for frame in others {
        let mut after = frame.clone();
        complete_ipv4_header_checksum(&mut after);
        assert_eq!(after, frame);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bridged_reset_discards_blocked_tx_batch_remainder() {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    struct ResetBackpressureBackend {
        wake: PipePair,
        tx_sock: UnixStream,
        blocked: Arc<AtomicBool>,
        delivered: Arc<Mutex<Vec<u8>>>,
    }
    impl BridgedBackend for ResetBackpressureBackend {
        fn wake_fd(&self) -> RawFd {
            self.wake.read_fd()
        }
        fn write_wake_fd(&self) -> Option<RawFd> {
            Some(self.tx_sock.as_raw_fd())
        }
        fn drain_wake(&self) {
            self.wake.drain();
        }
        fn read_packet(&mut self, _buf: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }
        fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
            if self.blocked.load(Ordering::Acquire) {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            self.delivered.lock().unwrap().push(frame[0]);
            Ok(())
        }
        fn write_packets_batch(&mut self, frames: &[&[u8]]) -> io::Result<usize> {
            if self.blocked.load(Ordering::Acquire) {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let mut out = self.delivered.lock().unwrap();
            for frame in frames {
                out.push(frame[0]);
            }
            Ok(frames.len())
        }
        fn max_packet_size(&self) -> usize {
            1514
        }
        fn mtu(&self) -> u32 {
            1500
        }
    }

    let (mut tx_sock, _peer) = UnixStream::pair().unwrap();
    tx_sock.set_nonblocking(true).unwrap();
    while tx_sock.write(&[0x55u8; 4096]).is_ok_and(|n| n > 0) {}

    let blocked = Arc::new(AtomicBool::new(true));
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let backend = Box::new(ResetBackpressureBackend {
        wake: PipePair::new().unwrap(),
        tx_sock,
        blocked: Arc::clone(&blocked),
        delivered: Arc::clone(&delivered),
    });

    let dir = TempDir::new("bridged_reset_tail");
    let sock_path = dir.path().join("net.sock");
    let bound = BoundNetHelper::bind_with_bridged(
        NetHelperConfig {
            socket_path: sock_path.clone(),
            net: NetConfig { num_queues: 1, ..NetConfig::default() },
            bridge_interface: Some("mock0".to_owned()),
        },
        backend,
    )
    .unwrap();
    let stop = bound.stop_handle();
    let worker = thread::spawn(move || bound.run());
    let bridge = NetHelperFrameBridge::connect(
        dir.path(),
        &sock_path,
        [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
        1500,
        false,
        Arc::new(|| {}),
    )
    .unwrap();

    // Stage pre-reset frames (markers 1..=8) while backend returns WouldBlock.
    {
        let mut batch = bridge.tx_batch();
        for marker in 1u8..=8 {
            assert_eq!(batch.push(&[marker; 64]), crate::net::FramePush::Sent);
        }
    }
    thread::sleep(Duration::from_millis(30));
    assert!(delivered.lock().unwrap().is_empty());

    // Reset while blocked: buffered pre-reset remainder must be discarded!
    bridge.reset();

    // Unblock and send a post-reset frame (marker 0x99).
    blocked.store(false, Ordering::Release);
    assert_eq!(bridge.push_frame(&[0x99; 64]), crate::net::FramePush::Sent);
    wait_until("post-reset frame delivered", Duration::from_secs(2), || {
        !delivered.lock().unwrap().is_empty()
    });
    thread::sleep(Duration::from_millis(30));
    assert_eq!(
        *delivered.lock().unwrap(),
        vec![0x99],
        "pre-reset frames must never leak after a bridged reset"
    );

    drop(bridge);
    stop.stop();
    assert!(worker.join().unwrap().is_ok());
}

#[test]
fn tx_batch_flush_without_write_wake_fd_preserves_legacy_clear_on_wouldblock() {
    struct NoWriteWakeBackend {
        wake: PipePair,
        written: Vec<u8>,
    }
    impl BridgedBackend for NoWriteWakeBackend {
        fn wake_fd(&self) -> RawFd {
            self.wake.read_fd()
        }
        fn drain_wake(&self) {
            self.wake.drain();
        }
        fn read_packet(&mut self, _buf: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }
        fn write_packet(&mut self, _frame: &[u8]) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        }
        fn write_packets_batch(&mut self, frames: &[&[u8]]) -> io::Result<usize> {
            let take = frames.len().min(2);
            if self.written.len() >= 2 {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            for f in &frames[..take] {
                self.written.push(f[0]);
            }
            Ok(take)
        }
        fn max_packet_size(&self) -> usize {
            1514
        }
        fn mtu(&self) -> u32 {
            1500
        }
    }

    let mut batch = TxBatchBuf::with_capacity(64);
    for b in 10u8..16 {
        batch.push_copy(&[b; 64]);
    }
    let mut backend = NoWriteWakeBackend { wake: PipePair::new().unwrap(), written: Vec::new() };
    assert!(
        !batch.flush(&mut backend),
        "backends without write_wake_fd (macOS/Windows) must keep legacy clear-on-WouldBlock behavior"
    );
    assert!(batch.is_empty());
    assert_eq!(backend.written, vec![10, 11]);
}
