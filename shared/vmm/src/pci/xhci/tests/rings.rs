// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::super::trb::EventRing;
use super::*;
use crate::gic::IrqEvent;
use std::sync::atomic::{Ordering, fence};
use std::time::{Duration, Instant};

#[test]
fn polling_the_cycle_bit_sees_the_complete_little_endian_trb() {
    let mem = GuestMemory::new(0x100000).unwrap();
    let slots = (0..4096).map(|i| EVT_RING + 16 * i);
    let event = |gpa: u64| Trb { param: !gpa, status: 0x1234_5678, control: 0x7654_3211 };
    std::thread::scope(|scope| {
        let producer = slots.clone();
        scope.spawn(|| {
            for gpa in producer {
                assert!(event(gpa).write(&mem, gpa));
            }
        });
        let end = Instant::now() + Duration::from_secs(3);
        for gpa in slots {
            while mem.read_u32_le(gpa + 12).unwrap() & 1 == 0 {
                assert!(Instant::now() < end, "cycle bit not published at {gpa:#x}");
                std::hint::spin_loop();
            }
            fence(Ordering::Acquire);
            assert_eq!(mem.read_u64_le(gpa), Some(!gpa));
            assert_eq!(mem.read_u32_le(gpa + 8), Some(0x1234_5678));
            assert_eq!(mem.read_u32_le(gpa + 12), Some(0x7654_3211));
        }
    });
    let short = RAM_BASE + mem.size() as u64 - 12;
    assert!(!event(short).write(&mem, short));
    assert_eq!(mem.read_u64_le(short), Some(0));
}

#[test]
fn full_event_ring_preserves_unread_trbs_until_erdp_advances() {
    let high_base = 1 << 32;
    let mem = Arc::new(GuestMemory::new_split(RAM_BASE, 1 << 20, high_base, 2 << 20).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let cfg = XhciConfig { intx_intid: 35, ..Default::default() };
    let xhci = XhciPci::new(cfg, Arc::clone(&mem), irq.clone()).unwrap();
    let mut h = Harness::on(xhci.into(), mem, irq);
    let second = high_base + 0x100;
    h.mem.write_u32_le(ERST + 8, 2).unwrap();
    h.mem.write_u64_le(ERST + 16, second).unwrap();
    h.mem.write_u32_le(ERST + 24, 2).unwrap();
    h.xhci.bar_write(0, RT_IR0_BASE + IR_ERSTSZ, 4, 2);
    h.xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, ERST);
    assert!(!pending(&h));
    let noop = Trb { control: TRB_NOOP_CMD << 10, ..Default::default() };
    for _ in 0..2 {
        h.push_cmd(noop);
    }
    h.irq.take_events();
    h.push_cmd(noop);
    assert_eq!(h.irq.take_events(), [IrqEvent::Spi { intid: 35, level: true }]);
    let snapshot =
        |h: &Harness| [EVT_RING, EVT_RING + 16, second, second + 16].map(|p| Trb::read(&h.mem, p).unwrap());
    let full = snapshot(&h);
    for (i, event) in full[..2].iter().enumerate() {
        assert_eq!((event.trb_type(), event.param), (TRB_CMD_COMPLETION, CMD_RING + i as u64 * 16));
    }
    assert!(is_full_error(&full[2]));
    assert!(full[..3].iter().all(Trb::cycle));
    // The slot before ERDP stays empty.
    assert_eq!(full[3], Trb::default());
    assert!(pending(&h));
    h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 8, EVT_RING | ERDP_EHB);
    h.irq.take_events();
    h.push_cmd(noop);
    assert_eq!(snapshot(&h), full);
    assert!(h.irq.take_events().is_empty());

    // An event between the two dword writes must still see the full ring.
    h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 4, (second & 0xffff_ffff) | ERDP_EHB);
    h.push_cmd(noop);
    assert_eq!(snapshot(&h), full);
    // The first segment is free: there is room for one event and the next error. The producer wraps
    // and flips its cycle in between.
    h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_HI, 4, second >> 32);
    let cmd = CMD_RING + h.cmd_off;
    h.push_cmd(noop);
    h.push_cmd(noop);
    h.push_cmd(noop);
    let after = snapshot(&h);
    assert_eq!(
        after[3],
        Trb { control: (TRB_CMD_COMPLETION << 10) | 1, ..Trb::cmd_completion(cmd, CC_SUCCESS, 0) }
    );
    assert!(is_full_error(&after[0]) && !after[0].cycle());
    assert_eq!(after[1..3], full[1..3]);
    assert!(pending(&h));
    // High half first: nothing happens before the low one.
    h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_HI, 4, EVT_RING >> 32);
    assert!(pending(&h));
    h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 4, (EVT_RING + 16) | ERDP_EHB);
    assert!(!pending(&h));
}

