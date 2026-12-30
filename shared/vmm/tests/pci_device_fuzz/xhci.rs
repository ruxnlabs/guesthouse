// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for xHCI 1.1 with USB 3.0 BOT CD-ROM and USB passthrough
//! (`XhciPci`) routed through `PciBus`.
//!
//! Exercises concurrent guest RAM mutation, live CD-ROM swaps/ejects mid-transfer, and
//! USB passthrough device unplug/re-attach while transfers are actively in flight on the
//! passthrough worker thread.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_bus_host::{
    UsbControlReply, UsbDeviceSpeed, UsbHelperClient, UsbHelperConfig, UsbHelperServer, UsbHostBackend,
    UsbTransferReply,
};
use guesthouse_vmm::gic::FakeIrqSink;
use guesthouse_vmm::layout::{INTID_PCIE_INTA, RAM_BASE};
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pci::{PciBdf, PciDevice, XhciConfig, XhciPci};

use crate::{
    DEFAULT_ROUNDS, DEFAULT_SEED, PciHarness, RAM_SIZE, RamMutator, Rng, WORKER_TIMEOUT,
    fill_half_random_ram, make_iso, make_iso_tagged, mutate_ram, setting,
};

const XHCI_CMD_RING: u64 = RAM_BASE + 0x1_0000;
const XHCI_DCBAA: u64 = RAM_BASE + 0x1_1000;
const XHCI_ERST: u64 = RAM_BASE + 0x1_2000;
const XHCI_EVT_RING: u64 = RAM_BASE + 0x1_3000;
const XHCI_DEV_CTX1: u64 = RAM_BASE + 0x1_4000;
const XHCI_IN_CTX1: u64 = RAM_BASE + 0x1_5000;
const XHCI_EP0_RING1: u64 = RAM_BASE + 0x1_6000;
const XHCI_EP1_RING: u64 = RAM_BASE + 0x1_7000;
const XHCI_EP2_RING: u64 = RAM_BASE + 0x1_8000;
const XHCI_DEV_CTX2: u64 = RAM_BASE + 0x1_9000;
const XHCI_IN_CTX2: u64 = RAM_BASE + 0x1_a000;
const XHCI_EP0_RING2: u64 = RAM_BASE + 0x1_b000;
const XHCI_PT_EP1_RING: u64 = RAM_BASE + 0x1_c000;
const XHCI_PT_EP2_RING: u64 = RAM_BASE + 0x1_d000;
const XHCI_DATA_BUF: u64 = RAM_BASE + 0x2_0000;
const XHCI_PT_BUF: u64 = RAM_BASE + 0x2_4000;

/// Mock host USB backend that tracks transfers, injects intermittent errors, and can hold
/// one transfer in flight so `detach_passthrough` is proved to happen mid-transfer.
struct FuzzUsbBackend {
    next_handle: AtomicU32,
    transfers: AtomicU64,
    closes: AtomicU64,
    inject_errors: AtomicBool,
    hold_next: AtomicBool,
    gate: Mutex<(bool, bool)>, // (entered, released)
    cv: Condvar,
}

impl FuzzUsbBackend {
    fn new() -> Self {
        Self {
            next_handle: AtomicU32::new(10),
            transfers: AtomicU64::new(0),
            closes: AtomicU64::new(0),
            inject_errors: AtomicBool::new(true),
            hold_next: AtomicBool::new(false),
            gate: Mutex::new((false, false)),
            cv: Condvar::new(),
        }
    }

    fn arm_hold(&self) {
        let mut g = self.gate.lock().unwrap();
        *g = (false, false);
        self.hold_next.store(true, Ordering::Release);
    }

    fn wait_in_flight(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.gate.lock().unwrap();
        while !g.0 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (ng, res) = self.cv.wait_timeout(g, rem).unwrap();
            g = ng;
            if res.timed_out() && !g.0 {
                return false;
            }
        }
        true
    }

    fn release_hold(&self) {
        self.hold_next.store(false, Ordering::Release);
        let mut g = self.gate.lock().unwrap();
        g.1 = true;
        self.cv.notify_all();
    }
}

