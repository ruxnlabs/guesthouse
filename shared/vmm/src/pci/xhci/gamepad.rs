// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Virtual USB 2.0 HID Gamepad (`EP 0x81` Interrupt IN, 13-byte reports) hot-plugged on xHCI
//! ports `17..=20` when a host `GCController` connects.
//!
//! Uses standard USB HID 1.11 Usage Page `0x01` / Usage `0x05` (Game Pad) so Windows 11 ARM64
//! (`hidusb.sys` / DirectInput / Windows.Gaming.Input / SDL / Steam) and Linux (`usbhid` / `evdev`)
//! recognize controllers out of the box with no guest driver installation.

use std::collections::VecDeque;

use super::device::{
    ControlResult, DESC_CONFIG, DESC_DEVICE, DESC_ENDPOINT, DESC_HID, DESC_HID_REPORT, DESC_INTERFACE,
    DESC_STRING, REQ_GET_DESCRIPTOR, SetupPacket, TransferResult, UsbDevice, handle_common_standard_control,
    string_descriptor,
};
use super::regs::SPEED_HIGH;
use crate::traits::VmmGamepadState;

// HID class-specific requests.
const HID_GET_REPORT: u8 = 0x01;
const HID_GET_IDLE: u8 = 0x02;
const HID_GET_PROTOCOL: u8 = 0x03;
const HID_SET_REPORT: u8 = 0x09;
const HID_SET_IDLE: u8 = 0x0a;
const HID_SET_PROTOCOL: u8 = 0x0b;

const MAX_QUEUED_REPORTS: usize = 32;
pub(crate) const GAMEPAD_REPORT_LEN: usize = 13;

// XInput-order button bits shared between GameController capture and guest HID mapping.
pub(crate) const BTN_DPAD_UP: u16 = 0x0001;
pub(crate) const BTN_DPAD_DOWN: u16 = 0x0002;
pub(crate) const BTN_DPAD_LEFT: u16 = 0x0004;
pub(crate) const BTN_DPAD_RIGHT: u16 = 0x0008;
pub(crate) const BTN_MENU: u16 = 0x0010;
pub(crate) const BTN_OPTIONS: u16 = 0x0020;
pub(crate) const BTN_L3: u16 = 0x0040;
pub(crate) const BTN_R3: u16 = 0x0080;
pub(crate) const BTN_LB: u16 = 0x0100;
pub(crate) const BTN_RB: u16 = 0x0200;
pub(crate) const BTN_HOME: u16 = 0x0400;
pub(crate) const BTN_A: u16 = 0x1000;
pub(crate) const BTN_B: u16 = 0x2000;
pub(crate) const BTN_X: u16 = 0x4000;
pub(crate) const BTN_Y: u16 = 0x8000;

/// Standard USB HID 1.11 Game Pad report descriptor (13-byte input report):
/// - Bytes 0..2: 12 buttons (1 bit each) + 4 const padding bits
/// - Byte 2: 4-bit Hat Switch (0..7 = N..NW, 8 = centered) + 4 const padding bits
/// - Bytes 3..11: X, Y, Rx, Ry signed 16-bit axes (`-32767..=32767`, down/right positive)
/// - Bytes 11..13: Z (left trigger), Rz (right trigger) unsigned 8-bit (`0..=255`)
#[rustfmt::skip]
pub(crate) const GAMEPAD_REPORT_DESC: &[u8] = &[
    0x05, 0x01,       // Usage Page (Generic Desktop)
    0x09, 0x05,       // Usage (Game Pad)
    0xa1, 0x01,       // Collection (Application)
    0xa1, 0x00,       //   Collection (Physical)
    0x05, 0x09,       //     Usage Page (Button)
    0x19, 0x01,       //     Usage Minimum (Button 1)
    0x29, 0x0c,       //     Usage Maximum (Button 12)
    0x15, 0x00,       //     Logical Minimum (0)
    0x25, 0x01,       //     Logical Maximum (1)
    0x75, 0x01,       //     Report Size (1)
    0x95, 0x0c,       //     Report Count (12)
    0x81, 0x02,       //     Input (Data,Var,Abs)
    0x75, 0x04,       //     Report Size (4)
    0x95, 0x01,       //     Report Count (1)
    0x81, 0x01,       //     Input (Const)
    0x05, 0x01,       //     Usage Page (Generic Desktop)
    0x09, 0x39,       //     Usage (Hat Switch)
    0x15, 0x00,       //     Logical Minimum (0)
    0x25, 0x07,       //     Logical Maximum (7)
    0x35, 0x00,       //     Physical Minimum (0)
    0x46, 0x3b, 0x01, //     Physical Maximum (315)
    0x65, 0x14,       //     Unit (Degrees)
    0x75, 0x04,       //     Report Size (4)
    0x95, 0x01,       //     Report Count (1)
    0x81, 0x42,       //     Input (Data,Var,Abs,NullState)
    0x65, 0x00,       //     Unit (None)
    0x75, 0x04,       //     Report Size (4)
    0x95, 0x01,       //     Report Count (1)
    0x81, 0x01,       //     Input (Const)
    0x09, 0x30,       //     Usage (X)
    0x09, 0x31,       //     Usage (Y)
    0x09, 0x33,       //     Usage (Rx)
    0x09, 0x34,       //     Usage (Ry)
    0x16, 0x01, 0x80, //     Logical Minimum (-32767)
    0x26, 0xff, 0x7f, //     Logical Maximum (32767)
    0x35, 0x00,       //     Physical Minimum (0 - reset)
    0x45, 0x00,       //     Physical Maximum (0 - reset)
    0x75, 0x10,       //     Report Size (16)
    0x95, 0x04,       //     Report Count (4)
    0x81, 0x02,       //     Input (Data,Var,Abs)
    0x09, 0x32,       //     Usage (Z - Left Trigger)
    0x09, 0x35,       //     Usage (Rz - Right Trigger)
    0x15, 0x00,       //     Logical Minimum (0)
    0x26, 0xff, 0x00, //     Logical Maximum (255)
    0x75, 0x08,       //     Report Size (8)
    0x95, 0x02,       //     Report Count (2)
    0x81, 0x02,       //     Input (Data,Var,Abs)
    0xc0,             //   End Collection
    0xc0,             // End Collection
];