fn pending(h: &Harness) -> bool {
    h.xhci.core.state.lock().unwrap().event_ring.has_pending_events()
}

/// Host Controller Event, Event Ring Full Error.
fn is_full_error(event: &Trb) -> bool {
    (event.trb_type(), event.status >> 24) == (37, 21)
}

#[test]
fn a_guest_that_empties_a_full_event_ring_gets_the_events_after_it() {
    const SLOTS: u64 = 64;
    let mem = GuestMemory::new(0x100000).unwrap();
    mem.write_u64_le(ERST, EVT_RING).unwrap();
    mem.write_u32_le(ERST + 8, SLOTS as u32).unwrap();
    let mut ring = EventRing::default();
    (ring.erstsz, ring.iman) = (1, IMAN_IE);
    ring.set_erstba(&mem, ERST);

    // The guest, with a consumer cycle and index of its own.
    let (mut index, mut cycle) = (0, true);
    let mut consume = |ring: &mut EventRing| {
        let mut events = Vec::new();
        loop {
            let event = Trb::read(&mem, EVT_RING + index * 16).unwrap();
            if event.cycle() != cycle {
                break;
            }
            events.push(event);
            assert!(events.len() < SLOTS as usize, "a lap without an end");
            index = (index + 1) % SLOTS;
            cycle ^= index == 0;
        }
        ring.set_erdp((EVT_RING + index * 16) | ERDP_EHB);
        events
    };
    // Each round begins one slot further back than the last, so the error comes to lie in every slot.
    for round in 0..2 * SLOTS {
        let event = |i: u64| Trb::cmd_completion((round << 20) | (i << 4), CC_SUCCESS, 0);
        for i in 0..SLOTS - 2 {
            assert!(ring.push(&mem, event(i)), "round {round}, event {i}");
        }
        assert!(!ring.full);
        // This one still raises an interrupt, for the error. The next ones find no slot.
        assert!(ring.push(&mem, event(SLOTS)));
        assert!(ring.full && ring.has_pending_events());
        for _ in 0..3 {
            assert!(!ring.push(&mem, event(SLOTS)));
        }
        let events = consume(&mut ring);
        assert_eq!(events.len() as u64, SLOTS - 1);
        for (i, got) in (0..SLOTS - 2).zip(&events) {
            assert_eq!(got.param, event(i).param, "round {round}");
        }
        assert!(is_full_error(events.last().unwrap()));
        assert!(!ring.full && !ring.has_pending_events());

        assert!(ring.push(&mem, event(SLOTS + 1)));
        assert!(ring.has_pending_events());
        let events = consume(&mut ring);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].param, event(SLOTS + 1).param);
        assert!(!ring.has_pending_events());
    }
}