impl UsbHostBackend for FuzzUsbBackend {
    fn open(&self, _id: &str, _vid: u16, _pid: u16) -> Result<(u32, UsbDeviceSpeed), String> {
        Ok((self.next_handle.fetch_add(1, Ordering::Relaxed), UsbDeviceSpeed::Super))
    }

    fn close(&self, _handle: u32) {
        self.closes.fetch_add(1, Ordering::Relaxed);
    }

    fn reset(&self, _handle: u32) -> Result<(), String> {
        Ok(())
    }

    fn control(&self, _handle: u32, setup: [u8; 8], _data_out: &[u8]) -> Result<UsbControlReply, String> {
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
        _handle: u32,
        ep_addr: u8,
        data_out: &[u8],
        max_in_len: usize,
    ) -> Result<UsbTransferReply, String> {
        let seq = self.transfers.fetch_add(1, Ordering::Relaxed);
        if self.hold_next.swap(false, Ordering::AcqRel) {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut g = self.gate.lock().unwrap();
            g.0 = true;
            self.cv.notify_all();
            while !g.1 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (ng, _) = self.cv.wait_timeout(g, rem).unwrap();
                g = ng;
            }
        }
        if self.inject_errors.load(Ordering::Acquire) && seq.is_multiple_of(9) {
            return match (seq / 9) % 3 {
                0 => Ok(UsbTransferReply::Stall),
                1 => Ok(UsbTransferReply::Nak),
                _ => Err("usb transfer error".into()),
            };
        }
        if (ep_addr & 0x80) != 0 {
            let len = max_in_len.clamp(1, 64);
            let mut data = vec![0x5bu8; len];
            if len >= 8 {
                data[0..8].copy_from_slice(b"USB_PT_!");
            }
            Ok(UsbTransferReply::Data(data))
        } else {
            let _ = data_out;
            Ok(UsbTransferReply::Data(Vec::new()))
        }
    }
}

fn write_trb(mem: &GuestMemory, addr: u64, param: u64, status: u32, control: u32) {
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&param.to_le_bytes());
    buf[8..12].copy_from_slice(&status.to_le_bytes());
    buf[12..16].copy_from_slice(&control.to_le_bytes());
    let _ = mem.write_bytes(addr, &buf);
}

fn read_trb(mem: &GuestMemory, addr: u64) -> (u64, u32, u32) {
    let mut buf = [0u8; 16];
    mem.read_bytes(addr, &mut buf).unwrap();
    (
        u64::from_le_bytes(buf[0..8].try_into().unwrap()),
        u32::from_le_bytes(buf[8..12].try_into().unwrap()),
        u32::from_le_bytes(buf[12..16].try_into().unwrap()),
    )
}

