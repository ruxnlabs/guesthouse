// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;

fn publish(g: &Guest) -> (Arc<dyn VmbusDevice>, u32) {
    let device: Arc<dyn VmbusDevice> = Arc::new(Device::default());
    g.bridge.offer_dynamic(g.bridge.socket_contact().unwrap(), device.clone()).unwrap();
    (device, le32(&g.reply(1), 184))
}

#[test]
fn dynamic_offers_follow_the_terminator_and_wait_for_release_before_reuse() {
    let g = Guest::new();
    g.post(&contact(0x50003, 0));
    g.reply(15);
    assert_eq!(g.bridge.socket_contact(), None);
    g.synic.slot_busy.store(true, Ordering::Release);
    g.post(&message(3, &[]));
    let contact = g.bridge.socket_contact().unwrap();
    let first: Arc<dyn VmbusDevice> = Arc::new(Device::default());
    g.bridge.offer_dynamic(contact, first.clone()).unwrap();
    g.eom();
    g.reply(1);
    g.reply(4);
    let id = le32(&g.reply(1), 184);
    assert_ne!(id, 1);
    g.bridge.rescind_dynamic(&first);
    assert_eq!(g.reply(2), message(2, &[id]));
    let (_, second) = publish(&g);
    assert_ne!(id, second);
    g.post(&message(13, &[id]));
    let (third, reused) = publish(&g);
    assert_eq!(id, reused);
    g.bridge.rescind_dynamic(&first);
    g.no_replies();
    g.post(&message(3, &[]));
    g.reply(1);
    g.reply(4);
    g.no_replies();
    g.bridge.reset();
    g.connect(0x50003);
    assert_eq!(g.bridge.offer_dynamic(contact, third), Err(VmmError::NoDevice));
    assert_eq!(publish(&g).1, id);
}

#[test]
fn a_full_control_fifo_delays_but_never_loses_a_rescind() {
    let g = Guest::new();
    g.connect(0x50003);
    let (device, id) = publish(&g);
    g.synic.slot_busy.store(true, Ordering::Release);
    for _ in 0..MAX_PENDING / 2 {
        g.post(&message(3, &[]));
    }
    g.bridge.rescind_dynamic(&device);
    assert_eq!(g.bridge.bus.lock().unwrap().pending.len(), MAX_PENDING);
    g.eom();
    for _ in 0..MAX_PENDING / 2 {
        g.reply(1);
        g.reply(4);
    }
    assert_eq!(g.reply(2), message(2, &[id]));
    g.no_replies();
}

#[test]
fn close_removes_the_rings_before_the_next_guest_can_reuse_the_number() {
    let g = Guest::new();
    g.connect(0x50003);
    let mut stale: Option<VmbusChannelHandle> = None;
    for _ in 0..MAX_DYNAMIC_CHANNELS * 3 {
        let device = Arc::new(Device::default());
        g.bridge.offer_dynamic(g.bridge.socket_contact().unwrap(), device.clone()).unwrap();
        let id = le32(&g.reply(1), 184);
        for (mut msg, kind) in [(header(&PFNS, PFNS.len()), 10), (open(3, 0), 6)] {
            msg[8..12].copy_from_slice(&id.to_le_bytes());
            g.post(&msg);
            assert_eq!(le32(&g.reply(kind), 16), 0);
        }
        let channel = device.handle.lock().unwrap().clone().unwrap();
        if let Some(old) = stale {
            assert_eq!(old.channel_id(), id);
            old.rescind();
            g.no_replies();
            assert!(channel.is_open());
        }
        g.post(&message(7, &[id]));
        assert!(!channel.is_open());
        assert_eq!(g.reply(2), message(2, &[id]));
        g.post(&message(13, &[id]));
        stale = Some(channel);
    }
}

impl crate::devices::hvsock::Stream for std::io::Cursor<Vec<u8>> {
    fn shutdown_write(&self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_close_can_overtake_a_ring_notification_without_losing_the_reply() {
    use crate::devices::hvsock::{HvSocket, Service, Work};
    let g = Guest::new();
    g.connect(0x50003);
    let socket = Arc::new(HvSocket::new(Service::Agent, VmbusGuid([7; 16]), || {}));
    g.bridge.offer_dynamic(g.bridge.socket_contact().unwrap(), socket.clone()).unwrap();
    let id = le32(&g.reply(1), 184);
    for (mut msg, kind) in [(header(&PFNS, PFNS.len()), 10), (open(3, 0), 6)] {
        msg[8..12].copy_from_slice(&id.to_le_bytes());
        g.post(&msg);
        assert_eq!(le32(&g.reply(kind), 16), 0);
    }
    let mut bytes = packet(6, &[], b"\x01\0\0\0\x05\0\0\0reply", 0, 0);
    bytes.extend(packet(6, &[], b"\x01\0\0\0\0\0\0\0", 0, bytes.len()));
    g.tx(0, &bytes);
    g.post(&message(7, &[id]));
    assert_eq!(g.reply(2), message(2, &[id]));
    g.post(&message(13, &[id]));
    assert_eq!(publish(&g).1, id);
    g.tx(0, &[0; 128]);
    let mut peer = std::io::Cursor::new(Vec::new());
    assert_eq!(socket.service(&mut peer), Ok(Work::Closed));
    assert_eq!(peer.into_inner(), b"reply");
}

struct Provider;

impl SocketProvider for Provider {
    fn connect(&self, service: VmbusGuid, _: VmbusGuid) -> Option<Arc<dyn VmbusDevice>> {
        (service.0 == [0xab; 16]).then(|| Arc::new(Device::default()) as Arc<dyn VmbusDevice>)
    }
    fn disconnect(&self) {}
}

#[test]
fn only_an_enabled_provider_can_accept_a_parent_request_with_a_free_channel() {
    let g = Guest::new();
    let mut request = message(21, &[]);
    request.extend([0xcd; 16]);
    request.extend([0xab; 16]);
    g.connect(0x50003);
    g.post(&request);
    assert_eq!(le32(&g.reply(23), 40), 0xc000_0236);
    g.no_replies();
    g.bridge.reset();
    g.bridge.register_socket_provider(Arc::new(Provider)).unwrap();
    g.connect(0x50003);
    for len in 0..40 {
        assert_eq!(g.post_on(1, &request[..len]), HV_STATUS_INVALID_PARAMETER);
    }
    let refused = |msg: &[u8]| {
        g.post(msg);
        let reply = g.reply(23);
        assert_eq!(&reply[8..40], &msg[8..40]);
        assert_eq!(le32(&reply, 40), 0xc000_0236);
        g.no_replies();
    };
    request[39] ^= 1;
    refused(&request);
    request[39] ^= 1;
    request.extend([1; 16]);
    refused(&request);
    request[40..].fill(0);
    g.post(&request);
    let id = le32(&g.reply(1), 184);
    g.no_replies();
    refused(&request);
    g.post(&message(13, &[id]));
    for _ in 0..MAX_DYNAMIC_CHANNELS {
        publish(&g);
    }
    request[8] ^= 1;
    refused(&request[..40]);
}

#[test]
fn a_refusal_uses_the_result_message_from_version_4_1_on() {
    let g = Guest::new();
    g.bridge.register_socket_provider(Arc::new(Provider)).unwrap();
    let request = message(21, &[1; 8]);
    g.connect(0x40000);
    assert_eq!(g.post_on(1, &request), HV_STATUS_ACCESS_DENIED);
    g.no_replies();
    g.connect(0x40001);
    g.post(&request);
    assert_eq!(le32(&g.reply(23), 40), 0xc000_0236);
}
