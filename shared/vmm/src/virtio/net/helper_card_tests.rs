// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The card between a guest's driver on its PCI registers and a real net helper, whose network is one
//! socket of the test's.

use std::io::{Read, Write};
use std::ops::Deref;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use guesthouse_bus_host::{BoundNetHelper, NetConfig, NetHelperConfig};

use super::test_guest::*;
use super::*;
use crate::gic::FakeIrqSink;
use crate::layout::{RAM_BASE, host_page_size};
use crate::pci::bus::PciBdf;
use crate::virtio::pci::VirtioPciDevice;
use crate::virtio::queue::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

struct Rig {
    lan: UnixDatagram,
    stop: guesthouse_bus_host::NetHelperStopHandle,
    helper: Option<JoinHandle<()>>,
    guest: Guest,
    _folder: tempfile::TempDir,
}

impl Deref for Rig {
    type Target = Guest;

    fn deref(&self) -> &Guest {
        &self.guest
    }
}

impl Rig {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let socket: PathBuf = folder.path().join("net.sock");
        let (tap, lan) = UnixDatagram::pair().unwrap();
        lan.set_read_timeout(Some(PATIENCE)).unwrap();
        let net = NetConfig { num_queues: 1, ..NetConfig::default() };
        let config = NetHelperConfig { socket_path: socket.clone(), net, bridge_interface: None };
        let helper = BoundNetHelper::bind_with_tap(config, tap.into()).unwrap();
        let stop = helper.stop_handle();
        let helper = Some(thread::spawn(move || helper.run().unwrap()));
        let card = HelperNetCard::connect(folder.path(), &socket, MAC, 1500, false).unwrap();
        Self { lan, stop, helper, guest: Guest::new(card), _folder: folder }
    }

    /// [`Self::driver_up`], and the card serves it: what reaches the helper before that isn't this driver's.
    fn driver_up_and_heard(&self) {
        self.driver_up();
        self.send(1, &[0; 60]);
        self.lan_hears(&[0; 60]);
        self.wait_used(TX_QUEUE, 1);
    }

    fn lan_hears(&self, frame: &[u8]) {
        let mut buffer = [0u8; 2048];
        let len = self.lan.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..len], frame);
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(helper) = self.helper.take() {
            let _ = helper.join();
        }
    }
}