#[test]
fn a_full_event_ring_goes_on_through_the_registers_once_it_is_read() {
    let (mut h, _) = Harness::new(None);
    h.drain_evts();
    let acknowledge = |h: &Harness| {
        let erdp = EVT_RING + (h.evt_off % (64 * 16));
        h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 4, erdp | ERDP_EHB);
        h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_HI, 4, 0);
    };
    acknowledge(&h);
    let noop = Trb { control: TRB_NOOP_CMD << 10, ..Default::default() };
    for _ in 0..70 {
        h.push_cmd(noop);
    }
    assert!(pending(&h));
    h.irq.take_events();
    // The guest reads on over the wrap, with the other cycle.
    let mut events = Vec::new();
    let mut cycle = true;
    while let Some(event) = Trb::read(&h.mem, EVT_RING + h.evt_off).filter(|event| event.cycle() == cycle) {
        events.push(event);
        h.evt_off = (h.evt_off + 16) % (64 * 16);
        cycle ^= h.evt_off == 0;
        assert!(events.len() < 64);
    }
    assert_eq!(events.len(), 63);
    assert!(is_full_error(&events[62]));
    acknowledge(&h);
    assert!(!pending(&h));
    h.irq.take_events();

    let cmd = CMD_RING + h.cmd_off;
    h.push_cmd(noop);
    let event = Trb::read(&h.mem, EVT_RING + h.evt_off).unwrap();
    assert_eq!((event.trb_type(), event.param, event.cycle()), (TRB_CMD_COMPLETION, cmd, cycle));
    assert_eq!(h.irq.take_events(), [IrqEvent::Spi { intid: 35, level: true }]);
}

#[test]
fn the_command_ring_runs_until_a_stop_an_abort_a_halt_or_a_reset() {
    let noop = Trb { control: TRB_NOOP_CMD << 10, ..Default::default() };
    let running = |h: &Harness| h.xhci.bar_read(0, OP_CRCR_LO, 4) == CRCR_CRR;
    let run = u64::from(USBCMD_RS | USBCMD_INTE);
    for (reg, value) in [
        (OP_CRCR_LO, CRCR_CS),
        (OP_CRCR_LO, CRCR_CA),
        (OP_USBCMD, u64::from(USBCMD_INTE)),
        (OP_USBCMD, u64::from(USBCMD_HCRST)),
    ] {
        let (mut h, _) = Harness::new(None);
        h.drain_evts();
        assert!(!running(&h));
        h.push_cmd(noop);
        assert_eq!(h.next_evt().unwrap().param, CMD_RING);
        assert!(running(&h), "it has nothing to do, and still runs");
        // Neither the pointer nor the cycle can be changed under it.
        h.xhci.bar_write(0, OP_CRCR_LO, 8, CMD_RING);
        h.push_cmd(noop);
        assert_eq!(h.next_evt().unwrap().param, CMD_RING + 16);

        h.xhci.bar_write(0, reg, 4, value);
        assert!(!running(&h), "{reg:#x} = {value:#x}");
        let stopped = h.next_evt().map(|event| (event.status >> 24, event.param));
        assert_eq!(stopped, (reg == OP_CRCR_LO).then_some((24, CMD_RING + 32)));
        if value == u64::from(USBCMD_HCRST) {
            continue;
        }
        if reg == OP_USBCMD {
            // The doorbell of a halted controller starts nothing.
            h.xhci.bar_write(0, DBOFF, 4, 0);
            assert!(!running(&h));
            h.xhci.bar_write(0, OP_USBCMD, 4, run);
            h.drain_evts();
        }
        h.push_cmd(noop);
        assert_eq!(h.next_evt().unwrap().param, CMD_RING + 32);
        assert!(running(&h));
    }
}

#[test]
fn a_stopped_command_ring_ignores_stop_and_abort_and_takes_the_pointer() {
    let noop = Trb { control: TRB_NOOP_CMD << 10, ..Default::default() };
    for op in [CRCR_CS, CRCR_CA, CRCR_CS | CRCR_CA] {
        let (mut h, _) = Harness::new(None);
        h.drain_evts();
        h.push_cmd(noop);
        h.next_evt().unwrap();
        h.xhci.bar_write(0, OP_CRCR_LO, 8, op);
        assert_eq!(h.next_evt().unwrap().status >> 24, 24);
        h.irq.take_events();

        let other = CMD_RING + 0x400;
        h.xhci.bar_write(0, OP_CRCR_LO, 8, other | CRCR_RCS | op);
        assert!(h.next_evt().is_none());
        assert!(h.irq.take_events().is_empty());
        assert_eq!(h.xhci.bar_read(0, OP_CRCR_LO, 8), 0);
        h.cmd_off = 0x400;
        h.push_cmd(noop);
        assert_eq!(h.next_evt().unwrap().param, other);
    }
}

