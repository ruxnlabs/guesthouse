// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;
use crate::devices::vmbus::{GpaRange, InMemoryVmbusChannel, VmbusPacket, VmbusPacketKind};
use std::cell::Cell;
use std::collections::VecDeque;

#[derive(Default)]
struct Peer {
    input: VecDeque<u8>,
    eof: bool,
    output: Vec<u8>,
    limit: usize,
    shutdown: Cell<bool>,
}

impl Read for Peer {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.input.is_empty() && !self.eof {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.input.read(buf)
    }
}

impl Write for Peer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        assert!(!self.shutdown.get());
        if self.limit == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let count = buf.len().min(self.limit).min(3);
        self.limit -= count;
        self.output.extend(&buf[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Stream for Peer {
    fn shutdown_write(&self) -> io::Result<()> {
        assert!(!self.shutdown.replace(true));
        Ok(())
    }
}

fn data(bytes: &[u8]) -> VmbusPacket {
    let mut payload = vec![1, 0, 0, 0];
    payload.extend((bytes.len() as u32).to_le_bytes());
    payload.extend(bytes);
    payload.resize(payload.len().next_multiple_of(8), 0xaa);
    VmbusPacket { kind: VmbusPacketKind::Inband, flags: 0, transaction_id: 0, ranges: vec![], payload }
}

fn opened() -> (HvSocket, std::sync::Arc<InMemoryVmbusChannel>) {
    let socket = HvSocket::new(Service::Agent, VmbusGuid([7; 16]), || {});
    let guest = InMemoryVmbusChannel::new(1, 16);
    socket.on_open(guest.handle(), &[0; 120]).unwrap();
    (socket, guest)
}

#[test]
fn the_offer_distinguishes_the_listener_from_the_connecting_guest() {
    for service in [Service::Agent, Service::Clipboard, Service::Session, Service::Share] {
        let cfg = HvSocket::new(service, VmbusGuid([7; 16]), || {}).config();
        assert_eq!(cfg.instance_id.0, [7; 16]);
        assert_eq!(cfg.class_id, service.id());
        assert_eq!(cfg.channel_flags, 0x2011);
        assert_eq!(cfg.user_data[4], u8::from(service != Service::Share));
        assert_eq!(&cfg.user_data[5..10], &[0, 1, 0, 0, 0]);
        assert_eq!(&cfg.user_data[10..], &[0; 110]);
    }
    assert_eq!(Service::Share.id(), VmbusGuid::parse("0000c351-facb-11e6-bd58-64006a7986d3").unwrap());
}

#[test]
fn short_writes_and_full_rings_preserve_every_byte_before_each_fin() {
    let (socket, guest) = opened();
    guest.push_from_guest(data(b"first"));
    guest.push_from_guest(data(b"second"));
    guest.push_from_guest(data(b""));
    let mut peer = Peer { limit: 2, input: b"abcdefgh".to_vec().into(), eof: true, ..Default::default() };
    assert!(matches!(socket.service(&mut peer), Ok(Work::Wait { write: true, draining: true, .. })));
    assert_eq!(peer.output, b"fi");
    assert!(!peer.shutdown.get());
    peer.limit = 100;
    socket.service(&mut peer).unwrap();
    assert!(peer.shutdown.get());
    assert_eq!(peer.output, b"firstsecond");
    assert_eq!(guest.pop_to_guest().unwrap().payload, data(b"abcdefgh").payload);
    assert!(matches!(socket.service(&mut peer), Ok(Work::Wait { draining: true, .. })));
    assert_eq!(guest.pop_to_guest().unwrap().payload, data(b"").payload);
    assert_eq!(socket.service(&mut peer), Ok(Work::Closed));
}

#[test]
fn a_guest_fin_leaves_the_response_path_open() {
    let (socket, guest) = opened();
    let mut peer = Peer::default();
    guest.push_from_guest(data(b""));
    socket.service(&mut peer).unwrap();
    assert!(peer.shutdown.get());
    peer.input.extend(b"reply");
    socket.service(&mut peer).unwrap();
    assert_eq!(&guest.pop_to_guest().unwrap().payload[8..], b"reply");
    socket.on_close();
    assert_eq!(socket.service(&mut peer), Ok(Work::Closed));
}

#[test]
fn closing_before_the_socket_wakes_preserves_a_partial_write_and_the_rest_of_the_reply() {
    let (socket, guest) = opened();
    guest.push_from_guest(data(b"first"));
    guest.push_from_guest(data(b"second"));
    guest.push_from_guest(data(b""));
    let mut peer = Peer { limit: 2, ..Default::default() };
    socket.service(&mut peer).unwrap();
    assert_eq!(peer.output, b"fi");
    socket.on_guest_closing();
    socket.on_close();
    guest.push_from_guest(data(b"after close"));
    assert!(matches!(socket.service(&mut peer), Ok(Work::Wait { write: true, progress: false, .. })));
    peer.limit = 20;
    for _ in 0..2 {
        assert!(matches!(socket.service(&mut peer), Ok(Work::Wait { write: true, progress: true, .. })));
    }
    assert_eq!(socket.service(&mut peer), Ok(Work::Closed));
    assert_eq!(peer.output, b"firstsecond");
    assert!(peer.shutdown.get());
}

#[test]
fn the_final_copy_is_bounded_even_if_the_guest_keeps_writing() {
    use crate::devices::vmbus::VmbusChannelTransport;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    for (count, len) in [(14_000, 1), (17, 16 * 1024)] {
        let (socket, guest) = opened();
        for _ in 0..count {
            guest.push_from_guest(data(&vec![42; len]));
        }
        socket.on_guest_closing();
        socket.on_close();
        assert!(socket.is_closed());
    }

    // A guest refilling the ring from another vCPU can never push take_tail past its entry snapshot.
    struct EndlessGuest {
        reads: AtomicUsize,
    }
    impl VmbusChannelTransport for EndlessGuest {
        fn channel_id(&self) -> u32 {
            1
        }
        fn connection_id(&self) -> u32 {
            1
        }
        fn open_id(&self) -> u32 {
            1
        }
        fn is_open(&self) -> bool {
            true
        }
        fn can_send(&self, _: usize) -> bool {
            true
        }
        fn guest_pending_bytes(&self) -> usize {
            400
        }
        fn send_packet(&self, _: VmbusPacketKind, _: u16, _: u64, _: &[u8]) -> Result<bool, VmmError> {
            Ok(true)
        }
        fn try_recv_packet(&self) -> Result<Option<VmbusPacket>, VmmError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(Some(data(b"a")))
        }
        fn notify_guest(&self) -> Result<(), VmmError> {
            Ok(())
        }
        fn set_host_interrupt_mask(&self, _: bool) {}
    }

    let endless = Arc::new(EndlessGuest { reads: AtomicUsize::new(0) });
    let socket = HvSocket::new(Service::Agent, VmbusGuid([7; 16]), || {});
    socket.on_open(VmbusChannelHandle::from_transport(endless.clone()), &[0; 120]).unwrap();
    socket.on_guest_closing();
    socket.on_close();
    assert_eq!(endless.reads.load(Ordering::Relaxed), 10);
}

#[test]
fn random_guest_packets_cannot_expose_padding_or_unchecked_lengths() {
    let setting =
        |name, default: u64| std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default);
    let mut seed = setting("FUZZ_SEED", 0x273b_1197).max(1);
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as u32
    };
    for _ in 0..setting("FUZZ_ROUNDS", 10_000) {
        let len = (random() % 129) as usize;
        let bytes: Vec<_> = (0..len).map(|_| random() as u8).collect();
        let mut packet = data(&bytes);
        let mutation = random() % 7;
        match mutation {
            0 => packet.payload.truncate(random() as usize % packet.payload.len()),
            1 => packet.payload[4..8].copy_from_slice(&random().max(129).to_le_bytes()),
            2 => packet.payload[..4].copy_from_slice(&random().max(2).to_le_bytes()),
            3 => packet.kind = VmbusPacketKind::GpaDirect,
            4 => packet.flags = (random() as u16).max(1),
            5 => packet.ranges.push(GpaRange { base: 0, len: 1 }),
            _ => {}
        }
        let (socket, guest) = opened();
        let mut peer = Peer { limit: 500, ..Default::default() };
        guest.push_from_guest(packet);
        let result = socket.service(&mut peer);
        if mutation == 6 {
            if result.unwrap() == Work::Again {
                socket.service(&mut peer).unwrap();
            }
            assert_eq!(peer.output, bytes);
            assert_eq!(peer.shutdown.get(), len == 0);
        } else {
            assert!(result.is_err());
            assert!(peer.output.is_empty());
            assert!(!peer.shutdown.get());
        }
    }
    let (socket, guest) = opened();
    guest.push_from_guest(data(&vec![0; 16 * 1024 + 1]));
    assert!(socket.service(&mut Peer::default()).is_err());
}