fn write_xhci_templates(mem: &GuestMemory, rng: &mut Rng, pt_port: Option<u8>) {
    let mut erst = [0u8; 16];
    erst[0..8].copy_from_slice(&XHCI_EVT_RING.to_le_bytes());
    erst[8..12].copy_from_slice(&64u32.to_le_bytes());
    let _ = mem.write_bytes(XHCI_ERST, &erst);
    let _ = mem.write_u64_le(XHCI_DCBAA + 8, XHCI_DEV_CTX1);
    let _ = mem.write_u64_le(XHCI_DCBAA + 16, XHCI_DEV_CTX2);

    // Input context 1: CD-ROM on port 5 (slot 1).
    let _ = mem.write_bytes(XHCI_IN_CTX1, &[0u8; 0x200]);
    let _ = mem.write_u32_le(XHCI_IN_CTX1 + 0x04, 0x03 | (1 << 3) | (1 << 4));
    let _ = mem.write_u32_le(XHCI_IN_CTX1 + 0x24, 5u32 << 16);
    let _ = mem.write_u32_le(XHCI_IN_CTX1 + 0x44, 512u32 << 16);
    let _ = mem.write_u64_le(XHCI_IN_CTX1 + 0x48, XHCI_EP0_RING1 | 1);
    let _ = mem.write_u32_le(XHCI_IN_CTX1 + 0x84, 1024u32 << 16);
    let _ = mem.write_u64_le(XHCI_IN_CTX1 + 0x88, XHCI_EP1_RING | 1);
    let _ = mem.write_u32_le(XHCI_IN_CTX1 + 0xa4, 1024u32 << 16);
    let _ = mem.write_u64_le(XHCI_IN_CTX1 + 0xa8, XHCI_EP2_RING | 1);

    // Input context 2: SuperSpeed passthrough USB device (slot 2).
    if let Some(port) = pt_port {
        let _ = mem.write_bytes(XHCI_IN_CTX2, &[0u8; 0x200]);
        let _ = mem.write_u32_le(XHCI_IN_CTX2 + 0x04, 0x03 | (1 << 3) | (1 << 4));
        let _ = mem.write_u32_le(XHCI_IN_CTX2 + 0x24, u32::from(port) << 16);
        let _ = mem.write_u32_le(XHCI_IN_CTX2 + 0x44, 512u32 << 16);
        let _ = mem.write_u64_le(XHCI_IN_CTX2 + 0x48, XHCI_EP0_RING2 | 1);
        let _ = mem.write_u32_le(XHCI_IN_CTX2 + 0x84, 1024u32 << 16);
        let _ = mem.write_u64_le(XHCI_IN_CTX2 + 0x88, XHCI_PT_EP1_RING | 1);
        let _ = mem.write_u32_le(XHCI_IN_CTX2 + 0xa4, 1024u32 << 16);
        let _ = mem.write_u64_le(XHCI_IN_CTX2 + 0xa8, XHCI_PT_EP2_RING | 1);
    }

    // Command ring: slot 1 (CD-ROM) + slot 2 (passthrough) + random commands.
    write_trb(mem, XHCI_CMD_RING, 0, 0, (9 << 10) | 1); // Enable Slot -> 1
    write_trb(mem, XHCI_CMD_RING + 16, XHCI_IN_CTX1, 0, (11 << 10) | (1 << 24) | 1);
    write_trb(mem, XHCI_CMD_RING + 32, XHCI_IN_CTX1, 0, (12 << 10) | (1 << 24) | 1);
    if pt_port.is_some() {
        write_trb(mem, XHCI_CMD_RING + 48, 0, 0, (9 << 10) | 1); // Enable Slot -> 2
        write_trb(mem, XHCI_CMD_RING + 64, XHCI_IN_CTX2, 0, (11 << 10) | (2 << 24) | 1);
        write_trb(mem, XHCI_CMD_RING + 80, XHCI_IN_CTX2, 0, (12 << 10) | (2 << 24) | 1);
    }
    let start = if pt_port.is_some() { 6u64 } else { 3u64 };
    // Always draw the same PRNG words regardless of `pt_port` so async passthrough re-attach
    // timing never shifts the rest of the fuzz sequence.
    for i in 3..10u64 {
        let trb_type = rng.pick(&[1u32, 6, 9, 10, 11, 12, 13, 14, 15, 16, 23]);
        let param = rng.interesting_u64();
        let status = rng.next() as u32;
        if i >= start {
            write_trb(mem, XHCI_CMD_RING + i * 16, param, status, (trb_type << 10) | 1);
        }
    }

    // BOT CBW template + EP2 OUT / EP1 IN TRBs for CD-ROM (slot 1) and passthrough (slot 2).
    let mut cbw = [0u8; 31];
    cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
    cbw[4..8].copy_from_slice(&(rng.next() as u32).to_le_bytes());
    cbw[8..12].copy_from_slice(&2048u32.to_le_bytes());
    cbw[12] = 0x80;
    cbw[14] = 10;
    cbw[15] = rng.pick(&[0x00, 0x12, 0x25, 0x28, 0x28, 0x28, 0x43, 0xa8]);
    cbw[23] = 1;
    let _ = mem.write_bytes(XHCI_DATA_BUF, &cbw);
    for i in 0..8u64 {
        write_trb(mem, XHCI_EP2_RING + i * 16, XHCI_DATA_BUF, 31, (1 << 10) | (1 << 5) | 1);
        write_trb(mem, XHCI_EP1_RING + i * 16, XHCI_DATA_BUF + 0x1000, 2048, (1 << 10) | (1 << 5) | 1);
        write_trb(mem, XHCI_PT_EP1_RING + i * 16, XHCI_PT_BUF, 64, (1 << 10) | (1 << 5) | 1);
        write_trb(mem, XHCI_PT_EP2_RING + i * 16, XHCI_PT_BUF + 0x100, 32, (1 << 10) | (1 << 5) | 1);
    }
}

