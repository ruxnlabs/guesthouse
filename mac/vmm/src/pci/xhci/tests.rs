// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.0
//! Unit tests for `XhciPci`: port status, command ring, descriptors, USB 3.0 BOT CD-ROM
//! (`INQUIRY`, `READ_CAPACITY(10)`, multi-TRB `READ(10)`, live eject/swap), and USB HID
//! Keyboard + Tablet parked Interrupt IN completion.

use std::io::Write;
use std::sync::Arc;

use super::regs::*;
use super::trb::Trb;
use super::{XhciConfig, XhciPci};
use crate::gic::FakeIrqSink;
use crate::layout::RAM_BASE;
use crate::mem::GuestMemory;
use crate::pci::bus::{PciBdf, PciDevice};
use crate::traits::VmmInputEvent;

const CMD_RING: u64 = RAM_BASE + 0x10000;
const DCBAA: u64 = RAM_BASE + 0x11000;
const ERST: u64 = RAM_BASE + 0x12000;
const EVT_RING: u64 = RAM_BASE + 0x13000;
const DEV_CTX_1: u64 = RAM_BASE + 0x14000;
const IN_CTX_1: u64 = RAM_BASE + 0x15000;
const EP0_RING: u64 = RAM_BASE + 0x16000;
const EP1_IN_RING: u64 = RAM_BASE + 0x17000;
const EP2_OUT_RING: u64 = RAM_BASE + 0x18000;
const DATA_BUF: u64 = RAM_BASE + 0x20000;
const DATA_BUF2: u64 = RAM_BASE + 0x21000;

struct Harness {
    xhci: XhciPci,
    mem: Arc<GuestMemory>,
    irq: Arc<FakeIrqSink>,
    cmd_off: u64,
    evt_off: u64,
}