const PAD_STRINGS: [&[&str]; 4] = [
    &["Guesthouse", "USB HID Gamepad", "GH-PAD-1"],
    &["Guesthouse", "USB HID Gamepad 2", "GH-PAD-2"],
    &["Guesthouse", "USB HID Gamepad 3", "GH-PAD-3"],
    &["Guesthouse", "USB HID Gamepad 4", "GH-PAD-4"],
];

fn build_device_desc(pad: u8) -> Vec<u8> {
    let product_id = 0x0004u16 + u16::from(pad);
    vec![
        18,
        DESC_DEVICE,
        0x00,
        0x02, // bcdUSB 2.00
        0x00,
        0x00,
        0x00,
        64, // bMaxPacketSize0
        0x27,
        0x06, // idVendor 0x0627
        (product_id & 0xff) as u8,
        (product_id >> 8) as u8,
        0x01,
        0x00, // bcdDevice 0.01
        1,
        2,
        3,
        1, // bNumConfigurations
    ]
}

fn build_config_desc() -> Vec<u8> {
    let report_len = GAMEPAD_REPORT_DESC.len() as u16;
    vec![
        // Configuration (9)
        9,
        DESC_CONFIG,
        34,
        0,
        1,
        1,
        0,
        0xa0,
        50,
        // Interface (9): HID non-boot
        9,
        DESC_INTERFACE,
        0,
        0,
        1,
        0x03,
        0x00,
        0x00,
        0,
        // HID (9)
        9,
        DESC_HID,
        0x11,
        0x01,
        0,
        1,
        DESC_HID_REPORT,
        (report_len & 0xff) as u8,
        (report_len >> 8) as u8,
        // Endpoint IN 0x81 Interrupt (7): 16-byte packet, 1 ms polling at USB 2.0 High-Speed
        7,
        DESC_ENDPOINT,
        0x81,
        0x03,
        16,
        0,
        4,
    ]
}

/// Converts XInput D-pad bits (`0x0001..=0x0008`) into a 4-bit HID Hat Switch value (`0..=7`, `8` centered).
pub(crate) fn dpad_to_hat(buttons: u16) -> u8 {
    let up = (buttons & BTN_DPAD_UP) != 0;
    let down = (buttons & BTN_DPAD_DOWN) != 0;
    let left = (buttons & BTN_DPAD_LEFT) != 0;
    let right = (buttons & BTN_DPAD_RIGHT) != 0;
    match (up && !down, down && !up, left && !right, right && !left) {
        (true, false, false, false) => 0, // N
        (true, false, false, true) => 1,  // NE
        (false, false, false, true) => 2, // E
        (false, true, false, true) => 3,  // SE
        (false, true, false, false) => 4, // S
        (false, true, true, false) => 5,  // SW
        (false, false, true, false) => 6, // W
        (true, false, true, false) => 7,  // NW
        _ => 8,                           // Centered (null state)
    }
}