fn xhci_verify_cdrom_and_passthrough(
    harness: &PciHarness,
    mem: &GuestMemory,
    expected_lba0: &[u8],
    pt_port: u8,
) {
    harness.reset_and_enable();
    harness.verify_bar_sizing();
    for ring in
        [XHCI_EVT_RING, XHCI_CMD_RING, XHCI_EP1_RING, XHCI_EP2_RING, XHCI_PT_EP1_RING, XHCI_PT_EP2_RING]
    {
        mem.write_bytes(ring, &[0u8; 64 * 16]).unwrap();
    }
    let mut erst = [0u8; 16];
    erst[0..8].copy_from_slice(&XHCI_EVT_RING.to_le_bytes());
    erst[8..12].copy_from_slice(&64u32.to_le_bytes());
    mem.write_bytes(XHCI_ERST, &erst).unwrap();

    harness.bar_write(0, 0x70, 8, XHCI_DCBAA);
    harness.bar_write(0, 0x58, 8, XHCI_CMD_RING | 1);
    harness.bar_write(0, 0x1028, 4, 1);
    harness.bar_write(0, 0x1030, 8, XHCI_ERST);
    harness.bar_write(0, 0x1020, 4, 2);
    harness.bar_write(0, 0x40, 4, 5); // RS | INTE

    let mut evt_off = 0u64;
    let mut drain = |mem: &GuestMemory| {
        let mut last = None;
        while let trb = read_trb(mem, XHCI_EVT_RING + evt_off)
            && (trb.2 & 1) != 0
        {
            evt_off = (evt_off + 16) % (64 * 16);
            last = Some(trb);
        }
        last
    };
    let _ = drain(mem);

    // 1. Verify CD-ROM on port 5 (slot 1).
    harness.bar_write(0, 0x440 + 4 * 0x10, 4, (1 << 9) | (1 << 4));
    let _ = drain(mem);

    write_trb(mem, XHCI_CMD_RING, 0, 0, (9 << 10) | 1);
    harness.bar_write(0, 0x2000, 4, 0);
    let ev = drain(mem).expect("xHCI Enable Slot completion missing after reset");
    let slot1 = ((ev.2 >> 24) & 0xff) as u8;
    assert_eq!(slot1, 1, "unexpected xHCI CD-ROM slot_id after reset");

    mem.write_u64_le(XHCI_DCBAA + 8, XHCI_DEV_CTX1).unwrap();
    mem.write_bytes(XHCI_IN_CTX1, &[0u8; 0x400]).unwrap();
    mem.write_u32_le(XHCI_IN_CTX1 + 0x04, 0x03).unwrap();
    mem.write_u32_le(XHCI_IN_CTX1 + 0x24, 5u32 << 16).unwrap();
    mem.write_u32_le(XHCI_IN_CTX1 + 0x44, 512u32 << 16).unwrap();
    mem.write_u64_le(XHCI_IN_CTX1 + 0x48, XHCI_EP0_RING1 | 1).unwrap();
    write_trb(mem, XHCI_CMD_RING + 16, XHCI_IN_CTX1, 0, (11 << 10) | (1 << 24) | 1);
    harness.bar_write(0, 0x2000, 4, 0);
    let ev = drain(mem).expect("xHCI Address Device (CD-ROM) completion missing");
    assert_eq!((ev.1 >> 24) & 0xff, 1, "Address Device (CD-ROM) failed: {ev:?}");

    mem.write_bytes(XHCI_IN_CTX1, &[0u8; 0x400]).unwrap();
    mem.write_u32_le(XHCI_IN_CTX1 + 0x04, (1 << 3) | (1 << 4)).unwrap();
    mem.write_u32_le(XHCI_IN_CTX1 + 0x84, 1024u32 << 16).unwrap();
    mem.write_u64_le(XHCI_IN_CTX1 + 0x88, XHCI_EP1_RING | 1).unwrap();
    mem.write_u32_le(XHCI_IN_CTX1 + 0xa4, 1024u32 << 16).unwrap();
    mem.write_u64_le(XHCI_IN_CTX1 + 0xa8, XHCI_EP2_RING | 1).unwrap();
    write_trb(mem, XHCI_CMD_RING + 32, XHCI_IN_CTX1, 0, (12 << 10) | (1 << 24) | 1);
    harness.bar_write(0, 0x2000, 4, 0);
    let ev = drain(mem).expect("xHCI Configure Endpoint (CD-ROM) completion missing");
    assert_eq!((ev.1 >> 24) & 0xff, 1, "Configure Endpoint (CD-ROM) failed: {ev:?}");

    let mut cbw = [0u8; 31];
    cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
    cbw[4..8].copy_from_slice(&0x1357_2468u32.to_le_bytes());
    cbw[8..12].copy_from_slice(&2048u32.to_le_bytes());
    cbw[12] = 0x80;
    cbw[14] = 10;
    cbw[15] = 0x28;
    cbw[23] = 1;
    mem.write_bytes(XHCI_DATA_BUF, &cbw).unwrap();
    write_trb(mem, XHCI_EP2_RING, XHCI_DATA_BUF, 31, (1 << 10) | (1 << 5) | 1);
    harness.bar_write(0, 0x2004, 4, 4);
    let _ = drain(mem);

    mem.write_bytes(XHCI_DATA_BUF + 0x1000, &[0u8; 2048]).unwrap();
    mem.write_bytes(XHCI_DATA_BUF + 0x2000, &[0u8; 16]).unwrap();
    write_trb(mem, XHCI_EP1_RING, XHCI_DATA_BUF + 0x1000, 2048, (1 << 10) | (1 << 5) | 1);
    write_trb(mem, XHCI_EP1_RING + 16, XHCI_DATA_BUF + 0x2000, 13, (1 << 10) | (1 << 5) | 1);
    harness.bar_write(0, 0x2004, 4, 3);
    let _ = drain(mem);

    let mut got = vec![0u8; 2048];
    mem.read_bytes(XHCI_DATA_BUF + 0x1000, &mut got).unwrap();
    assert_eq!(&got[..], expected_lba0, "USB CD-ROM data mismatch after fuzz + reset");
    let mut csw = [0u8; 13];
    mem.read_bytes(XHCI_DATA_BUF + 0x2000, &mut csw).unwrap();
    assert_eq!(&csw[0..4], &0x5342_5355u32.to_le_bytes());
    assert_eq!(csw[12], 0, "CSW reported error after fuzz + reset");

    // 2. Verify passthrough USB device on `pt_port` (slot 2) completes an async bulk IN transfer.
    harness.bar_write(0, 0x440 + u64::from(pt_port - 1) * 0x10, 4, (1 << 9) | (1 << 4));
    let _ = drain(mem);

    write_trb(mem, XHCI_CMD_RING + 48, 0, 0, (9 << 10) | 1);
    harness.bar_write(0, 0x2000, 4, 0);
    let ev = drain(mem).expect("xHCI Enable Slot (passthrough) missing");
    let slot2 = ((ev.2 >> 24) & 0xff) as u8;
    assert_eq!(slot2, 2, "unexpected passthrough slot_id");

    mem.write_u64_le(XHCI_DCBAA + 16, XHCI_DEV_CTX2).unwrap();
    mem.write_bytes(XHCI_IN_CTX2, &[0u8; 0x400]).unwrap();
    mem.write_u32_le(XHCI_IN_CTX2 + 0x04, 0x03).unwrap();
    mem.write_u32_le(XHCI_IN_CTX2 + 0x24, u32::from(pt_port) << 16).unwrap();
    mem.write_u32_le(XHCI_IN_CTX2 + 0x44, 512u32 << 16).unwrap();
    mem.write_u64_le(XHCI_IN_CTX2 + 0x48, XHCI_EP0_RING2 | 1).unwrap();
    write_trb(mem, XHCI_CMD_RING + 64, XHCI_IN_CTX2, 0, (11 << 10) | (2 << 24) | 1);
    harness.bar_write(0, 0x2000, 4, 0);
    let ev = drain(mem).expect("xHCI Address Device (passthrough) missing");
    assert_eq!((ev.1 >> 24) & 0xff, 1, "Address Device (passthrough) failed: {ev:?}");

    mem.write_bytes(XHCI_IN_CTX2, &[0u8; 0x400]).unwrap();
    mem.write_u32_le(XHCI_IN_CTX2 + 0x04, 1 << 3).unwrap();
    mem.write_u32_le(XHCI_IN_CTX2 + 0x84, 1024u32 << 16).unwrap();
    mem.write_u64_le(XHCI_IN_CTX2 + 0x88, XHCI_PT_EP1_RING | 1).unwrap();
    write_trb(mem, XHCI_CMD_RING + 80, XHCI_IN_CTX2, 0, (12 << 10) | (2 << 24) | 1);
    harness.bar_write(0, 0x2000, 4, 0);
    let ev = drain(mem).expect("xHCI Configure Endpoint (passthrough) missing");
    assert_eq!((ev.1 >> 24) & 0xff, 1, "Configure Endpoint (passthrough) failed: {ev:?}");

    mem.write_bytes(XHCI_PT_BUF, &[0u8; 64]).unwrap();
    write_trb(mem, XHCI_PT_EP1_RING, XHCI_PT_BUF, 64, (1 << 10) | (1 << 5) | 1);
    harness.bar_write(0, 0x2008, 4, 3); // Slot 2, DCI 3 (EP1 IN)

    let deadline = Instant::now() + WORKER_TIMEOUT;
    let ev = loop {
        if let Some(ev) = drain(mem) {
            break ev;
        }
        assert!(Instant::now() < deadline, "USB passthrough bulk IN timed out after fuzz + reset");
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!((ev.1 >> 24) & 0xff, 1, "USB passthrough bulk IN failed after reset: {ev:?}");
    let mut pt_got = [0u8; 8];
    mem.read_bytes(XHCI_PT_BUF, &mut pt_got).unwrap();
    assert_eq!(&pt_got, b"USB_PT_!", "USB passthrough payload mismatch after fuzz + reset");
}

#[test]
fn xhci_survives_random_mmio_config_cdrom_swap_usb_unplug_and_reset() {
    let _panics = crate::panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x7848_4349;
    let mut rng = Rng::new(seed);

    let (iso_a, iso_a_bytes) = make_iso(32);
    let (iso_b, _iso_b_bytes) = make_iso_tagged(32, b"XHCI_CDROM_SWAP!", 47);
    let tmp = tempfile::tempdir().unwrap();
    let usb_sock = tmp.path().join("usb-fuzz.sock");
    let usb_backend = Arc::new(FuzzUsbBackend::new());
    let _usb_server = UsbHelperServer::start(UsbHelperConfig {
        socket_path: usb_sock.clone(),
        backend: Arc::clone(&usb_backend) as Arc<dyn UsbHostBackend>,
    })
    .unwrap();
    let usb_client = Arc::new(UsbHelperClient::connect(&usb_sock).unwrap());

    let mem = Arc::new(GuestMemory::new(RAM_SIZE).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let xhci = Arc::new(
        XhciPci::new(
            XhciConfig {
                bdf: PciBdf::new(0, 6, 0),
                intx_intid: INTID_PCIE_INTA + 2,
                cdrom: Some(iso_a.path().to_path_buf()),
                relative_mouse: true,
                pointers_wait_for_system: true,
                ..Default::default()
            },
            Arc::clone(&mem),
            irq,
        )
        .unwrap(),
    );
    let harness = PciHarness::new(Arc::clone(&xhci) as Arc<dyn PciDevice>);
    let mutator = RamMutator::spawn(
        Arc::clone(&mem),
        seed ^ 0x7848_524d,
        vec![XHCI_DATA_BUF + 0x1000, XHCI_PT_BUF],
        vec![XHCI_DATA_BUF, XHCI_CMD_RING, XHCI_EVT_RING, XHCI_EP1_RING, XHCI_EP2_RING, XHCI_PT_EP1_RING],
    );

    fill_half_random_ram(&mem, &mut rng);
    let op_regs: &[u64] =
        &[0x40, 0x44, 0x54, 0x58, 0x5c, 0x70, 0x74, 0x78, 0x1020, 0x1024, 0x1028, 0x1030, 0x1038];

    let mut pt_port: Option<u8> = xhci.attach_passthrough(&usb_client, "fuzz-usb", 0x0781, 0x5581).ok();
    let mut cd_swaps = 0u64;
    let mut usb_detaches = 0u64;
    let mut mid_flight_unplugs = 0u64;

    for round in 0..rounds {
        if round % 512 == 0 {
            mutator.pause();
            if pt_port.is_none() {
                pt_port = xhci.attach_passthrough(&usb_client, "fuzz-usb", 0x0781, 0x5581).ok();
            }
            harness.reset_and_enable();
            write_xhci_templates(&mem, &mut rng, pt_port);
            harness.bar_write(0, 0x70, 8, XHCI_DCBAA);
            harness.bar_write(0, 0x58, 8, XHCI_CMD_RING | 1);
            harness.bar_write(0, 0x1028, 4, 1);
            harness.bar_write(0, 0x1030, 8, XHCI_ERST);
            harness.bar_write(0, 0x1020, 4, 2);
            harness.bar_write(0, 0x40, 4, 5);
            harness.bar_write(0, 0x440 + 4 * 0x10, 4, (1 << 9) | (1 << 4));
            if let Some(p) = pt_port {
                harness.bar_write(0, 0x440 + u64::from(p - 1) * 0x10, 4, (1 << 9) | (1 << 4));
            }
            harness.bar_write(0, 0x2000, 4, 0);
            let corrupt_rings = ((round / 512) % 3) == 2;
            mutator.resume(corrupt_rings);
        } else if round % 1024 == 4 && mid_flight_unplugs < 8 {
            // Unplug passthrough USB device deterministically while a bulk IN transfer is held in flight.
            harness.ensure_mapped_bars();
            if pt_port.is_some() {
                usb_backend.arm_hold();
                harness.bar_write(0, 0x2008, 4, 3); // Slot 2, EP1 IN
                let caught = usb_backend.wait_in_flight(Duration::from_millis(20));
                if xhci.detach_passthrough("fuzz-usb").is_ok() {
                    usb_detaches += 1;
                    pt_port = None;
                    if caught {
                        mid_flight_unplugs += 1;
                    }
                }
                usb_backend.release_hold();
            }
        } else if round % 1024 == 256 {
            // Non-blocking unplug during active random traffic.
            harness.ensure_mapped_bars();
            if pt_port.is_some() {
                harness.bar_write(0, 0x2008, 4, 3);
                if xhci.detach_passthrough("fuzz-usb").is_ok() {
                    usb_detaches += 1;
                    pt_port = None;
                }
            }
        } else if round % 1024 == 768 {
            // Swap or eject CD-ROM mid-transfer while BOT read doorbells are active.
            harness.ensure_mapped_bars();
            harness.bar_write(0, 0x2004, 4, 4);
            let force = rng.bool();
            if rng.range(3) == 0 {
                let _ = xhci.eject_disc(force);
            }
            let target = if (round / 1024).is_multiple_of(2) { iso_b.path() } else { iso_a.path() };
            if xhci.change_disc(Some(target), true).is_ok() {
                cd_swaps += 1;
                // Follow media swap with a BOT kick so Unit Attention clears promptly on slot 1.
                harness.bar_write(0, 0x2004, 4, 4);
                harness.bar_write(0, 0x2004, 4, 3);
            }
        } else if round % 16 == 0 {
            harness.ensure_mapped_bars();
        }

        match rng.range(10) {
            0..=3 => {
                // Doorbell write (host or slot 1..=4). One CD command at most is served per kick.
                let db_slot = rng.pick(&[0u64, 1, 1, 1, 2, 2, 3, 4]);
                let rand_t = rng.next() & 0xff;
                let target = rng.pick(&[0u64, 1, 2, 3, 4, rand_t]);
                let before_rd = xhci.cd_rd_bytes();
                harness.bar_write(0, 0x2000 + db_slot * 4, 4, target);
                let delta = xhci.cd_rd_bytes().saturating_sub(before_rd);
                assert!(delta <= 2048, "single xHCI doorbell read {delta} B from CD-ROM");
            }
            4..=5 => {
                let off = if rng.bool() { rng.pick(op_regs) } else { 0x440 + (rng.range(10) as u64) * 0x10 };
                let size = rng.pick(&[4usize, 8]);
                harness.bar_write(0, off, size, rng.interesting_u64());
            }
            6 => {
                let off = if rng.bool() { rng.pick(op_regs) } else { rng.next() & 0x3ffc };
                let _ = harness.bar_read(0, off, rng.pick(&[1, 2, 4, 8]));
            }
            7 => harness.fuzz_config_space(&mut rng, &[0x04, 0x44, 0x52, 0x60]),
            8 => mutate_ram(&mem, &mut rng, 0x4_0000),
            _ => write_xhci_templates(&mem, &mut rng, pt_port),
        }
    }

    mutator.stop();
    usb_backend.release_hold();
    let ram_mut_writes = mutator.writes();
    let usb_transfers = usb_backend.transfers.load(Ordering::Relaxed);
    let usb_closes = usb_backend.closes.load(Ordering::Relaxed);
    harness.assert_min_activity("xHCI", rounds);
    let min_cd_bytes = 2048 * (rounds / 4000).max(1);
    println!(
        "pci_device_fuzz[xHCI](rounds={rounds}): cd_rd_bytes={} cd_swaps={cd_swaps} \
         usb_xfers={usb_transfers} usb_detaches={usb_detaches} mid_flight_unplugs={mid_flight_unplugs} \
         usb_closes={usb_closes} ram_mut={ram_mut_writes}",
        xhci.cd_rd_bytes()
    );
    assert!(
        xhci.cd_rd_bytes() >= min_cd_bytes,
        "xHCI CD-ROM served only {} B during fuzzing (min {min_cd_bytes} B)",
        xhci.cd_rd_bytes()
    );
    assert!(cd_swaps >= 2, "xHCI performed only {cd_swaps} CD swaps");
    assert!(usb_transfers >= 10, "xHCI passthrough ran only {usb_transfers} transfers");
    assert!(usb_detaches >= 2, "xHCI performed only {usb_detaches} USB detaches");
    assert!(mid_flight_unplugs >= 1, "xHCI never caught a USB unplug mid-transfer");
    assert!(ram_mut_writes >= 100, "xHCI concurrent RAM mutator wrote only {ram_mut_writes} times");

    // Restore clean media and passthrough device, then verify both work after fuzz + reset.
    // A detach issued while the passthrough worker held the helper client closes asynchronously
    // once the in-flight RPC returns, so wait briefly for that deferred close before re-attaching.
    usb_backend.inject_errors.store(false, Ordering::Release);
    xhci.change_disc(Some(iso_a.path()), true).expect("re-insert ISO A after fuzz");
    let _ = xhci.detach_passthrough("fuzz-usb");
    let attach_deadline = Instant::now() + WORKER_TIMEOUT;
    let verified_port = loop {
        match xhci.attach_passthrough(&usb_client, "fuzz-usb", 0x0781, 0x5581) {
            Ok(port) => break port,
            Err(err) if err.contains("already open") && Instant::now() < attach_deadline => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(err) => panic!("re-attach USB passthrough after fuzz: {err:?}"),
        }
    };
    xhci_verify_cdrom_and_passthrough(&harness, &mem, &iso_a_bytes[0..2048], verified_port);
}