#[test]
fn frames_go_both_ways_whole_and_a_reset_card_works_again() {
    let rig = Rig::new();
    assert_eq!(rig.link(), 1);
    for round in 1..=3u8 {
        rig.driver_up();
        rig.send(1, &[round; 60]);
        rig.lan_hears(&[round; 60]);
        rig.wait_used(TX_QUEUE, 1);

        // Split so that the header and the frame both cross from one descriptor to the next.
        rig.describe(RINGS[0], 0, (BUFFERS, 5, VRING_DESC_F_WRITE | VRING_DESC_F_NEXT, 3));
        rig.describe(RINGS[0], 3, (BUFFERS + BUFFER, 27, VRING_DESC_F_WRITE | VRING_DESC_F_NEXT, 1));
        rig.describe(RINGS[0], 1, (BUFFERS + 2 * BUFFER, 2000, VRING_DESC_F_WRITE, 0));
        rig.offer(RX_QUEUE, 1, 0);
        let frame: Vec<u8> = (0..1514u32).map(|n| (n as u8) ^ round).collect();
        rig.lan.send(&frame).unwrap();
        rig.wait_used(RX_QUEUE, 1);
        assert_eq!(rig.used_len(RX_QUEUE, 1), 12 + 1514);
        let mut got = vec![0u8; 12 + 1514];
        rig.mem.read_bytes(BUFFERS, &mut got[..5]).unwrap();
        rig.mem.read_bytes(BUFFERS + BUFFER, &mut got[5..32]).unwrap();
        rig.mem.read_bytes(BUFFERS + 2 * BUFFER, &mut got[32..]).unwrap();
        assert_eq!(got[..12], [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        assert_eq!(got[12..], frame);
    }
}

#[test]
fn the_card_offers_nothing_the_helper_does_not_do() {
    let rig = Rig::new();
    // Bridged helpers never omit RX checksums, so GUEST_CSUM is not offered here.
    let known = VIRTIO_COMMON_FEATURES | VIRTIO_NET_F_CSUM | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS;
    assert_eq!(rig.card.device_features(), known);
    let mut mac = [0u8; 6];
    rig.card.read_config(0, &mut mac);
    assert_eq!(mac, MAC);
    let mut beyond = [0xff; 4];
    rig.card.read_config(u64::MAX - 1, &mut beyond);
    assert_eq!(beyond, [0; 4]);
}

/// A frame bigger than the guest's buffer is lost as a whole, and the buffer is there for the next one.
#[test]
fn a_frame_is_never_cut_short_and_no_buffer_is_lost_with_it() {
    let rig = Rig::new();
    rig.driver_up_and_heard();
    rig.describe(RINGS[0], 0, (BUFFERS, 12 + 100, VRING_DESC_F_WRITE, 0));
    // Not for the card to write, so it's no room either.
    rig.describe(RINGS[0], 1, (BUFFERS + BUFFER, 4096, 0, 0));
    rig.offer(RX_QUEUE, 1, 0);
    rig.lan.send(&[1; 101]).unwrap();
    rig.lan.send(&[2; 100]).unwrap();
    rig.wait_used(RX_QUEUE, 1);
    assert_eq!(rig.used_len(RX_QUEUE, 1), 112);
    let mut first = [0u8; 1];
    rig.mem.read_bytes(BUFFERS + 12, &mut first).unwrap();
    assert_eq!(first, [2]);
}

#[test]
fn a_frame_waits_for_a_buffer_and_the_guest_is_not_asked_twice() {
    let rig = Rig::new();
    rig.driver_up_and_heard();
    for n in 1..=5u8 {
        rig.lan.send(&[n; 80]).unwrap();
    }
    thread::sleep(Duration::from_millis(20));
    for n in 0..5u16 {
        rig.describe(RINGS[0], n, (BUFFERS + BUFFER * u64::from(n), 2048, VRING_DESC_F_WRITE, 0));
        rig.offer(RX_QUEUE, n + 1, n);
        rig.wait_used(RX_QUEUE, n + 1);
        let mut first = [0u8; 1];
        rig.mem.read_bytes(BUFFERS + BUFFER * u64::from(n) + 12, &mut first).unwrap();
        assert_eq!(u16::from(first[0]), n + 1);
    }
}

/// Buffers outside the guest's memory, frames of no length a frame has, and buffers the wrong way round
/// send nothing, and the card goes on with the next without re-sending an earlier frame.
#[test]
fn a_chain_with_a_bad_buffer_is_answered_and_sends_nothing() {
    let rig = Rig::new();
    rig.driver_up();
    // Seed `sending.frame` and `sending.len` with a valid frame first so an unreadable chain
    // immediately afterward would resend it if `sending.len` were not cleared on read failure.
    rig.send(1, &[7; 60]);
    rig.lan_hears(&[7; 60]);
    rig.wait_used(TX_QUEUE, 1);

    let bad = [
        (RAM_END - 20, 64, 0),
        (u64::MAX - 8, 64, 0),
        (BUFFERS, u32::MAX, 0),
        (BUFFERS, 0, 0),
        (BUFFERS, 12, 0),
        (BUFFERS, 12 + 13, 0),
        (BUFFERS, 64, VRING_DESC_F_WRITE),
    ];
    for (count, (addr, len, flags)) in (2..).zip(bad) {
        rig.describe(RINGS[1], 0, (addr, len, flags, 0));
        rig.offer(TX_QUEUE, count, 0);
        rig.wait_used(TX_QUEUE, count);
    }
    let next = bad.len() as u16 + 2;
    rig.send(next, &[9; 60]);
    rig.lan_hears(&[9; 60]);

    // The same for what the card would write.
    rig.describe(RINGS[0], 0, (RAM_END - 20, 2048, VRING_DESC_F_WRITE, 0));
    rig.offer(RX_QUEUE, 1, 0);
    rig.lan.send(&[1; 60]).unwrap();
    rig.wait_used(RX_QUEUE, 1);
    assert_eq!(rig.used_len(RX_QUEUE, 1), 0);
}

/// A ring that contradicts itself stops that queue, without a thread that spins on it, until a reset.
#[test]
fn a_broken_ring_stops_its_queue_until_the_card_is_reset() {
    let rig = Rig::new();
    let table = BUFFERS + 0x8000;
    for (count, (what, break_it)) in (1..).zip(WAYS_TO_BREAK_A_RING) {
        rig.driver_up();
        break_it(&rig, table);
        // Until it has noticed, the thread may still be busy with the reset.
        let end = Instant::now() + PATIENCE;
        while rig.card.shared.complaints.load(Ordering::Relaxed) != count {
            assert!(Instant::now() < end, "{what}: the card didn't notice");
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(10));
        let asleep = rig.thread_time();
        thread::sleep(Duration::from_millis(100));
        assert!(rig.thread_time() - asleep < 5, "{what}: the card's thread spins");
        assert_eq!(rig.used(TX_QUEUE), 0, "{what}");

        // Receiving goes on beside it, and a reset puts all of it right.
        rig.describe(RINGS[0], 0, (BUFFERS + BUFFER, 2048, VRING_DESC_F_WRITE, 0));
        rig.offer(RX_QUEUE, 1, 0);
        rig.lan.send(&[3; 60]).unwrap();
        rig.wait_used(RX_QUEUE, 1);
        rig.driver_up();
        rig.send(1, &[4; 60]);
        rig.lan_hears(&[4; 60]);
    }
}

/// Rings whose entries lie outside memory while their index doesn't are broken too, and no reason to spin.
#[test]
fn a_ring_that_leaves_memory_is_left_alone() {
    let rig = Rig::new();
    rig.driver_up();
    let mut mem_ring = Virtqueue::new(QUEUE_SIZE);
    mem_ring.ready = true;
    mem_ring.avail_ring = RAM_END - 4;
    rig.mem.write_bytes(RAM_END - 2, &1u16.to_le_bytes()).unwrap();
    let mut descs = Vec::new();
    assert_eq!(rig.card.shared.take_chain(&mut mem_ring, &rig.mem, &mut descs, "send"), None);
    assert!(!mem_ring.ready);
    mem_ring.ready = true;
    mem_ring.avail_ring = u64::MAX;
    assert_eq!(rig.card.shared.take_chain(&mut mem_ring, &rig.mem, &mut descs, "send"), None);
}

#[test]
fn a_helper_that_goes_takes_the_link_down_and_the_guest_can_still_reset() {
    let mut rig = Rig::new();
    rig.driver_up();
    rig.stop.stop();
    rig.helper.take().unwrap().join().unwrap();
    let end = Instant::now() + PATIENCE;
    while rig.link() != 0 {
        assert!(Instant::now() < end, "the link stays up");
        thread::sleep(Duration::from_millis(1));
    }
    // What is sent now goes nowhere, and the guest gets its buffers back.
    for count in 1..=3 {
        rig.send(count, &[1; 60]);
        rig.wait_used(TX_QUEUE, count);
    }
    rig.driver_up();
    rig.send(1, &[1; 60]);
    rig.wait_used(TX_QUEUE, 1);
    let before = rig.thread_time();
    thread::sleep(Duration::from_millis(100));
    assert!(rig.thread_time() - before < 5, "the card's thread spins on the helper's end");
}

/// A vCPU that resets the card, or sends by it, doesn't wait for a helper that says nothing.
#[test]
fn a_silent_helper_holds_up_no_vcpu() {
    use std::os::unix::net::UnixListener;

    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join("net.sock");
    // One that greets the card and then never speaks again.
    let mute = UnixListener::bind(&socket).unwrap();
    let greet = thread::spawn(move || {
        let (mut peer, _) = mute.accept().unwrap();
        let mut hello = [0u8; 32];
        peer.read_exact(&mut hello).unwrap();
        let mut reply = [0u8; 32];
        reply[..6].copy_from_slice(&hello[..6]);
        reply[6] = 1;
        reply[12] = 1;
        peer.write_all(&reply).unwrap();
        peer
    });
    let card = HelperNetCard::connect(folder.path(), &socket, MAC, 1500, false).unwrap();
    let _peer = greet.join().unwrap();
    card.start_worker().unwrap();
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, host_page_size()).unwrap());
    let card = Arc::new(card);
    let device = VirtioPciDevice::new(PciBdf::new(0, 1, 0), card.clone(), mem, Arc::new(FakeIrqSink::new()));
    let begin = Instant::now();
    for _ in 0..20 {
        use crate::pci::bus::PciDevice;
        for status in [READY_FOR_FEATURES, DRIVER_OK, 0] {
            device.bar_write(4, STATUS, 1, status);
            device.bar_write(4, 0x1000, 2, 0);
        }
    }
    assert!(begin.elapsed() < Duration::from_millis(500), "{:?}", begin.elapsed());
}