#[test]
fn many_small_packets_before_close_preserve_the_entire_reply() {
    let (socket, guest) = opened();
    for i in 0..300usize {
        guest.push_from_guest(data(&[(i & 0xff) as u8]));
    }
    guest.push_from_guest(data(b""));
    socket.on_guest_closing();
    socket.on_close();
    let mut peer = Peer { limit: 1024, ..Default::default() };
    loop {
        match socket.service(&mut peer).unwrap() {
            Work::Closed => break,
            Work::Wait { write: true, .. } => {}
            other => panic!("unexpected work: {other:?}"),
        }
    }
    let expected: Vec<u8> = (0..300usize).map(|i| (i & 0xff) as u8).collect();
    assert_eq!(peer.output, expected);
    assert!(peer.shutdown.get());
}

#[test]
fn a_larger_ring_sends_larger_host_chunks_up_to_the_pipe_limit() {
    let socket = HvSocket::new(Service::Agent, VmbusGuid([7; 16]), || {});
    let guest = InMemoryVmbusChannel::new(1, 64 * 1024);
    socket.on_open(guest.handle(), &[0; 120]).unwrap();
    let mut peer = Peer { input: vec![0x5a; 16 * 1024].into(), ..Default::default() };
    let _ = socket.service(&mut peer).unwrap();
    let pkt = guest.pop_to_guest().expect("expected one 16 KiB packet");
    assert_eq!(pkt.payload.len(), 8 + 16 * 1024);
    assert!(guest.pop_to_guest().is_none());

    // A one-page ring stays at the 2 KiB floor.
    let small = HvSocket::new(Service::Agent, VmbusGuid([7; 16]), || {});
    let small_guest = InMemoryVmbusChannel::new(2, 4096);
    small.on_open(small_guest.handle(), &[0; 120]).unwrap();
    let mut small_peer = Peer { input: vec![0x5a; 4096].into(), ..Default::default() };
    let _ = small.service(&mut small_peer).unwrap();
    let first = small_guest.pop_to_guest().expect("expected first 2 KiB packet");
    assert_eq!(first.payload.len(), 8 + 2048);
}

#[test]
fn closing_without_a_fin_never_turns_a_prefix_into_a_clean_shutdown() {
    let (socket, _) = opened();
    socket.on_guest_closing();
    socket.on_close();
    assert_eq!(socket.service(&mut Peer::default()), Ok(Work::Truncated));
    let (socket, guest) = opened();
    guest.push_from_guest(data(b"abc"));
    socket.on_guest_closing();
    socket.on_close();
    let mut peer = Peer { limit: 3, ..Default::default() };
    assert_eq!(socket.service(&mut peer), Ok(Work::Truncated));
    assert_eq!(peer.output, b"abc");
    assert!(!peer.shutdown.get());
}