impl Harness {
    fn new(iso_bytes: Option<&[u8]>) -> (Self, Option<tempfile::NamedTempFile>) {
        let mem = Arc::new(GuestMemory::new(0x100000).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let tmp = iso_bytes.map(|bytes| {
            let mut f = tempfile::NamedTempFile::new().unwrap();
            f.write_all(bytes).unwrap();
            f.flush().unwrap();
            f
        });
        let cfg = XhciConfig {
            bdf: PciBdf::new(0, 6, 0),
            intx_intid: 35,
            cdrom: tmp.as_ref().map(|f| f.path().to_path_buf()),
            answer_disc: None,
        };
        let xhci = XhciPci::new(cfg, Arc::clone(&mem), irq.clone()).unwrap();

        // Program ERST (1 segment, 64 TRBs).
        let mut erst_ent = [0u8; 16];
        erst_ent[0..8].copy_from_slice(&EVT_RING.to_le_bytes());
        erst_ent[8..12].copy_from_slice(&64u32.to_le_bytes());
        mem.write_bytes(ERST, &erst_ent).unwrap();

        xhci.bar_write(0, OP_DCBAAP_LO, 8, DCBAA);
        xhci.bar_write(0, OP_CRCR_LO, 8, CMD_RING | CRCR_RCS);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTSZ, 4, 1);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, ERST);
        xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IE));
        xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_RS | USBCMD_INTE));

        (Self { xhci, mem, irq, cmd_off: 0, evt_off: 0 }, tmp)
    }

    fn push_cmd(&mut self, trb: Trb) {
        let mut t = trb;
        t.control |= 1; // cycle=1
        assert!(t.write(&self.mem, CMD_RING + self.cmd_off));
        self.cmd_off += 16;
        self.xhci.bar_write(0, DBOFF, 4, 0);
    }

    fn next_evt(&mut self) -> Option<Trb> {
        let t = Trb::read(&self.mem, EVT_RING + self.evt_off)?;
        if !t.cycle() {
            return None;
        }
        self.evt_off += 16;
        Some(t)
    }

    fn drain_evts(&mut self) -> Vec<Trb> {
        let mut out = Vec::new();
        while let Some(e) = self.next_evt() {
            out.push(e);
        }
        out
    }

    fn setup_slot(&mut self, port_id: u8) -> u8 {
        self.drain_evts();
        // Reset port.
        let port_off = PORT_REGS_BASE + u64::from(port_id - 1) * PORT_REGS_STRIDE;
        self.xhci.bar_write(0, port_off, 4, u64::from(PORTSC_PP | PORTSC_PR));
        let psc = self.xhci.bar_read(0, port_off, 4) as u32;
        assert_ne!(psc & PORTSC_PED, 0);
        assert_ne!(psc & PORTSC_PRC, 0);
        self.drain_evts();

        // EnableSlot.
        self.push_cmd(Trb { control: TRB_ENABLE_SLOT << 10, ..Default::default() });
        let ev = self.next_evt().expect("enable slot evt");
        assert_eq!(ev.trb_type(), TRB_CMD_COMPLETION);
        assert_eq!((ev.status >> 24) & 0xff, CC_SUCCESS);
        let slot_id = ev.slot_id();
        assert_eq!(slot_id, 1);

        // Point DCBAA[1] to DEV_CTX_1.
        self.mem.write_bytes(DCBAA + u64::from(slot_id) * 8, &DEV_CTX_1.to_le_bytes()).unwrap();
        // Fill Input Context: slot dw1 = port_id << 16, ep0 = EP0_RING | cycle=1.
        self.mem.write_bytes(IN_CTX_1, &[0u8; 0x400]).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x04, &0x03u32.to_le_bytes()).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x24, &(u32::from(port_id) << 16).to_le_bytes()).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x44, &(512u32 << 16).to_le_bytes()).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x48, &(EP0_RING | 1).to_le_bytes()).unwrap();

        self.push_cmd(Trb {
            param: IN_CTX_1,
            control: (TRB_ADDRESS_DEVICE << 10) | (u32::from(slot_id) << 24),
            ..Default::default()
        });
        let ev2 = self.next_evt().expect("address device evt");
        assert_eq!((ev2.status >> 24) & 0xff, CC_SUCCESS);
        slot_id
    }

    fn configure_eps(&mut self, slot_id: u8, add_flags: u32, ep1_in: bool, ep2_out: bool) {
        self.mem.write_bytes(IN_CTX_1, &[0u8; 0x400]).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x04, &add_flags.to_le_bytes()).unwrap();
        if ep1_in {
            // DCI 3 -> Input Context index 4 -> offset 0x80.
            self.mem.write_bytes(IN_CTX_1 + 0x84, &(1024u32 << 16).to_le_bytes()).unwrap();
            self.mem.write_bytes(IN_CTX_1 + 0x88, &(EP1_IN_RING | 1).to_le_bytes()).unwrap();
        }
        if ep2_out {
            // DCI 4 -> Input Context index 5 -> offset 0xA0.
            self.mem.write_bytes(IN_CTX_1 + 0xa4, &(1024u32 << 16).to_le_bytes()).unwrap();
            self.mem.write_bytes(IN_CTX_1 + 0xa8, &(EP2_OUT_RING | 1).to_le_bytes()).unwrap();
        }
        self.push_cmd(Trb {
            param: IN_CTX_1,
            control: (TRB_CONFIGURE_ENDPOINT << 10) | (u32::from(slot_id) << 24),
            ..Default::default()
        });
        let ev = self.next_evt().expect("configure ep evt");
        assert_eq!((ev.status >> 24) & 0xff, CC_SUCCESS);
    }

    fn send_ep0_in(&mut self, slot_id: u8, setup: [u8; 8], len: u32) -> Vec<u8> {
        let setup_trb = Trb {
            param: u64::from_le_bytes(setup),
            status: 8,
            control: (TRB_SETUP_STAGE << 10) | (1 << 6) | 1,
        };
        let data_trb = Trb { param: DATA_BUF, status: len, control: (TRB_DATA_STAGE << 10) | (1 << 16) | 1 };
        let status_trb = Trb { control: (TRB_STATUS_STAGE << 10) | (1 << 5) | 1, ..Default::default() };
        setup_trb.write(&self.mem, EP0_RING);
        if len > 0 {
            self.mem.write_bytes(DATA_BUF, &vec![0u8; len as usize]).unwrap();
            data_trb.write(&self.mem, EP0_RING + 16);
            status_trb.write(&self.mem, EP0_RING + 32);
        } else {
            let status_in =
                Trb { control: (TRB_STATUS_STAGE << 10) | (1 << 16) | (1 << 5) | 1, ..Default::default() };
            status_in.write(&self.mem, EP0_RING + 16);
        }
        // Reset EP0 dequeue for simplicity.
        self.push_cmd(Trb {
            param: EP0_RING | 1,
            control: (TRB_SET_TR_DEQUEUE << 10) | (1 << 16) | (u32::from(slot_id) << 24),
            ..Default::default()
        });
        self.drain_evts();
        self.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 1);
        let ev = self.next_evt().expect("ep0 status evt");
        assert_eq!((ev.status >> 24) & 0xff, CC_SUCCESS);
        let mut out = vec![0u8; len as usize];
        self.mem.read_bytes(DATA_BUF, &mut out).unwrap();
        out
    }
}