#[test]
fn high_half_of_a_split_abort_cannot_rewind_a_consumed_command() {
    for size in [4, 8] {
        let (mut h, _) = Harness::new(None);
        h.drain_evts();
        h.xhci.bar_write(0, OP_CRCR_LO, size, CMD_RING | CRCR_RCS);
        h.push_cmd(Trb { control: TRB_NOOP_CMD << 10, ..Default::default() });
        assert_eq!(h.next_evt().unwrap().param, CMD_RING);
        h.xhci.bar_write(0, OP_CRCR_HI, 4, 0);
        h.xhci.bar_write(0, OP_CRCR_LO, 4, CRCR_CA);
        let stopped = h.next_evt().unwrap();
        assert_eq!((stopped.status >> 24, stopped.param), (24, CMD_RING + 16));
        // Resume without reprogramming the pointer.
        h.push_cmd(Trb { control: TRB_NOOP_CMD << 10, ..Default::default() });
        assert_eq!(h.next_evt().unwrap().param, CMD_RING + 16);
        assert!(h.next_evt().is_none());
    }
}

#[test]
fn command_ring_stop_and_abort_report_the_live_cursor_and_hide_pointer_bits() {
    for (op, size, interrupts) in [(CRCR_CS, 8, true), (CRCR_CA, 4, true), (CRCR_CA, 8, false)] {
        let (mut h, _) = Harness::new(None);
        h.drain_evts();
        let ring = (3 << 32) | CMD_RING;
        h.xhci.bar_write(0, OP_CRCR_LO, 4, CMD_RING | CRCR_RCS);
        h.xhci.bar_write(0, OP_CRCR_HI, 4, ring >> 32);
        assert_eq!(h.xhci.bar_read(0, OP_CRCR_LO, 8), 0);
        assert_eq!(h.xhci.bar_read(0, OP_CRCR_HI, 4), 0);
        let cursor = {
            let mut st = h.xhci.core.state.lock().unwrap();
            assert_eq!(st.cmd_cursor.dequeue, ring);
            assert!(st.cmd_cursor.cycle);
            st.cmd_cursor.advance();
            st.crcr |= CRCR_CRR;
            st.cmd_cursor
        };
        assert_eq!(h.xhci.bar_read(0, OP_CRCR_LO, 4), CRCR_CRR);
        assert_eq!(h.xhci.bar_read(0, OP_CRCR_LO, 8), CRCR_CRR);
        h.xhci.bar_write(0, OP_CRCR_LO, 8, 0x8000);
        h.xhci.bar_write(0, OP_CRCR_HI, 4, 7);
        h.xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
        let iman = if interrupts { IMAN_IP | IMAN_IE } else { IMAN_IP };
        h.xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(iman));
        h.irq.take_events();

        h.xhci.bar_write(0, OP_CRCR_LO, size, if size == 4 { op } else { 0xdead_beef_0000 | op });
        if size == 4 {
            h.xhci.bar_write(0, OP_CRCR_HI, 4, 0);
        }
        assert_eq!(h.xhci.bar_read(0, OP_CRCR_LO, 8), 0);
        assert_eq!(h.xhci.core.state.lock().unwrap().cmd_cursor, cursor);
        let event = h.next_evt().unwrap();
        assert_eq!((event.trb_type(), event.status >> 24, event.slot_id()), (TRB_CMD_COMPLETION, 24, 0));
        assert_eq!(event.param, ring + 16);
        assert!(h.next_evt().is_none());
        let expected = interrupts.then_some(IrqEvent::Spi { intid: 35, level: true });
        assert!(h.irq.take_events().into_iter().eq(expected));
        // A subsequent pointer write can start a different ring.
        h.xhci.bar_write(0, OP_CRCR_LO, 8, CMD_RING);
        let st = h.xhci.core.state.lock().unwrap();
        assert_eq!(st.cmd_cursor.dequeue, CMD_RING);
        assert!(!st.cmd_cursor.cycle);
    }
}