#[test]
fn helper_card_registers_and_unregisters_ioeventfds_across_reset_and_relocation() {
    use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBus};
    use crate::pci::ecam::PciEcamDevice;
    use crate::traits::{FakeIoeventEntry, FakeIoeventRegistry, IoeventAddr, IoeventDataMatch};

    let folder = tempfile::tempdir().unwrap();
    let socket: PathBuf = folder.path().join("net.sock");
    let (tap, _lan) = UnixDatagram::pair().unwrap();
    let net = NetConfig { num_queues: 1, ..NetConfig::default() };
    let helper = BoundNetHelper::bind_with_tap(
        NetHelperConfig { socket_path: socket.clone(), net, bridge_interface: None },
        tap.into(),
    )
    .unwrap();
    let stop = helper.stop_handle();
    let worker = thread::spawn(move || helper.run().unwrap());

    let card = Arc::new(HelperNetCard::connect(folder.path(), &socket, MAC, 1500, false).unwrap());
    let wake_fd = card.shared.wake.raw_fd();
    let reg = Arc::new(FakeIoeventRegistry::new());
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, host_page_size()).unwrap());
    let bdf = PciBdf::new(0, 1, 0);
    let dev = Arc::new(
        VirtioPciDevice::new(bdf, card.clone(), mem, Arc::new(FakeIrqSink::new())).with_ioevent(reg.clone()),
    );
    let bus = Arc::new(PciBus::new());
    bus.add_device(dev).unwrap();
    let ecam = bus.ecam_device();
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    let bar4_ipa = bus.mapped_bar_ipa(bdf, 4).unwrap();
    let bar4_rel = bar4_ipa - crate::layout::PCIE_MMIO64_BASE;
    let mmio64 = bus.mmio64_device();

    assert!(reg.entries().is_empty());
    mmio64.write(bar4_rel + 0x08, 4, 1);
    mmio64.write(bar4_rel + 0x0c, 4, 1);
    mmio64.write(bar4_rel + STATUS, 1, DRIVER_OK);
    assert_eq!(
        reg.entries(),
        vec![
            FakeIoeventEntry {
                fd: wake_fd,
                addr: IoeventAddr::Mmio(bar4_ipa + 0x1000),
                datamatch: IoeventDataMatch::Any,
            },
            FakeIoeventEntry {
                fd: wake_fd,
                addr: IoeventAddr::Mmio(bar4_ipa + 0x1004),
                datamatch: IoeventDataMatch::Any,
            },
        ]
    );

    mmio64.write(bar4_rel + STATUS, 1, 0);
    assert!(reg.entries().is_empty());

    drop(mmio64);
    drop(ecam);
    drop(bus);
    drop(card);
    stop.stop();
    worker.join().unwrap();
}