#[test]
fn enumerates_ports_and_reads_usb_cdrom_via_bot() {
    let mut iso = vec![0u8; 4096];
    iso[0..16].copy_from_slice(b"HELLO_UEFI_BOOT!");
    iso[2048..2064].copy_from_slice(b"SECTOR_ONE_MAGIC");
    let (mut h, _tmp) = Harness::new(Some(&iso));

    // Port connect events fired on RS 0->1 for Keyboard (1), Tablet (2), CD-ROM (5).
    let boot_evts = h.drain_evts();
    let ports: Vec<u8> = boot_evts.iter().map(|e| ((e.param >> 24) & 0xff) as u8).collect();
    assert_eq!(ports, vec![1, 2, 5]);
    assert!(!h.irq.take_events().is_empty());

    let slot_id = h.setup_slot(5);
    let dev_desc = h.send_ep0_in(slot_id, [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00], 18);
    assert_eq!(dev_desc[0], 18);
    assert_eq!(dev_desc[1], 0x01);
    assert_eq!(dev_desc[3], 0x03); // USB 3.00

    h.configure_eps(slot_id, (1 << 3) | (1 << 4), true, true);

    // Send CBW for READ(10) LBA 0, 2 blocks (4096 bytes) on EP2 OUT.
    let mut cbw = [0u8; 31];
    cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
    cbw[4..8].copy_from_slice(&0xdead_beefu32.to_le_bytes());
    cbw[8..12].copy_from_slice(&4096u32.to_le_bytes());
    cbw[12] = 0x80; // IN
    cbw[14] = 10;
    cbw[15] = 0x28; // READ(10)
    cbw[23] = 2; // 2 blocks
    h.mem.write_bytes(DATA_BUF, &cbw).unwrap();
    Trb { param: DATA_BUF, status: 31, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
        .write(&h.mem, EP2_OUT_RING);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 4);
    let out_ev = h.next_evt().expect("cbw out evt");
    assert_eq!((out_ev.status >> 24) & 0xff, CC_SUCCESS);

    // Chain two 2048-byte Normal TRBs for the IN data phase.
    h.mem.write_bytes(DATA_BUF, &[0u8; 2048]).unwrap();
    h.mem.write_bytes(DATA_BUF2, &[0u8; 2048]).unwrap();
    Trb {
        param: DATA_BUF,
        status: 2048,
        control: (TRB_NORMAL << 10) | (1 << 4) | 1, // chain=1
    }
    .write(&h.mem, EP1_IN_RING);
    Trb {
        param: DATA_BUF2,
        status: 2048,
        control: (TRB_NORMAL << 10) | (1 << 5) | 1, // ioc=1
    }
    .write(&h.mem, EP1_IN_RING + 16);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    let in_ev = h.next_evt().expect("data in evt");
    assert_eq!((in_ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut s0 = [0u8; 16];
    let mut s1 = [0u8; 16];
    h.mem.read_bytes(DATA_BUF, &mut s0).unwrap();
    h.mem.read_bytes(DATA_BUF2, &mut s1).unwrap();
    assert_eq!(&s0, b"HELLO_UEFI_BOOT!");
    assert_eq!(&s1, b"SECTOR_ONE_MAGIC");
    assert_eq!(h.xhci.cd_rd_bytes(), 4096);

    // Read 13-byte CSW.
    Trb { param: DATA_BUF, status: 13, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
        .write(&h.mem, EP1_IN_RING + 32);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    let csw_ev = h.next_evt().expect("csw evt");
    assert_eq!((csw_ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut csw = [0u8; 13];
    h.mem.read_bytes(DATA_BUF, &mut csw).unwrap();
    assert_eq!(&csw[0..4], &0x5342_5355u32.to_le_bytes());
    assert_eq!(&csw[4..8], &0xdead_beefu32.to_le_bytes());
    assert_eq!(csw[12], 0); // GOOD

    // Live eject works when tray is unlocked.
    assert!(h.xhci.eject_disc(false).is_ok());
}

#[test]
fn hid_keyboard_and_tablet_park_and_complete_on_input() {
    let (mut h, _tmp) = Harness::new(None);
    let slot_id = h.setup_slot(2); // Tablet
    h.configure_eps(slot_id, 1 << 3, true, false);
    // SET_CONFIGURATION = 1.
    let setup = [0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00];
    let _ = h.send_ep0_in(slot_id, setup, 0);
    assert!(h.xhci.has_tablet_ready());

    // Post Interrupt IN TD before any input exists -> stays parked.
    h.mem.write_bytes(DATA_BUF, &[0u8; 6]).unwrap();
    Trb { param: DATA_BUF, status: 6, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }.write(&h.mem, EP1_IN_RING);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    assert!(h.next_evt().is_none());

    // Inject pointer move + left button click -> wakes parked TD and writes 6-byte report.
    assert!(h.xhci.inject_input(&[
        VmmInputEvent::Abs { axis: 0, value: 1234 },
        VmmInputEvent::Abs { axis: 1, value: 5678 },
        VmmInputEvent::Button { code: 0x110, down: true },
        VmmInputEvent::Sync,
    ]));
    let ev = h.next_evt().expect("tablet report evt");
    assert_eq!((ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut rep = [0u8; 6];
    h.mem.read_bytes(DATA_BUF, &mut rep).unwrap();
    assert_eq!(rep[0], 1); // left button
    assert_eq!(u16::from_le_bytes([rep[1], rep[2]]), 1234);
    assert_eq!(u16::from_le_bytes([rep[3], rep[4]]), 5678);
    assert_eq!(rep[5], 0);
}

#[test]
fn control_in_with_ioc_on_setup_data_status_emits_three_events_in_order() {
    let (mut h, _tmp) = Harness::new(None);
    let slot_id = h.setup_slot(1); // Keyboard

    // EDK2 XhcCreateTransferTrb sets IOC=1 on Setup, Data, and Status TRBs.
    let setup = [0x80u8, 0x06, 0x00, 0x01, 0x00, 0x00, 8, 0x00];
    let setup_trb = Trb {
        param: u64::from_le_bytes(setup),
        status: 8,
        control: (TRB_SETUP_STAGE << 10) | (3 << 16) | (1 << 6) | (1 << 5) | 1,
    };
    let data_trb = Trb {
        param: DATA_BUF,
        status: 8,
        control: (TRB_DATA_STAGE << 10) | (1 << 16) | (1 << 5) | (1 << 2) | 1,
    };
    let status_trb = Trb { control: (TRB_STATUS_STAGE << 10) | (1 << 5) | 1, ..Default::default() };
    h.mem.write_bytes(DATA_BUF, &[0u8; 8]).unwrap();
    setup_trb.write(&h.mem, EP0_RING);
    data_trb.write(&h.mem, EP0_RING + 16);
    status_trb.write(&h.mem, EP0_RING + 32);

    h.push_cmd(Trb {
        param: EP0_RING | 1,
        control: (TRB_SET_TR_DEQUEUE << 10) | (1 << 16) | (u32::from(slot_id) << 24),
        ..Default::default()
    });
    h.drain_evts();

    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 1);

    let ev0 = h.next_evt().expect("setup stage evt");
    let ev1 = h.next_evt().expect("data stage evt");
    let ev2 = h.next_evt().expect("status stage evt");
    assert!(h.next_evt().is_none());

    assert_eq!((ev0.param, (ev0.status >> 24) & 0xff), (EP0_RING, CC_SUCCESS));
    assert_eq!((ev1.param, (ev1.status >> 24) & 0xff), (EP0_RING + 16, CC_SUCCESS));
    assert_eq!((ev2.param, (ev2.status >> 24) & 0xff), (EP0_RING + 32, CC_SUCCESS));
    let mut desc = [0u8; 8];
    h.mem.read_bytes(DATA_BUF, &mut desc).unwrap();
    assert_eq!(desc[0], 18);
    assert_eq!(desc[1], 0x01);
}

#[test]
fn control_in_with_winpe_data_and_status_event_data_trbs() {
    let (mut h, _tmp) = Harness::new(None);
    let slot_id = h.setup_slot(1); // Keyboard

    let data_ed_param: u64 = 0xffff_a68e_d424_d790;
    let status_ed_param: u64 = 0xffff_a68e_d424_d800;
    let setup = [0x80u8, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00];

    let setup_trb = Trb {
        param: u64::from_le_bytes(setup),
        status: 8,
        control: (TRB_SETUP_STAGE << 10) | (3 << 16) | (1 << 6) | 1,
    };
    let data_trb = Trb {
        param: DATA_BUF,
        status: 18,
        control: (TRB_DATA_STAGE << 10) | (1 << 16) | (1 << 4) | 1, // CH=1, IOC=0
    };
    let data_ed = Trb {
        param: data_ed_param,
        status: 0,
        control: (TRB_EVENT_DATA << 10) | (1 << 5) | 1, // CH=0, IOC=1
    };
    let status_trb = Trb {
        control: (TRB_STATUS_STAGE << 10) | (1 << 4) | 1, // CH=1, IOC=0
        ..Default::default()
    };
    let status_ed = Trb {
        param: status_ed_param,
        status: 0,
        control: (TRB_EVENT_DATA << 10) | (1 << 5) | 1, // CH=0, IOC=1
    };

    h.mem.write_bytes(DATA_BUF, &[0u8; 18]).unwrap();
    setup_trb.write(&h.mem, EP0_RING);
    data_trb.write(&h.mem, EP0_RING + 16);
    data_ed.write(&h.mem, EP0_RING + 32);
    status_trb.write(&h.mem, EP0_RING + 48);
    status_ed.write(&h.mem, EP0_RING + 64);

    h.push_cmd(Trb {
        param: EP0_RING | 1,
        control: (TRB_SET_TR_DEQUEUE << 10) | (1 << 16) | (u32::from(slot_id) << 24),
        ..Default::default()
    });
    h.drain_evts();

    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 1);

    let ev0 = h.next_evt().expect("data event data evt");
    let ev1 = h.next_evt().expect("status event data evt");
    assert!(h.next_evt().is_none());

    assert_eq!(ev0.param, data_ed_param);
    assert_eq!((ev0.status >> 24) & 0xff, CC_SUCCESS);
    assert_eq!(ev0.status & 0x00ff_ffff, 18); // ED=1 -> bytes transferred
    assert_ne!(ev0.control & (1 << 2), 0); // ED=1

    assert_eq!(ev1.param, status_ed_param);
    assert_eq!((ev1.status >> 24) & 0xff, CC_SUCCESS);
    assert_eq!(ev1.status & 0x00ff_ffff, 0);
    assert_ne!(ev1.control & (1 << 2), 0); // ED=1
}

#[test]
fn bot_failed_data_in_emits_zlp_before_csw() {
    let iso = vec![0u8; 4096];
    let (mut h, _tmp) = Harness::new(Some(&iso));
    let slot_id = h.setup_slot(5);
    h.configure_eps(slot_id, (1 << 3) | (1 << 4), true, true);

    // Unsupported DVD CSS REPORT KEY (0xA4) with data_len=8, DIR=IN.
    let mut cbw = [0u8; 31];
    cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
    cbw[4..8].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    cbw[8..12].copy_from_slice(&8u32.to_le_bytes());
    cbw[12] = 0x80; // IN
    cbw[14] = 12;
    cbw[15] = 0xa4; // REPORT KEY
    cbw[24] = 8;
    h.mem.write_bytes(DATA_BUF, &cbw).unwrap();
    Trb { param: DATA_BUF, status: 31, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
        .write(&h.mem, EP2_OUT_RING);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 4);
    let _ = h.next_evt().expect("cbw evt");

    // Bulk IN Data Phase (8B) -> must complete as 0-byte short packet (NOT consume CSW).
    Trb { param: DATA_BUF, status: 8, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }.write(&h.mem, EP1_IN_RING);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    let data_ev = h.next_evt().expect("zlp data evt");
    assert_eq!((data_ev.status >> 24) & 0xff, CC_SHORT_PACKET);
    assert_eq!(data_ev.status & 0x00ff_ffff, 8); // residual = 8 bytes (0 transferred)

    // Next Bulk IN (13B) -> returns intact CSW with status=1 (FAILED), residue=8.
    h.mem.write_bytes(DATA_BUF, &[0u8; 13]).unwrap();
    Trb { param: DATA_BUF, status: 13, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
        .write(&h.mem, EP1_IN_RING + 16);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    let csw_ev = h.next_evt().expect("csw evt");
    assert_eq!((csw_ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut csw = [0u8; 13];
    h.mem.read_bytes(DATA_BUF, &mut csw).unwrap();
    assert_eq!(&csw[0..4], &0x5342_5355u32.to_le_bytes());
    assert_eq!(&csw[4..8], &0x1234_5678u32.to_le_bytes());
    assert_eq!(u32::from_le_bytes([csw[8], csw[9], csw[10], csw[11]]), 8);
    assert_eq!(csw[12], 1); // Command Failed
}

#[test]
fn uvc_camera_hotplugs_negotiates_probe_and_streams_yuy2_bulk_frame() {
    use super::camera::{CAMERA_FRAME_BYTES, CameraSocketServer};
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    let mem = Arc::new(GuestMemory::new(0x400000).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let xhci = Arc::new(
        XhciPci::new(
            XhciConfig { bdf: PciBdf::new(0, 6, 0), intx_intid: 35, cdrom: None, answer_disc: None },
            Arc::clone(&mem),
            irq.clone(),
        )
        .unwrap(),
    );

    // Program ERST (1 segment, 64 TRBs).
    let mut erst_ent = [0u8; 16];
    erst_ent[0..8].copy_from_slice(&EVT_RING.to_le_bytes());
    erst_ent[8..12].copy_from_slice(&64u32.to_le_bytes());
    mem.write_bytes(ERST, &erst_ent).unwrap();
    xhci.bar_write(0, OP_DCBAAP_LO, 8, DCBAA);
    xhci.bar_write(0, OP_CRCR_LO, 8, CMD_RING | CRCR_RCS);
    xhci.bar_write(0, RT_IR0_BASE + IR_ERSTSZ, 4, 1);
    xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, ERST);
    xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IE));
    xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_RS | USBCMD_INTE));

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("camera.sock");
    let mut srv = CameraSocketServer::start(sock.clone(), Arc::clone(&xhci)).unwrap();

    // Initially Port 3 (camera) is disconnected.
    let p3_off = PORT_REGS_BASE + u64::from(PORT_CAMERA as u32 - 1) * PORT_REGS_STRIDE;
    assert_eq!(xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS, 0);

    // Connecting a viewer hot-plugs Port 3.
    let mut client = UnixStream::connect(&sock).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while (xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_ne!(xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS, 0);

    // Direct unit check on UVC control descriptors, probe/commit, and bulk frame framing.
    {
        use super::device::{ControlResult, SetupPacket, TransferResult, UsbDevice};
        let mut cam = super::camera::UsbUvcCamera::new();
        let dev_res = cam.handle_control(SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x01, 0, 0, 18, 0]), &[]);
        assert!(
            matches!(dev_res, ControlResult::DataIn(ref b) if b.len() == 18 && b[8] == 0xf4 && b[9] == 0x46)
        );
        let cfg_res =
            cam.handle_control(SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x02, 0, 0, 0xff, 0]), &[]);
        assert!(matches!(cfg_res, ControlResult::DataIn(ref b) if b.len() == 159));
        let probe =
            cam.handle_control(SetupPacket::from_bytes([0xa1, 0x81, 0x00, 0x01, 0x01, 0x00, 26, 0]), &[]);
        let probe_bytes = match probe {
            ControlResult::DataIn(b) => b,
            other => panic!("unexpected probe reply: {other:?}"),
        };
        assert_eq!(probe_bytes.len(), 26);
        assert_eq!(u32::from_le_bytes(probe_bytes[18..22].try_into().unwrap()), CAMERA_FRAME_BYTES as u32);
        assert_eq!(
            cam.handle_control(
                SetupPacket::from_bytes([0x21, 0x01, 0x00, 0x02, 0x01, 0x00, 26, 0]),
                &probe_bytes
            ),
            ControlResult::Ack
        );
        assert_eq!(cam.handle_transfer(0x81, &[], 512), TransferResult::Nak);

        let mut frame = vec![0x5au8; CAMERA_FRAME_BYTES];
        frame[0] = 0x11;
        frame[CAMERA_FRAME_BYTES - 1] = 0x99;
        cam.push_frame(frame);
        let mut collected = Vec::with_capacity(CAMERA_FRAME_BYTES);
        let mut saw_eof = false;
        while !saw_eof {
            match cam.handle_transfer(0x81, &[], 4096) {
                TransferResult::Complete(chunk) => {
                    assert_eq!(chunk[0], 2);
                    saw_eof = (chunk[1] & 0x02) != 0;
                    collected.extend_from_slice(&chunk[2..]);
                }
                other => panic!("expected frame chunk, got {other:?}"),
            }
        }
        assert_eq!(collected.len(), CAMERA_FRAME_BYTES);
        assert_eq!(collected[0], 0x11);
        assert_eq!(collected[CAMERA_FRAME_BYTES - 1], 0x99);
    }

    // Stream one full frame over camera.sock, verify disconnect detaches Port 3 cleanly.
    let frame = vec![0x33u8; CAMERA_FRAME_BYTES];
    client.write_all(&frame).unwrap();
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(2);
    while (xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS) != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS, 0);
    srv.shutdown();
}

