// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The tablet and the mouse stay unplugged while the firmware runs the controller.

use super::*;

const POLLED: u64 = USBCMD_RS as u64;
const WITH_INTERRUPT: u64 = (USBCMD_RS | USBCMD_INTE) as u64;

fn controller(relative_mouse: bool, pointers_wait_for_system: bool) -> XhciPci {
    let mem = Arc::new(GuestMemory::new(0x100000).unwrap());
    let cfg = XhciConfig { relative_mouse, pointers_wait_for_system, ..Default::default() };
    XhciPci::new(cfg, mem, Arc::new(FakeIrqSink::new())).unwrap()
}

/// The ports with something plugged in, as the guest reads them.
fn plugged(xhci: &XhciPci) -> Vec<usize> {
    let portsc = |port: usize| xhci.bar_read(0, PORT_REGS_BASE + (port as u64 - 1) * PORT_REGS_STRIDE, 4);
    (1..=MAX_PORTS).filter(|&port| portsc(port) & u64::from(PORTSC_CCS) != 0).collect()
}

fn command(xhci: &XhciPci, command: u64) {
    xhci.bar_write(0, OP_USBCMD, 4, command);
}

#[test]
fn the_firmware_finds_the_keyboard_only_and_a_system_all_of_them() {
    let all = [PORT_HID_KEYBOARD, PORT_HID_TABLET, PORT_HID_MOUSE];
    let xhci = controller(true, true);
    for _ in 0..2 {
        command(&xhci, u64::from(USBCMD_HCRST));
        assert_eq!(plugged(&xhci), [PORT_HID_KEYBOARD]);
        command(&xhci, POLLED);
        assert_eq!(plugged(&xhci), [PORT_HID_KEYBOARD]);
        // Leaving the firmware halts the controller, and a system's driver resets it before it runs it.
        command(&xhci, 0);
        command(&xhci, u64::from(USBCMD_HCRST));
        command(&xhci, u64::from(USBCMD_INTE));
        assert_eq!(plugged(&xhci), [PORT_HID_KEYBOARD]);
        command(&xhci, WITH_INTERRUPT);
        assert_eq!(plugged(&xhci), all);
        // Nothing the system does with it later takes them away.
        for later in [0, POLLED, 0, u64::from(USBCMD_HCRST), WITH_INTERRUPT] {
            command(&xhci, later);
            assert_eq!(plugged(&xhci), all);
        }
        // A restart of the machine is back in the firmware.
        PciDevice::reset(&xhci);
    }
}

#[test]
fn a_controller_not_told_to_wait_has_them_from_the_start() {
    let xhci = controller(true, false);
    assert_eq!(plugged(&xhci), [PORT_HID_KEYBOARD, PORT_HID_TABLET, PORT_HID_MOUSE]);
    PciDevice::reset(&xhci);
    assert_eq!(plugged(&xhci), [PORT_HID_KEYBOARD, PORT_HID_TABLET, PORT_HID_MOUSE]);
}

#[test]
fn a_controller_without_a_relative_mouse_gets_the_tablet_alone() {
    let xhci = controller(false, true);
    command(&xhci, WITH_INTERRUPT);
    assert_eq!(plugged(&xhci), [PORT_HID_KEYBOARD, PORT_HID_TABLET]);
}

#[test]
fn a_system_that_enables_the_interrupt_late_is_told_of_each_port() {
    let mem = Arc::new(GuestMemory::new(0x100000).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let cfg = XhciConfig { relative_mouse: true, pointers_wait_for_system: true, ..Default::default() };
    let xhci = Arc::new(XhciPci::new(cfg, Arc::clone(&mem), irq.clone()).unwrap());
    let ports = |h: &mut Harness| h.drain_evts().iter().map(|e| (e.param >> 24) as usize).collect::<Vec<_>>();

    let mut h = Harness::on_with(xhci, mem, irq, POLLED);
    assert_eq!(ports(&mut h), [PORT_HID_KEYBOARD]);
    command(&h.xhci, WITH_INTERRUPT);
    assert_eq!(ports(&mut h), [PORT_HID_TABLET, PORT_HID_MOUSE]);
    command(&h.xhci, WITH_INTERRUPT);
    assert!(ports(&mut h).is_empty());
}