/// Maps XInput button bits into our 12-button HID bitmask (bits 0..11).
pub(crate) fn map_hid_buttons(buttons: u16) -> u16 {
    let mut out = 0u16;
    let pairs = [
        (BTN_A, 0),
        (BTN_B, 1),
        (BTN_X, 2),
        (BTN_Y, 3),
        (BTN_LB, 4),
        (BTN_RB, 5),
        (BTN_OPTIONS, 6),
        (BTN_MENU, 7),
        (BTN_L3, 8),
        (BTN_R3, 9),
        (BTN_HOME, 10),
    ];
    for (mask, bit) in pairs {
        if (buttons & mask) != 0 {
            out |= 1u16 << bit;
        }
    }
    out
}

/// Encodes [`VmmGamepadState`] into the 13-byte USB HID Gamepad wire report.
pub(crate) fn encode_report(state: &VmmGamepadState) -> [u8; GAMEPAD_REPORT_LEN] {
    let buttons = map_hid_buttons(state.buttons).to_le_bytes();
    let hat = dpad_to_hat(state.buttons);
    // Clamp -32768 to -32767 so logical range [-32767, 32767] and negation never overflow.
    let clamp_axis = |v: i16| v.max(-32767);
    let lx = clamp_axis(state.lx).to_le_bytes();
    // Standard HID Game Pad Y axes are down-positive; GameController/XInput sticks are up-positive.
    let ly = (-clamp_axis(state.ly)).to_le_bytes();
    let rx = clamp_axis(state.rx).to_le_bytes();
    let ry = (-clamp_axis(state.ry)).to_le_bytes();
    [buttons[0], buttons[1], hat, lx[0], lx[1], ly[0], ly[1], rx[0], rx[1], ry[0], ry[1], state.lt, state.rt]
}

fn neutral_report() -> [u8; GAMEPAD_REPORT_LEN] {
    encode_report(&VmmGamepadState::default())
}

/// USB 2.0 HID Gamepad (`EP 0x81` Interrupt IN, 13-byte reports).
pub(super) struct UsbHidGamepad {
    pad: u8,
    config_value: u8,
    idle: u8,
    protocol: u8,
    current: [u8; GAMEPAD_REPORT_LEN],
    reports: VecDeque<[u8; GAMEPAD_REPORT_LEN]>,
}

impl UsbHidGamepad {
    pub(super) fn new(pad: u8) -> Self {
        Self {
            pad,
            config_value: 0,
            idle: 0,
            protocol: 1,
            current: neutral_report(),
            reports: VecDeque::new(),
        }
    }

    /// Another pad comes in its place, or none.
    pub(super) fn unplug(&mut self) {
        *self = Self::new(self.pad);
    }

    pub(super) fn is_configured(&self) -> bool {
        self.config_value != 0
    }

    /// Updates gamepad state and enqueues a HID report when changed.
    /// Analog-only updates coalesce into the latest queued report when buttons/hat are unchanged
    /// so stick latency never builds up; discrete button/D-pad edges are never coalesced away.
    pub(super) fn update(&mut self, state: &VmmGamepadState) -> bool {
        let next = encode_report(state);
        if next == self.current {
            return false;
        }
        let buttons_or_hat_changed = next[0..3] != self.current[0..3];
        self.current = next;
        if !buttons_or_hat_changed
            && let Some(back) = self.reports.back_mut()
            && back[0..3] == next[0..3]
        {
            *back = next;
            return true;
        }
        if self.reports.len() >= MAX_QUEUED_REPORTS {
            self.reports.pop_front();
        }
        self.reports.push_back(next);
        true
    }
}

impl UsbDevice for UsbHidGamepad {
    fn speed(&self) -> u32 {
        SPEED_HIGH
    }

    /// What the player holds outlasts it, and the guest hears of that once it listens again.
    fn reset(&mut self) {
        self.config_value = 0;
        self.idle = 0;
        self.protocol = 1;
        self.reports.clear();
        if self.current != neutral_report() {
            self.reports.push_back(self.current);
        }
    }