#[test]
fn passthrough_usb_attaches_proxies_control_and_bulk_and_detaches() {
    use kosm_bus_host::{
        UsbControlReply, UsbDeviceSpeed, UsbHelperClient, UsbHelperConfig, UsbHelperServer, UsbHostBackend,
        UsbTransferReply,
    };
    use std::sync::Mutex;

    struct MockUsb(Mutex<Vec<u32>>);
    impl UsbHostBackend for MockUsb {
        fn open(&self, _id: &str, vid: u16, pid: u16) -> Result<(u32, UsbDeviceSpeed), String> {
            assert_eq!((vid, pid), (0x0781, 0x5581));
            Ok((42, UsbDeviceSpeed::Super))
        }
        fn close(&self, handle: u32) {
            self.0.lock().unwrap().push(handle);
        }
        fn reset(&self, _handle: u32) -> Result<(), String> {
            Ok(())
        }
        fn control(&self, handle: u32, setup: [u8; 8], _data_out: &[u8]) -> Result<UsbControlReply, String> {
            assert_eq!(handle, 42);
            if setup[1] == 0x06 {
                Ok(UsbControlReply::DataIn(vec![
                    18, 0x01, 0x00, 0x03, 0, 0, 0, 9, 0x81, 0x07, 0x81, 0x55, 0, 1, 0, 0, 0, 1,
                ]))
            } else {
                Ok(UsbControlReply::Ack)
            }
        }
        fn transfer(
            &self,
            handle: u32,
            ep_addr: u8,
            _data_out: &[u8],
            _max_in_len: usize,
        ) -> Result<UsbTransferReply, String> {
            assert_eq!(handle, 42);
            if ep_addr == 0x81 {
                Ok(UsbTransferReply::Data(b"USB3".to_vec()))
            } else {
                Ok(UsbTransferReply::Stall)
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("usb-sup.sock");
    let backend = Arc::new(MockUsb(Mutex::new(Vec::new())));
    let mut srv =
        UsbHelperServer::start(UsbHelperConfig { socket_path: sock.clone(), backend: backend.clone() })
            .unwrap();
    let client = Arc::new(UsbHelperClient::connect(&sock).unwrap());

    let (mut h, _tmp) = Harness::new(None);
    h.drain_evts();
    let port_id = h.xhci.attach_passthrough(&client, "usb-0781-5581-0x1", 0x0781, 0x5581).unwrap();
    assert_eq!(port_id, PORT_PASSTHROUGH_USB3_A as u8);
    assert_eq!(h.xhci.usb_list(), vec!["usb-0781-5581-0x1"]);
    let psc = h.next_evt().expect("attach psc");
    assert_eq!(((psc.param >> 24) & 0xff) as u8, port_id);

    let slot_id = h.setup_slot(port_id);
    let desc = h.send_ep0_in(slot_id, [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00], 18);
    assert_eq!(&desc[8..12], &[0x81, 0x07, 0x81, 0x55]);

    h.configure_eps(slot_id, 1 << 3, true, false);
    h.mem.write_bytes(DATA_BUF, &[0u8; 4]).unwrap();
    Trb { param: DATA_BUF, status: 4, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }.write(&h.mem, EP1_IN_RING);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    let ev = h.next_evt().expect("bulk in evt");
    assert_eq!((ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut got = [0u8; 4];
    h.mem.read_bytes(DATA_BUF, &mut got).unwrap();
    assert_eq!(&got, b"USB3");

    h.xhci.detach_passthrough("usb-0781-5581-0x1").unwrap();
    assert!(h.xhci.usb_list().is_empty());
    let detach_psc = h.next_evt().expect("detach psc");
    assert_eq!(((detach_psc.param >> 24) & 0xff) as u8, port_id);
    drop(client);
    srv.shutdown();
    assert_eq!(*backend.0.lock().unwrap(), vec![42]);
}

#[test]
fn cdrom_and_answer_disc_report_distinct_usb_serials_and_check_bot_requests() {
    let mem = Arc::new(GuestMemory::new(0x100000).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let mut cd = tempfile::NamedTempFile::new().unwrap();
    cd.write_all(&vec![0u8; 2048]).unwrap();
    cd.flush().unwrap();
    let mut ad = tempfile::NamedTempFile::new().unwrap();
    ad.write_all(&vec![0u8; 2048]).unwrap();
    ad.flush().unwrap();

    let cfg = XhciConfig {
        bdf: PciBdf::new(0, 6, 0),
        intx_intid: 35,
        cdrom: Some(cd.path().to_path_buf()),
        answer_disc: Some(ad.path().to_path_buf()),
    };
    let xhci = XhciPci::new(cfg, Arc::clone(&mem), irq).unwrap();

    let mut erst_ent = [0u8; 16];
    erst_ent[0..8].copy_from_slice(&EVT_RING.to_le_bytes());
    erst_ent[8..12].copy_from_slice(&64u32.to_le_bytes());
    mem.write_bytes(ERST, &erst_ent).unwrap();
    xhci.bar_write(0, OP_DCBAAP_LO, 8, DCBAA);
    xhci.bar_write(0, OP_CRCR_LO, 8, CMD_RING | CRCR_RCS);
    xhci.bar_write(0, RT_IR0_BASE + IR_ERSTSZ, 4, 1);
    xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, ERST);
    xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IE));
    xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_RS | USBCMD_INTE));

    let mut h = Harness { xhci, mem, irq: Arc::new(FakeIrqSink::new()), cmd_off: 0, evt_off: 0 };
    // Connected USB 2.0 ports start in Polling state with CSC=1, PED=0.
    let p1 = h.xhci.bar_read(0, PORT_REGS_BASE, 4) as u32;
    assert_eq!(p1 & PORTSC_PLS_MASK, PORTSC_PLS_POLLING);
    assert_ne!(p1 & PORTSC_CSC, 0);
    assert_eq!(p1 & PORTSC_PED, 0);

    let decode_utf16_str = |desc: &[u8]| -> String {
        assert_eq!(desc[1], 0x03);
        let units: Vec<u16> =
            desc[2..desc[0] as usize].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16(&units).unwrap()
    };

    // Port 5 (--cdrom) and Port 6 (--answer-disc) must have distinct USB serial strings.
    let slot_cd = h.setup_slot(PORT_CDROM as u8);
    let ser_cd_desc = h.send_ep0_in(slot_cd, [0x80, 0x06, 0x03, 0x03, 0x09, 0x04, 64, 0x00], 64);
    assert_eq!(decode_utf16_str(&ser_cd_desc), "GH-USBCD-1");

    // Reset port 6 directly via Harness helpers with slot 2.
    h.drain_evts();
    let p6_off = PORT_REGS_BASE + u64::from(PORT_ANSWER_DISC as u32 - 1) * PORT_REGS_STRIDE;
    h.xhci.bar_write(0, p6_off, 4, u64::from(PORTSC_PP | PORTSC_WPR));
    let p6 = h.xhci.bar_read(0, p6_off, 4) as u32;
    // WPR preserves un-cleared CSC and asserts both WRC and PRC.
    assert_ne!(p6 & PORTSC_CSC, 0);
    assert_ne!(p6 & PORTSC_WRC, 0);
    assert_ne!(p6 & PORTSC_PRC, 0);
    h.drain_evts();

    h.push_cmd(Trb { control: TRB_ENABLE_SLOT << 10, ..Default::default() });
    let ev = h.next_evt().expect("enable slot 2 evt");
    let slot_ad = ev.slot_id();
    assert_eq!(slot_ad, 2);

    let dev_ctx_2 = DEV_CTX_1 + 0x800;
    let ep0_ring_2 = EP0_RING + 0x800;
    h.mem.write_bytes(DCBAA + u64::from(slot_ad) * 8, &dev_ctx_2.to_le_bytes()).unwrap();
    h.mem.write_bytes(IN_CTX_1, &[0u8; 0x400]).unwrap();
    h.mem.write_bytes(IN_CTX_1 + 0x04, &0x03u32.to_le_bytes()).unwrap();
    h.mem.write_bytes(IN_CTX_1 + 0x24, &(u32::from(PORT_ANSWER_DISC as u8) << 16).to_le_bytes()).unwrap();
    h.mem.write_bytes(IN_CTX_1 + 0x44, &(512u32 << 16).to_le_bytes()).unwrap();
    h.mem.write_bytes(IN_CTX_1 + 0x48, &(ep0_ring_2 | 1).to_le_bytes()).unwrap();
    // Address Device with BSR=1 keeps USB Device Address == 0 and Slot State == Default.
    h.push_cmd(Trb {
        param: IN_CTX_1,
        control: (TRB_ADDRESS_DEVICE << 10) | (1 << 9) | (u32::from(slot_ad) << 24),
        ..Default::default()
    });
    let ev_bsr = h.next_evt().expect("bsr address device evt");
    assert_eq!((ev_bsr.status >> 24) & 0xff, CC_SUCCESS);
    let mut dw3_buf = [0u8; 4];
    h.mem.read_bytes(dev_ctx_2 + 0x0c, &mut dw3_buf).unwrap();
    let dw3_bsr = u32::from_le_bytes(dw3_buf);
    assert_eq!(dw3_bsr >> 27, SLOT_STATE_DEFAULT);
    assert_eq!(dw3_bsr & 0xff, 0);

    // Address Device with BSR=0 sets Slot State == Addressed and USB Device Address == slot_id.
    h.push_cmd(Trb {
        param: IN_CTX_1,
        control: (TRB_ADDRESS_DEVICE << 10) | (u32::from(slot_ad) << 24),
        ..Default::default()
    });
    let ev_addr = h.next_evt().expect("address device evt");
    assert_eq!((ev_addr.status >> 24) & 0xff, CC_SUCCESS);
    h.mem.read_bytes(dev_ctx_2 + 0x0c, &mut dw3_buf).unwrap();
    let dw3_addr = u32::from_le_bytes(dw3_buf);
    assert_eq!(dw3_addr >> 27, SLOT_STATE_ADDRESSED);
    assert_eq!(dw3_addr & 0xff, u32::from(slot_ad));

    // Read iSerialNumber (index 3) from Port 6 (--answer-disc).
    let setup = [0x80u8, 0x06, 0x03, 0x03, 0x09, 0x04, 64, 0x00];
    h.mem.write_bytes(DATA_BUF, &[0u8; 64]).unwrap();
    Trb { param: u64::from_le_bytes(setup), status: 8, control: (TRB_SETUP_STAGE << 10) | (1 << 6) | 1 }
        .write(&h.mem, ep0_ring_2);
    Trb { param: DATA_BUF, status: 64, control: (TRB_DATA_STAGE << 10) | (1 << 16) | 1 }
        .write(&h.mem, ep0_ring_2 + 16);
    Trb { control: (TRB_STATUS_STAGE << 10) | (1 << 5) | 1, ..Default::default() }
        .write(&h.mem, ep0_ring_2 + 32);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_ad) * 4, 4, 1);
    let ser_ev = h.next_evt().expect("answer disc serial evt");
    assert_eq!((ser_ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut ser_ad_desc = [0u8; 64];
    h.mem.read_bytes(DATA_BUF, &mut ser_ad_desc).unwrap();
    assert_eq!(decode_utf16_str(&ser_ad_desc), "GH-USBCD-2");

    // Reset Device updates Output Device Context Slot State to Default and clears address.
    h.push_cmd(Trb { control: (TRB_RESET_DEVICE << 10) | (u32::from(slot_ad) << 24), ..Default::default() });
    let rst_ev = h.next_evt().expect("reset device evt");
    assert_eq!((rst_ev.status >> 24) & 0xff, CC_SUCCESS);
    h.mem.read_bytes(dev_ctx_2 + 0x0c, &mut dw3_buf).unwrap();
    assert_eq!(u32::from_le_bytes(dw3_buf), SLOT_STATE_DEFAULT << 27);
    let mut dw0_buf = [0u8; 4];
    h.mem.read_bytes(dev_ctx_2, &mut dw0_buf).unwrap();
    assert_eq!(u32::from_le_bytes(dw0_buf) >> 27, 1);

    // BOT class requests validate bmRequestType and wIndex/wValue/wLength.
    use super::device::{ControlResult, SetupPacket, UsbDevice};
    let mut dev = super::storage::UsbMassStorageCdrom::new(1, None, Arc::new(std::sync::atomic::AtomicU64::new(0)));
    assert_eq!(
        dev.handle_control(SetupPacket::from_bytes([0xa1, 0xfe, 0, 0, 0, 0, 1, 0]), &[]),
        ControlResult::DataIn(vec![0])
    );
    assert_eq!(
        dev.handle_control(SetupPacket::from_bytes([0x21, 0xfe, 0, 0, 0, 0, 1, 0]), &[]),
        ControlResult::Stall
    );
    assert_eq!(
        dev.handle_control(SetupPacket::from_bytes([0x21, 0xff, 0, 0, 0, 0, 0, 0]), &[]),
        ControlResult::Ack
    );
    assert_eq!(
        dev.handle_control(SetupPacket::from_bytes([0x21, 0xff, 0, 0, 1, 0, 0, 0]), &[]),
        ControlResult::Stall
    );
}