#[test]
fn tx_csum_offload_completes_on_bridged_egress_and_rejects_bad_headers() {
    let rig = Rig::new();
    // Negotiate VIRTIO_F_VERSION_1 (bit 32) + VIRTIO_NET_F_CSUM (bit 0).
    rig.write(STATUS, 1, 0);
    for ring in RINGS {
        rig.mem.write_bytes(ring, &[0; 0x3000]).unwrap();
    }
    rig.write(STATUS, 1, READY_FOR_FEATURES);
    rig.write(0x08, 4, 0);
    rig.write(0x0c, 4, VIRTIO_NET_F_CSUM);
    rig.write(0x08, 4, 1);
    rig.write(0x0c, 4, 1);
    rig.write(STATUS, 1, FEATURES_OK);
    for (queue, ring) in (0..).zip(RINGS) {
        rig.write(0x16, 2, queue);
        rig.write(0x18, 2, u64::from(SIZE));
        for (register, at) in [(0x20, ring), (0x28, ring + AVAIL), (0x30, ring + USED)] {
            rig.write(register, 8, at);
        }
        rig.write(0x1c, 2, 1);
    }
    rig.write(STATUS, 1, DRIVER_OK);

    // Build a VirtIO NEEDS_CSUM IPv4 TCP frame: valid IPv4 header checksum + folded pseudo-header sum.
    let fold = |mut s: u32| -> u16 {
        while (s >> 16) != 0 {
            s = (s & 0xffff) + (s >> 16);
        }
        s as u16
    };
    let sum_words = |b: &[u8]| -> u32 {
        b.as_chunks::<2>().0.iter().fold(0u32, |a, &c| a + u32::from(u16::from_be_bytes(c)))
    };

    let mut frame = vec![0u8; 14 + 20 + 24];
    frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    frame[14] = 0x45;
    frame[16..18].copy_from_slice(&44u16.to_be_bytes());
    frame[22] = 64;
    frame[23] = 6; // TCP
    frame[26..30].copy_from_slice(&[10, 0, 2, 15]);
    frame[30..34].copy_from_slice(&[10, 0, 2, 2]);
    let ip_csum = !fold(sum_words(&frame[14..34]));
    frame[24..26].copy_from_slice(&ip_csum.to_be_bytes());
    frame[34..36].copy_from_slice(&12345u16.to_be_bytes());
    frame[36..38].copy_from_slice(&80u16.to_be_bytes());
    frame[46] = 0x50;
    frame[54..58].copy_from_slice(b"test");
    let tcp_pseudo = fold(sum_words(&frame[26..34]) + 6 + 24);
    frame[50..52].copy_from_slice(&tcp_pseudo.to_be_bytes());

    // 1. Out-of-bounds csum_start/csum_offset and bogus gso_size must be dropped before LAN.
    let mut bad_hdr = [0u8; VIRTIO_NET_HDR_LEN];
    bad_hdr[0] = super::super::VIRTIO_NET_HDR_F_NEEDS_CSUM;
    bad_hdr[6..8].copy_from_slice(&50u16.to_le_bytes());
    bad_hdr[8..10].copy_from_slice(&16u16.to_le_bytes()); // 50 + 16 + 2 > 58
    let mut bad_buf = bad_hdr.to_vec();
    bad_buf.extend_from_slice(&frame);
    rig.mem.write_bytes(BUFFERS, &bad_buf).unwrap();
    rig.describe(RINGS[1], 0, (BUFFERS, bad_buf.len() as u32, 0, 0));
    rig.offer(TX_QUEUE, 1, 0);
    rig.wait_used(TX_QUEUE, 1);

    // 2. Valid outer NEEDS_CSUM frame leaves the bridged helper with valid TCP checksum at (34, 16).
    let mut good_hdr = [0u8; VIRTIO_NET_HDR_LEN];
    good_hdr[0] = super::super::VIRTIO_NET_HDR_F_NEEDS_CSUM | 0x80; // unknown flag bit ignored
    good_hdr[6..8].copy_from_slice(&34u16.to_le_bytes());
    good_hdr[8..10].copy_from_slice(&16u16.to_le_bytes());
    let mut good_buf = good_hdr.to_vec();
    good_buf.extend_from_slice(&frame);
    rig.mem.write_bytes(BUFFERS, &good_buf).unwrap();
    rig.describe(RINGS[1], 0, (BUFFERS, good_buf.len() as u32, 0, 0));
    rig.offer(TX_QUEUE, 2, 0);
    rig.wait_used(TX_QUEUE, 2);

    let mut out = [0u8; 256];
    let n = rig.lan.recv(&mut out).unwrap();
    assert_eq!(n, frame.len());
    assert_eq!(!fold(sum_words(&out[14..34])), 0, "IPv4 header checksum must remain valid");
    assert_eq!(
        !fold(sum_words(&out[26..34]) + 6 + 24 + sum_words(&out[34..58])),
        0,
        "TCP checksum must validate"
    );

    // 3. Encapsulated UDP/VXLAN-like frame whose NEEDS_CSUM targets an INNER checksum inside
    // the UDP payload (csum_start != outer L4): completed at the exact guest-requested location.
    let mut encap = vec![0u8; 14 + 20 + 8 + 20 + 24];
    encap[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    encap[14] = 0x45;
    encap[16..18].copy_from_slice(&72u16.to_be_bytes());
    encap[22] = 64;
    encap[23] = 17; // outer UDP
    encap[26..30].copy_from_slice(&[10, 0, 2, 15]);
    encap[30..34].copy_from_slice(&[10, 0, 2, 2]);
    let ocsum = !fold(sum_words(&encap[14..34]));
    encap[24..26].copy_from_slice(&ocsum.to_be_bytes());
    encap[34..36].copy_from_slice(&4789u16.to_be_bytes());
    encap[36..38].copy_from_slice(&4789u16.to_be_bytes());
    encap[38..40].copy_from_slice(&52u16.to_be_bytes()); // outer UDP len
    // Inner IPv4 + TCP starting at offset 42 (inner TCP at offset 62).
    let iip = 42;
    encap[iip] = 0x45;
    encap[iip + 2..iip + 4].copy_from_slice(&44u16.to_be_bytes());
    encap[iip + 9] = 6;
    encap[iip + 12..iip + 16].copy_from_slice(&[172, 16, 1, 1]);
    encap[iip + 16..iip + 20].copy_from_slice(&[172, 16, 1, 2]);
    let icsum = !fold(sum_words(&encap[iip..iip + 20]));
    encap[iip + 10..iip + 12].copy_from_slice(&icsum.to_be_bytes());
    let itcp = iip + 20;
    encap[itcp..itcp + 2].copy_from_slice(&40000u16.to_be_bytes());
    encap[itcp + 2..itcp + 4].copy_from_slice(&80u16.to_be_bytes());
    encap[itcp + 12] = 0x50;
    encap[itcp + 20..itcp + 24].copy_from_slice(b"vxl!");
    let inner_pseudo = fold(sum_words(&encap[iip + 12..iip + 20]) + 6 + 24);
    encap[itcp + 16..itcp + 18].copy_from_slice(&inner_pseudo.to_be_bytes());

    let mut encap_hdr = [0u8; VIRTIO_NET_HDR_LEN];
    encap_hdr[0] = super::super::VIRTIO_NET_HDR_F_NEEDS_CSUM;
    encap_hdr[6..8].copy_from_slice(&(itcp as u16).to_le_bytes());
    encap_hdr[8..10].copy_from_slice(&16u16.to_le_bytes());
    let mut encap_buf = encap_hdr.to_vec();
    encap_buf.extend_from_slice(&encap);
    rig.mem.write_bytes(BUFFERS, &encap_buf).unwrap();
    rig.describe(RINGS[1], 0, (BUFFERS, encap_buf.len() as u32, 0, 0));
    rig.offer(TX_QUEUE, 3, 0);
    rig.wait_used(TX_QUEUE, 3);

    let n = rig.lan.recv(&mut out).unwrap();
    assert_eq!(n, encap.len());
    assert_eq!(
        !fold(sum_words(&out[iip + 12..iip + 20]) + 6 + 24 + sum_words(&out[itcp..itcp + 24])),
        0,
        "inner encapsulated TCP checksum must be completed at exact guest (csum_start, csum_offset)"
    );
    assert_eq!(
        &out[40..42],
        &[0, 0],
        "outer UDP checksum must not be rewritten when csum_start targeted inner L4"
    );
}

#[test]
fn nat_rx_uses_needs_csum_with_pseudo_header_when_guest_csum_negotiated_and_completes_after_reset() {
    use guesthouse_bus_host::{NetHelperServer, NetHostFwd};
    use std::net::TcpStream;

    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join("nat.sock");
    let net = NetConfig {
        num_queues: 1,
        host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 8080, udp: false }],
        ..NetConfig::default()
    };
    let server =
        NetHelperServer::start(NetHelperConfig { socket_path: socket.clone(), net, bridge_interface: None })
            .unwrap();
    let host_port = server.bound_hostfwd_ports()[0].0;
    let card = HelperNetCard::connect(folder.path(), &socket, MAC, 1500, false).unwrap();
    assert_ne!(
        card.device_features() & VIRTIO_NET_F_GUEST_CSUM,
        0,
        "NAT card with helper confirmation must offer VIRTIO_NET_F_GUEST_CSUM"
    );
    let guest = Guest::new(card);

    let bring_up = |with_guest_csum: bool| {
        guest.write(STATUS, 1, 0);
        for ring in RINGS {
            guest.mem.write_bytes(ring, &[0; 0x3000]).unwrap();
        }
        guest.write(STATUS, 1, READY_FOR_FEATURES);
        guest.write(0x08, 4, 0);
        guest.write(0x0c, 4, if with_guest_csum { VIRTIO_NET_F_GUEST_CSUM } else { 0 });
        guest.write(0x08, 4, 1);
        guest.write(0x0c, 4, 1);
        guest.write(STATUS, 1, FEATURES_OK);
        for (queue, ring) in (0..).zip(RINGS) {
            guest.write(0x16, 2, queue);
            guest.write(0x18, 2, u64::from(SIZE));
            for (register, at) in [(0x20, ring), (0x28, ring + AVAIL), (0x30, ring + USED)] {
                guest.write(register, 8, at);
            }
            guest.write(0x1c, 2, 1);
        }
        guest.write(STATUS, 1, DRIVER_OK);
    };

    let verify_complete_v4_tcp_csum = |eth: &[u8]| {
        let ihl = usize::from(eth[14] & 0x0f) * 4;
        let ip_total = usize::from(u16::from_be_bytes([eth[16], eth[17]]));
        let tcp = &eth[14 + ihl..14 + ip_total];
        let mut sum = 0u32;
        for &b in eth[26..34].as_chunks::<2>().0 {
            sum += u32::from(u16::from_be_bytes(b));
        }
        sum += 6 + tcp.len() as u32;
        for &b in tcp.as_chunks::<2>().0 {
            sum += u32::from(u16::from_be_bytes(b));
        }
        if tcp.len() % 2 == 1 {
            sum += u32::from(*tcp.last().unwrap()) << 8;
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        assert_eq!(!(sum as u16), 0, "TCP checksum must validate");
    };

    let complete_partial_and_verify = |pkt: &[u8]| {
        assert_eq!(pkt[0], super::super::VIRTIO_NET_HDR_F_NEEDS_CSUM);
        let csum_start = u16::from_le_bytes([pkt[6], pkt[7]]);
        let csum_offset = u16::from_le_bytes([pkt[8], pkt[9]]);
        assert_eq!(csum_start, 34);
        assert_eq!(csum_offset, 16);
        let mut eth = pkt[VIRTIO_NET_HDR_LEN..].to_vec();
        // Completing a VirtIO NEEDS_CSUM packet sums bytes from csum_start..end (including the
        // pre-seeded folded pseudo-header sum in the checksum field) and writes the 1's complement.
        let seg = &mut eth[usize::from(csum_start)..];
        let mut sum = 0u32;
        for &b in seg.as_chunks::<2>().0 {
            sum += u32::from(u16::from_be_bytes(b));
        }
        if seg.len() % 2 == 1 {
            sum += u32::from(*seg.last().unwrap()) << 8;
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        let csum = !(sum as u16);
        let off = usize::from(csum_offset);
        seg[off..off + 2].copy_from_slice(&csum.to_be_bytes());
        verify_complete_v4_tcp_csum(&eth);
    };

    // Helper: send an ARP request for 10.0.2.2 (so NAT replies with ARP AND learns guest MAC),
    // then connect hostfwd to elicit an inbound TCP SYN from smoltcp -> guest.
    let recv_arp_and_syn = |with_guest_csum: bool| -> (Option<Vec<u8>>, Vec<u8>) {
        bring_up(with_guest_csum);
        for i in 0..4u16 {
            guest.describe(RINGS[0], i, (BUFFERS + BUFFER * u64::from(i), 2048, VRING_DESC_F_WRITE, 0));
            guest.offer(RX_QUEUE, i + 1, i);
        }
        let mut arp = [0u8; 42];
        arp[0..6].copy_from_slice(&[0xff; 6]);
        arp[6..12].copy_from_slice(&MAC);
        arp[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        arp[14..16].copy_from_slice(&1u16.to_be_bytes());
        arp[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
        arp[18] = 6;
        arp[19] = 4;
        arp[20..22].copy_from_slice(&1u16.to_be_bytes());
        arp[22..28].copy_from_slice(&MAC);
        arp[28..32].copy_from_slice(&[10, 0, 2, 15]);
        arp[38..42].copy_from_slice(&[10, 0, 2, 2]);
        guest.send(1, &arp);
        guest.wait_used(TX_QUEUE, 1);

        let _conn = TcpStream::connect(("127.0.0.1", host_port)).unwrap();
        let deadline = Instant::now() + PATIENCE;
        let mut seen = 0u16;
        let mut arp_reply = None;
        loop {
            let cur = guest.used(RX_QUEUE);
            while seen < cur {
                seen += 1;
                let len = guest.used_len(RX_QUEUE, seen) as usize;
                let slot = u64::from((seen - 1) % SIZE);
                let mut pkt = vec![0u8; len];
                guest.mem.read_bytes(BUFFERS + BUFFER * slot, &mut pkt).unwrap();
                if pkt.len() >= VIRTIO_NET_HDR_LEN + 42
                    && pkt[VIRTIO_NET_HDR_LEN + 12..VIRTIO_NET_HDR_LEN + 14] == [0x08, 0x06]
                {
                    arp_reply = Some(pkt);
                } else if pkt.len() >= VIRTIO_NET_HDR_LEN + 34
                    && pkt[VIRTIO_NET_HDR_LEN + 12..VIRTIO_NET_HDR_LEN + 14] == [0x08, 0x00]
                    && pkt[VIRTIO_NET_HDR_LEN + 23] == 6
                {
                    return (arp_reply, pkt);
                }
            }
            assert!(Instant::now() < deadline, "did not receive NAT TCP SYN");
            thread::sleep(Duration::from_millis(2));
        }
    };

    // Round 1: GUEST_CSUM negotiated -> TCP uses NEEDS_CSUM + folded pseudo-header sum (never
    // DATA_VALID on an uncomputed checksum), while non-TCP (ARP) keeps flags = 0.
    let (arp1, pkt1) = recv_arp_and_syn(true);
    if let Some(arp) = arp1 {
        assert_eq!(arp[0], 0, "non-TCP NAT RX frame must use flags = 0");
        assert_eq!(&arp[6..10], &[0, 0, 0, 0]);
    }
    complete_partial_and_verify(&pkt1);

    // Round 2: reset and renegotiate WITHOUT GUEST_CSUM -> header[0] is 0 and TCP checksum is valid!
    let (_, pkt2) = recv_arp_and_syn(false);
    assert_eq!(pkt2[0], 0);
    assert_eq!(&pkt2[6..10], &[0, 0, 0, 0]);
    verify_complete_v4_tcp_csum(&pkt2[VIRTIO_NET_HDR_LEN..]);

    // Round 3: reset and renegotiate WITH GUEST_CSUM again -> NEEDS_CSUM resumes cleanly.
    let (_, pkt3) = recv_arp_and_syn(true);
    complete_partial_and_verify(&pkt3);

    // Compatibility: a legacy VMM using `connect_unwatched` (sets NET_HELLO_F_TCP_TX_CSUM)
    // still gets software TCP checksums from the helper and `rx_csum_valid_in_shm() == false`.
    drop(guest);
    // The helper has one VMM at a time, and a child that another test starts has a copy of the last one's
    // socket until its program runs.
    let deadline = Instant::now() + Duration::from_secs(10);
    let legacy_bridge = loop {
        match guesthouse_bus_host::net::NetHelperFrameBridge::connect_unwatched(
            folder.path(),
            &socket,
            MAC,
            1500,
            false,
        ) {
            Err(why) if why.kind() == std::io::ErrorKind::UnexpectedEof && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            connected => break connected.unwrap(),
        }
    };
    assert!(!legacy_bridge.rx_csum_valid_in_shm());
}

#[test]
fn bridged_rx_never_advertises_guest_csum_or_marks_data_valid_on_corrupt_lan_tcp() {
    let rig = Rig::new();
    assert_eq!(
        rig.card.device_features() & VIRTIO_NET_F_GUEST_CSUM,
        0,
        "bridged card must not offer VIRTIO_NET_F_GUEST_CSUM"
    );

    rig.driver_up_and_heard();
    rig.describe(RINGS[0], 0, (BUFFERS, 2048, VRING_DESC_F_WRITE, 0));
    rig.offer(RX_QUEUE, 1, 0);

    // Send an IPv4 TCP frame from the bridged LAN with a deliberately zeroed (invalid) TCP checksum.
    let mut frame = vec![0u8; 14 + 20 + 24];
    frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    frame[14] = 0x45;
    frame[16..18].copy_from_slice(&44u16.to_be_bytes());
    frame[22] = 64;
    frame[23] = 6;
    frame[26..30].copy_from_slice(&[10, 0, 2, 2]);
    frame[30..34].copy_from_slice(&[10, 0, 2, 15]);
    frame[34..36].copy_from_slice(&80u16.to_be_bytes());
    frame[36..38].copy_from_slice(&12345u16.to_be_bytes());
    frame[46] = 0x50;
    frame[50..52].copy_from_slice(&[0x00, 0x00]); // corrupt/zeroed checksum from LAN
    frame[54..58].copy_from_slice(b"test");

    rig.lan.send(&frame).unwrap();
    rig.wait_used(RX_QUEUE, 1);
    let len = rig.used_len(RX_QUEUE, 1) as usize;
    let mut got = vec![0u8; len];
    rig.mem.read_bytes(BUFFERS, &mut got).unwrap();
    assert_eq!(got[0], 0, "bridged LAN frame must never carry DATA_VALID or NEEDS_CSUM");
    assert_eq!(
        &got[VIRTIO_NET_HDR_LEN + 50..VIRTIO_NET_HDR_LEN + 52],
        &[0x00, 0x00],
        "bridged LAN checksum bytes must not be rewritten"
    );
}

#[test]
fn nat_tx_partial_checksum_completes_at_guest_requested_offset() {
    use guesthouse_bus_host::{NetHelperServer, NetHostFwd};
    use std::net::UdpSocket;

    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join("nat-csum.sock");
    let net = NetConfig {
        num_queues: 1,
        host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 4789, udp: true }],
        ..NetConfig::default()
    };
    let server =
        NetHelperServer::start(NetHelperConfig { socket_path: socket.clone(), net, bridge_interface: None })
            .unwrap();
    let host_port = server.bound_hostfwd_ports()[0].0;
    let card = HelperNetCard::connect(folder.path(), &socket, MAC, 1500, false).unwrap();
    let guest = Guest::new(card);

    // Negotiate VIRTIO_F_VERSION_1 + VIRTIO_NET_F_CSUM.
    guest.write(STATUS, 1, 0);
    for ring in RINGS {
        guest.mem.write_bytes(ring, &[0; 0x3000]).unwrap();
    }
    guest.write(STATUS, 1, READY_FOR_FEATURES);
    guest.write(0x08, 4, 0);
    guest.write(0x0c, 4, VIRTIO_NET_F_CSUM);
    guest.write(0x08, 4, 1);
    guest.write(0x0c, 4, 1);
    guest.write(STATUS, 1, FEATURES_OK);
    for (queue, ring) in (0..).zip(RINGS) {
        guest.write(0x16, 2, queue);
        guest.write(0x18, 2, u64::from(SIZE));
        for (register, at) in [(0x20, ring), (0x28, ring + AVAIL), (0x30, ring + USED)] {
            guest.write(register, 8, at);
        }
        guest.write(0x1c, 2, 1);
    }
    guest.write(STATUS, 1, DRIVER_OK);

    // Post RX buffers and send ARP so the NAT helper learns the guest MAC.
    for i in 0..4u16 {
        guest.describe(RINGS[0], i, (BUFFERS + BUFFER * u64::from(i), 2048, VRING_DESC_F_WRITE, 0));
        guest.offer(RX_QUEUE, i + 1, i);
    }
    let mut arp = [0u8; 42];
    arp[0..6].copy_from_slice(&[0xff; 6]);
    arp[6..12].copy_from_slice(&MAC);
    arp[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    arp[14..16].copy_from_slice(&1u16.to_be_bytes());
    arp[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
    arp[18] = 6;
    arp[19] = 4;
    arp[20..22].copy_from_slice(&1u16.to_be_bytes());
    arp[22..28].copy_from_slice(&MAC);
    arp[28..32].copy_from_slice(&[10, 0, 2, 15]);
    arp[38..42].copy_from_slice(&[10, 0, 2, 2]);
    guest.send(1, &arp);
    guest.wait_used(TX_QUEUE, 1);

    // Send a host UDP datagram through the NAT hostfwd so the NAT helper creates a return
    // mapping and delivers the inbound frame (with its ephemeral gateway source port) to the guest.
    let host_sock = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    host_sock.set_read_timeout(Some(PATIENCE)).unwrap();
    host_sock.send_to(b"wake", ("127.0.0.1", host_port)).unwrap();

    let deadline = Instant::now() + PATIENCE;
    let mut seen = 0u16;
    let (gw_mac, gw_src_port) = loop {
        let cur = guest.used(RX_QUEUE);
        let mut found = None;
        while seen < cur {
            seen += 1;
            let len = guest.used_len(RX_QUEUE, seen) as usize;
            let slot = u64::from((seen - 1) % SIZE);
            let mut pkt = vec![0u8; len];
            guest.mem.read_bytes(BUFFERS + BUFFER * slot, &mut pkt).unwrap();
            let eth = &pkt[VIRTIO_NET_HDR_LEN..];
            if eth.len() >= 42
                && eth[12..14] == [0x08, 0x00]
                && eth[23] == 17
                && u16::from_be_bytes([eth[36], eth[37]]) == 4789
            {
                let mut mac = [0u8; 6];
                mac.copy_from_slice(&eth[6..12]);
                let sport = u16::from_be_bytes([eth[34], eth[35]]);
                found = Some((mac, sport));
                break;
            }
        }
        if let Some(pair) = found {
            break pair;
        }
        assert!(Instant::now() < deadline, "timed out waiting for inbound NAT UDP hostfwd packet");
        thread::sleep(Duration::from_millis(2));
    };

    let fold = |mut s: u32| -> u16 {
        while (s >> 16) != 0 {
            s = (s & 0xffff) + (s >> 16);
        }
        s as u16
    };
    let sum_words = |b: &[u8]| -> u32 {
        b.as_chunks::<2>().0.iter().fold(0u32, |a, &c| a + u32::from(u16::from_be_bytes(c)))
    };

    // Build an outer IPv4+UDP reply carrying an encapsulated inner IPv4+TCP packet whose checksum
    // is deferred via VIRTIO_NET_HDR_F_NEEDS_CSUM at (csum_start = inner TCP, csum_offset = 16).
    // The NAT helper forwards UDP payload bytes untouched, so the host receives a valid inner
    // checksum only if `HelperNetCard::send` completed it at the guest-requested location.
    let mut encap = vec![0u8; 14 + 20 + 8 + 20 + 24];
    encap[0..6].copy_from_slice(&gw_mac);
    encap[6..12].copy_from_slice(&MAC);
    encap[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    encap[14] = 0x45;
    encap[16..18].copy_from_slice(&72u16.to_be_bytes());
    encap[22] = 64;
    encap[23] = 17; // outer UDP
    encap[26..30].copy_from_slice(&[10, 0, 2, 15]);
    encap[30..34].copy_from_slice(&[10, 0, 2, 2]);
    let ocsum = !fold(sum_words(&encap[14..34]));
    encap[24..26].copy_from_slice(&ocsum.to_be_bytes());
    encap[34..36].copy_from_slice(&4789u16.to_be_bytes());
    encap[36..38].copy_from_slice(&gw_src_port.to_be_bytes());
    encap[38..40].copy_from_slice(&52u16.to_be_bytes()); // outer UDP len = 8 + 44
    // Inner IPv4 + TCP starting at offset 42 (inner TCP at offset 62).
    let iip = 42;
    encap[iip] = 0x45;
    encap[iip + 2..iip + 4].copy_from_slice(&44u16.to_be_bytes());
    encap[iip + 9] = 6;
    encap[iip + 12..iip + 16].copy_from_slice(&[172, 16, 1, 1]);
    encap[iip + 16..iip + 20].copy_from_slice(&[172, 16, 1, 2]);
    let icsum = !fold(sum_words(&encap[iip..iip + 20]));
    encap[iip + 10..iip + 12].copy_from_slice(&icsum.to_be_bytes());
    let itcp = iip + 20;
    encap[itcp..itcp + 2].copy_from_slice(&40000u16.to_be_bytes());
    encap[itcp + 2..itcp + 4].copy_from_slice(&80u16.to_be_bytes());
    encap[itcp + 12] = 0x50;
    encap[itcp + 20..itcp + 24].copy_from_slice(b"nat!");
    let inner_pseudo = fold(sum_words(&encap[iip + 12..iip + 20]) + 6 + 24);
    encap[itcp + 16..itcp + 18].copy_from_slice(&inner_pseudo.to_be_bytes());

    let mut hdr = [0u8; VIRTIO_NET_HDR_LEN];
    hdr[0] = super::super::VIRTIO_NET_HDR_F_NEEDS_CSUM;
    hdr[6..8].copy_from_slice(&(itcp as u16).to_le_bytes());
    hdr[8..10].copy_from_slice(&16u16.to_le_bytes());
    let mut tx_buf = hdr.to_vec();
    tx_buf.extend_from_slice(&encap);
    let tx_gpa = BUFFERS + 5 * BUFFER;
    guest.mem.write_bytes(tx_gpa, &tx_buf).unwrap();
    guest.describe(RINGS[1], 1, (tx_gpa, tx_buf.len() as u32, 0, 0));
    guest.offer(TX_QUEUE, 2, 1);
    guest.wait_used(TX_QUEUE, 2);

    let mut received = [0u8; 256];
    let n = host_sock.recv(&mut received).expect("host UDP socket must receive NAT-forwarded payload");
    assert_eq!(n, 44);
    assert_eq!(&received[40..44], b"nat!");
    assert_ne!(
        &received[36..38],
        &inner_pseudo.to_be_bytes(),
        "inner checksum field was left as raw pseudo-header sum"
    );
    assert_eq!(
        !fold(sum_words(&received[12..20]) + 6 + 24 + sum_words(&received[20..44])),
        0,
        "NAT card must complete guest-requested partial checksum at (csum_start, csum_offset)"
    );
    drop(guest);
    drop(server);
}