    fn handle_control(&mut self, setup: SetupPacket, _data_out: &[u8]) -> ControlResult {
        if let Some(res) = handle_common_standard_control(setup, &mut self.config_value) {
            return res;
        }
        match (setup.bm_request_type & 0x60, setup.b_request) {
            (0x00, REQ_GET_DESCRIPTOR) => match setup.desc_type() {
                DESC_DEVICE => ControlResult::DataIn(build_device_desc(self.pad)),
                DESC_CONFIG => ControlResult::DataIn(build_config_desc()),
                DESC_STRING => {
                    let strings = PAD_STRINGS.get(usize::from(self.pad)).copied().unwrap_or(PAD_STRINGS[0]);
                    string_descriptor(setup.desc_index(), strings)
                        .map_or(ControlResult::Stall, ControlResult::DataIn)
                }
                DESC_HID_REPORT => ControlResult::DataIn(GAMEPAD_REPORT_DESC.to_vec()),
                _ => ControlResult::Stall,
            },
            (0x20, HID_GET_REPORT) => ControlResult::DataIn(self.current.to_vec()),
            (0x20, HID_GET_IDLE) => ControlResult::DataIn(vec![self.idle]),
            (0x20, HID_GET_PROTOCOL) => ControlResult::DataIn(vec![self.protocol]),
            (0x20, HID_SET_REPORT) => ControlResult::Ack,
            (0x20, HID_SET_IDLE) => {
                self.idle = (setup.w_value >> 8) as u8;
                ControlResult::Ack
            }
            (0x20, HID_SET_PROTOCOL) => {
                self.protocol = (setup.w_value & 0xff) as u8;
                ControlResult::Ack
            }
            _ => ControlResult::Stall,
        }
    }

