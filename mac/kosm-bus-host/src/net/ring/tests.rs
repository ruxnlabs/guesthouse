// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_NET_SIZE, KOSM_BUS_PAGE_SIZE, KOSM_NET_MAX_DOORBELL_QUEUES, net_arena_size_for_queues,
};

#[test]
fn host_owned_tx_tail_rx_head_and_epochs_ignore_guest_shm_tampering() {
    let shm = Arc::new(
        ShmRegion::create_anonymous_unlinked(
            &std::env::temp_dir(),
            "net-ring-trust",
            KOSM_BUS_BAR4_NET_SIZE as usize,
        )
        .unwrap(),
    );
    shm.zero_range(
        0,
        (KOSM_BUS_PAGE_SIZE + KOSM_NET_MAX_DOORBELL_QUEUES * KOSM_NET_RING_REGION_SIZE) as usize,
    );
    let arena_size = net_arena_size_for_queues(1).unwrap();
    let tx_ring_off = net_tx_ring_offset(0).unwrap();
    let rx_ring_off = net_rx_ring_offset(0).unwrap();
    init_net_ring(&shm, tx_ring_off, net_tx_queue(0).unwrap(), KOSM_BUS_MSIX_NET_TX_BASE, true);
    init_net_ring(&shm, rx_ring_off, net_rx_queue(0).unwrap(), KOSM_BUS_MSIX_NET_RX_BASE, false);

    let (mut tx, mut rx) =
        NetRingSet::new(Arc::clone(&shm), Arc::new(HostCallbacks::default()), 1, arena_size).into_parts();

    let tx_hdr = shm.ring_hdr_at(tx_ring_off as usize);
    let rx_hdr = shm.ring_hdr_at(rx_ring_off as usize);
    let tx_desc_base = (tx_ring_off + KOSM_NET_RING_DESC_OFF) as usize;
    let rx_desc_base = (rx_ring_off + KOSM_NET_RING_DESC_OFF) as usize;
    let tx_arena_off = KOSM_NET_ARENAS_BASE_OFF as usize;
    let rx_arena_off = (KOSM_NET_ARENAS_BASE_OFF + arena_size) as usize;

    let write_tx_frame = |slot: usize, off: u32, next: u32, byte: u8| {
        let payload = [byte; 64];
        let arena_ptr = shm.ptr_at(tx_arena_off + off as usize, payload.len()).unwrap();
        let desc_ptr = shm.ptr_at(tx_desc_base + slot * size_of::<KosmNetDesc>(), 32).unwrap();
        let desc = KosmNetDesc {
            data_off: off,
            data_len: payload.len() as u32,
            arena_next: next,
            ..Default::default()
        };
        // SAFETY: both offsets are checked within mapped SHM.
        unsafe {
            shm_write_bytes(arena_ptr, &payload);
            atomic_write_net_desc(desc_ptr, desc);
        }
    };

    // 1. Guest tampers with TX `hdr.tail` to hide pending frame 0.
    write_tx_frame(0, 0, 64, 0xAA);
    tx_hdr.head.store(1, Ordering::Release);
    tx_hdr.tail.store(1, Ordering::Release);
    assert!(tx.prepare_sleep_check_tx(), "host must compare head against private tx_tail, not SHM tail");

    let mut scratch = Vec::new();
    let mut seen = Vec::new();
    let (consumed, stopped) = tx.drain_tx(&mut scratch, |frame, _| {
        seen.push(frame.to_vec());
        TxDrainAction::Consumed
    });
    assert_eq!((consumed, stopped), (1, false));
    assert_eq!(seen, vec![vec![0xAA; 64]]);
    assert_eq!(tx_hdr.tail.load(Ordering::Acquire), 1);

    // 2. Guest rewinds TX `hdr.tail` back to 0 to try to replay frame 0 alongside frame 1.
    write_tx_frame(1, 64, 128, 0xBB);
    tx_hdr.head.store(2, Ordering::Release);
    tx_hdr.tail.store(0, Ordering::Release);
    seen.clear();
    let (consumed, _) = tx.drain_tx(&mut scratch, |frame, _| {
        seen.push(frame.to_vec());
        TxDrainAction::Consumed
    });
    assert_eq!(consumed, 1, "host must not replay slot 0 when guest rewinds SHM tail");
    assert_eq!(seen, vec![vec![0xBB; 64]]);
    assert_eq!(tx_hdr.tail.load(Ordering::Acquire), 2);

    // 3. Guest backward `head` rewind (2 -> 0 -> 2) must never rewind private `tx_tail` or
    //    replay previously consumed slots; queue stays desynced until `reset_all()`.
    tx_hdr.head.store(0, Ordering::Release);
    seen.clear();
    let (consumed, _) = tx.drain_tx(&mut scratch, |frame, _| {
        seen.push(frame.to_vec());
        TxDrainAction::Consumed
    });
    assert_eq!(consumed, 0);
    assert!(seen.is_empty());
    assert_eq!(tx_hdr.tail.load(Ordering::Acquire), 2, "must not rewind SHM tail");
    assert!(!tx.prepare_sleep_check_tx(), "desynced queue must not spin sleep check");

    // Restoring head to 2 or 3 while desynced must not replay slots before explicit reset.
    tx_hdr.head.store(2, Ordering::Release);
    let (consumed, _) = tx.drain_tx(&mut scratch, |frame, _| {
        seen.push(frame.to_vec());
        TxDrainAction::Consumed
    });
    assert_eq!(consumed, 0);
    assert!(seen.is_empty());
    assert!(!tx.prepare_sleep_check_tx());

    // Forward overrun (`head - tx_tail > cap`) after reset also latches desync without mutating tail.
    tx.reset_all();
    let desync_head = u64::from(KOSM_NET_RING_ENTRIES) + 7;
    tx_hdr.head.store(desync_head, Ordering::Release);
    let (consumed, _) = tx.drain_tx(&mut scratch, |_, _| TxDrainAction::Consumed);
    assert_eq!(consumed, 0);
    assert_eq!(tx_hdr.tail.load(Ordering::Acquire), 0);
    assert!(!tx.prepare_sleep_check_tx());

    // 4. Guest tampers with RX `hdr.head` (rewinds to 0 or fakes full ring).
    let rx0 = [0x11u8; 64];
    let rx1 = [0x22u8; 64];
    rx.push_rx(0, &rx0).unwrap();
    assert_eq!(rx_hdr.head.load(Ordering::Acquire), 1);

    // Fake full ring in SHM: host must still see `rx_head == 1 < cap`.
    rx_hdr.head.store(u64::from(KOSM_NET_RING_ENTRIES), Ordering::Release);
    assert!(rx.can_push_rx(0, rx1.len()));

    // Rewind `rx_hdr.head` to 0 in SHM: host must still write slot 1 and publish head = 2.
    rx_hdr.head.store(0, Ordering::Release);
    rx.push_rx(0, &rx1).unwrap();
    assert_eq!(rx_hdr.head.load(Ordering::Acquire), 2);

    for (slot, expected_byte) in [(0usize, 0x11u8), (1usize, 0x22u8)] {
        let desc_ptr = shm.ptr_at(rx_desc_base + slot * size_of::<KosmNetDesc>(), 32).unwrap();
        // SAFETY: verified within mapped SHM.
        let desc = unsafe { atomic_read_net_desc(desc_ptr) };
        assert_eq!(desc.data_len, 64);
        let mut got = [0u8; 64];
        let frame_ptr = shm.ptr_at(rx_arena_off + desc.data_off as usize, 64).unwrap();
        // SAFETY: verified within mapped SHM.
        unsafe { shm_read_bytes(frame_ptr, &mut got) };
        assert_eq!(got, [expected_byte; 64]);
    }

    // 5. Guest tampers with TX/RX `hdr.epoch`: reset_all increments monotonically from host state.
    tx_hdr.epoch.store(9999, Ordering::Release);
    rx_hdr.epoch.store(0, Ordering::Release);
    tx.reset_all();
    rx.reset_all();
    assert_eq!(tx_hdr.epoch.load(Ordering::Acquire), 3);
    assert_eq!(rx_hdr.epoch.load(Ordering::Acquire), 2);

    tx_hdr.epoch.store(u32::MAX, Ordering::Release);
    rx_hdr.epoch.store(42, Ordering::Release);
    tx.reset_all();
    rx.reset_all();
    assert_eq!(tx_hdr.epoch.load(Ordering::Acquire), 4);
    assert_eq!(rx_hdr.epoch.load(Ordering::Acquire), 3);

    // Post-reset private cursors restarted at 0.
    write_tx_frame(0, 0, 64, 0xCC);
    tx_hdr.head.store(1, Ordering::Release);
    seen.clear();
    let (consumed, _) = tx.drain_tx(&mut scratch, |frame, _| {
        seen.push(frame.to_vec());
        TxDrainAction::Consumed
    });
    assert_eq!(consumed, 1);
    assert_eq!(seen, vec![vec![0xCC; 64]]);
    assert_eq!(tx_hdr.tail.load(Ordering::Acquire), 1);
}