    fn handle_transfer(&mut self, ep_addr: u8, _data_out: &[u8], _max_in_len: usize) -> TransferResult {
        if ep_addr != 0x81 {
            return TransferResult::Stall;
        }
        match self.reports.pop_front() {
            Some(r) => TransferResult::Complete(r.to_vec()),
            None => TransferResult::Nak,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sums the total Input bit length declared by a HID report descriptor.
    fn input_bit_length(desc: &[u8]) -> usize {
        let mut rest = desc;
        let mut report_size = 0usize;
        let mut report_count = 0usize;
        let mut total_bits = 0usize;
        while let [prefix, after @ ..] = rest {
            let size = [0, 1, 2, 4][usize::from(prefix & 3)];
            let (data, next) = after.split_at(size);
            let value = data.iter().rev().fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
            match prefix & !3 {
                0x74 => report_size = value,                      // Report Size
                0x94 => report_count = value,                     // Report Count
                0x80 => total_bits += report_size * report_count, // Input
                _ => {}
            }
            rest = next;
        }
        total_bits
    }

    #[test]
    fn report_descriptor_bit_length_matches_wire_report_size() {
        assert_eq!(input_bit_length(GAMEPAD_REPORT_DESC), GAMEPAD_REPORT_LEN * 8);
    }

    #[test]
    fn what_a_player_holds_outlasts_a_reset_of_the_port_but_not_the_pad() {
        let held =
            VmmGamepadState { connected: true, buttons: BTN_A, lx: 12_000, rt: 255, ..Default::default() };
        let mut pad = UsbHidGamepad::new(0);
        assert!(pad.update(&held));
        pad.reset();
        let TransferResult::Complete(report) = pad.handle_transfer(0x81, &[], 64) else {
            panic!("the guest has to hear of the held button")
        };
        assert_eq!(report, encode_report(&held));
        pad.unplug();
        assert!(matches!(pad.handle_transfer(0x81, &[], 64), TransferResult::Nak));
        assert_eq!(pad.current, neutral_report());
    }

    #[test]
    fn dpad_hat_and_buttons_and_axes_encode_cleanly() {
        assert_eq!(dpad_to_hat(0), 8);
        assert_eq!(dpad_to_hat(BTN_DPAD_UP), 0);
        assert_eq!(dpad_to_hat(BTN_DPAD_UP | BTN_DPAD_RIGHT), 1);
        assert_eq!(dpad_to_hat(BTN_DPAD_RIGHT), 2);
        assert_eq!(dpad_to_hat(BTN_DPAD_DOWN | BTN_DPAD_RIGHT), 3);
        assert_eq!(dpad_to_hat(BTN_DPAD_DOWN), 4);
        assert_eq!(dpad_to_hat(BTN_DPAD_DOWN | BTN_DPAD_LEFT), 5);
        assert_eq!(dpad_to_hat(BTN_DPAD_LEFT), 6);
        assert_eq!(dpad_to_hat(BTN_DPAD_UP | BTN_DPAD_LEFT), 7);
        assert_eq!(dpad_to_hat(BTN_DPAD_UP | BTN_DPAD_DOWN), 8);

        let st = VmmGamepadState {
            pad: 0,
            connected: true,
            buttons: BTN_A | BTN_Y | BTN_RB | BTN_MENU | BTN_DPAD_UP | BTN_DPAD_RIGHT,
            lt: 128,
            rt: 255,
            lx: 16384,
            ly: 32767,
            rx: -32768,
            ry: -10000,
        };
        let r = encode_report(&st);
        let btns = u16::from_le_bytes([r[0], r[1]]);
        assert_eq!(btns, (1 << 0) | (1 << 3) | (1 << 5) | (1 << 7));
        assert_eq!(r[2], 1); // NE
        assert_eq!(i16::from_le_bytes([r[3], r[4]]), 16384);
        assert_eq!(i16::from_le_bytes([r[5], r[6]]), -32767); // Y inverted for HID
        assert_eq!(i16::from_le_bytes([r[7], r[8]]), -32767); // -32768 clamped
        assert_eq!(i16::from_le_bytes([r[9], r[10]]), 10000); // Y inverted
        assert_eq!((r[11], r[12]), (128, 255));
    }

    #[test]
    fn analog_updates_coalesce_while_button_edges_stay_distinct() {
        let mut gp = UsbHidGamepad::new(0);
        // Two analog-only updates coalesce into one unread report.
        assert!(gp.update(&VmmGamepadState { lx: 500, ..Default::default() }));
        assert!(gp.update(&VmmGamepadState { lx: 1500, ..Default::default() }));
        let TransferResult::Complete(r1) = gp.handle_transfer(0x81, &[], 16) else {
            panic!("expected coalesced report");
        };
        assert_eq!(i16::from_le_bytes([r1[3], r1[4]]), 1500);
        assert!(matches!(gp.handle_transfer(0x81, &[], 16), TransferResult::Nak));

        // Rapid button press + release stay two distinct reports.
        assert!(gp.update(&VmmGamepadState { buttons: BTN_A, lx: 1500, ..Default::default() }));
        assert!(gp.update(&VmmGamepadState { buttons: 0, lx: 1500, ..Default::default() }));
        let TransferResult::Complete(down) = gp.handle_transfer(0x81, &[], 16) else {
            panic!("expected press");
        };
        let TransferResult::Complete(up) = gp.handle_transfer(0x81, &[], 16) else {
            panic!("expected release");
        };
        assert_eq!(u16::from_le_bytes([down[0], down[1]]), 1);
        assert_eq!(u16::from_le_bytes([up[0], up[1]]), 0);
    }

    #[test]
    fn xhci_hotplugs_delivers_report_and_unplugs_virtual_gamepad() {
        use super::super::regs::*;
        use super::super::{XhciConfig, XhciPci};
        use crate::gic::FakeIrqSink;
        use crate::mem::GuestMemory;
        use crate::pci::bus::PciDevice;
        use std::sync::Arc;

        let mem = Arc::new(GuestMemory::new(0x100000).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let cfg = XhciConfig { relative_mouse: true, gamepad: true, ..Default::default() };
        let xhci = XhciPci::new(cfg, mem, irq).unwrap();

        // Port count exposes all 20 ports (including 17..=20) and XECP USB 2.0 covers them.
        assert_eq!((xhci.bar_read(0, CAP_HCSPARAMS1, 4) >> 24) & 0xff, MAX_PORTS as u64);
        let pad0_port_off = PORT_REGS_BASE + ((PORT_HID_GAMEPAD_FIRST - 1) as u64) * PORT_REGS_STRIDE;
        assert_eq!(xhci.bar_read(0, pad0_port_off, 4) as u32 & PORTSC_CCS, 0);

        // Connecting pad 0 hot-plugs port 17 at High-Speed.
        xhci.update_gamepad(VmmGamepadState {
            pad: 0,
            connected: true,
            buttons: BTN_A,
            rt: 255,
            lx: 12000,
            ..Default::default()
        })
        .unwrap();
        let psc = xhci.bar_read(0, pad0_port_off, 4) as u32;
        assert_ne!(psc & PORTSC_CCS, 0);
        assert_ne!(psc & PORTSC_CSC, 0);

        // Invalid slot is rejected.
        assert!(
            xhci.update_gamepad(VmmGamepadState { pad: 4, connected: true, ..Default::default() }).is_err()
        );

        // Disconnecting pad 0 cleanly unplugs port 17.
        xhci.update_gamepad(VmmGamepadState { pad: 0, connected: false, ..Default::default() }).unwrap();
        let psc_off = xhci.bar_read(0, pad0_port_off, 4) as u32;
        assert_eq!(psc_off & PORTSC_CCS, 0);
        assert_ne!(psc_off & PORTSC_CSC, 0);
    }
}
