// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for `pvg-fwd` PCIe device and wire protocol.

use std::io::{self, Read};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::transport::send_msg_raw;
use super::*;
use crate::error::VmmError;
use crate::gic::{FakeIrqSink, IrqEvent};
use crate::layout::{
    GICM_DOORBELL_IPA, INTID_PCIE_INTA, MSI_INTID_BASE, PCIE_MMIO32_BASE, PCIE_MMIO64_BASE, RAM_BASE,
    host_page_size,
};
use crate::mem::{FakeStage2Mapper, GuestMemory};
use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBdf, PciBus, PciDevice};
use crate::pci::ecam::PciEcamDevice;

/// Receive one 32-byte wire frame plus optional `SCM_RIGHTS` FD (identical to `pvg-host`).
fn recv_msg_with_fd(stream: &mut UnixStream) -> io::Result<(PvgFwdMessage, Option<OwnedFd>)> {
    let mut buf = [0u8; PVG_FWD_MESSAGE_BYTES];
    let mut control = [0u64; 8];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: PVG_FWD_MESSAGE_BYTES };
    // SAFETY: zero-initialized msghdr populated with live buffers.
    let mut hdr: libc::msghdr = unsafe { mem::zeroed() };
    hdr.msg_iov = &raw mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = control.as_mut_ptr().cast();
    hdr.msg_controllen = mem::size_of_val(&control) as _;

    let got = loop {
        // SAFETY: valid socket fd and live buffers.
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut hdr, 0) };
        if n >= 0 {
            break n as usize;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    if got == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    let mut fd = None;
    // SAFETY: kernel populated control buffer bounded by msg_controllen.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const hdr) };
    while !cmsg.is_null() {
        // SAFETY: valid cmsg pointer inside control buffer.
        let (lvl, ty, len) = unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type, (*cmsg).cmsg_len as usize) };
        // SAFETY: pure size calculation.
        let min_len = unsafe { libc::CMSG_LEN(mem::size_of::<libc::c_int>() as u32) } as usize;
        if lvl == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS && len >= min_len {
            // SAFETY: reading received fd from SCM_RIGHTS payload.
            let raw = unsafe { ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>()) };
            // SAFETY: newly received descriptor owned exclusively by us.
            fd = fd.or(Some(unsafe { OwnedFd::from_raw_fd(raw) }));
        }
        // SAFETY: walking control buffer.
        cmsg = unsafe { libc::CMSG_NXTHDR(&raw const hdr, cmsg) };
    }
    if got < PVG_FWD_MESSAGE_BYTES {
        stream.read_exact(&mut buf[got..])?;
    }
    Ok((PvgFwdMessage::from_wire(&buf), fd))
}

#[test]
fn pvg_fwd_kosm_only_full_wire_protocol_hostmem_clock_early_fb_msi_and_rom() {
    let ram_size = 1280 * 800 * 4;
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, ram_size).unwrap());
    // Write a canary pattern in Guest RAM to verify SCM_RIGHTS shared FD parity!
    mem.write_u64_le(RAM_BASE + 0x100, 0x1122_3344_5566_7788).unwrap();

    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let clock_val = Arc::new(AtomicU64::new(0x0000_1234_5678_9abc));
    let clock_cb_val = Arc::clone(&clock_val);

    let (vmm_sock, mut host_sock) = UnixStream::pair().unwrap();

    // Build a synthetic `kosmfb.rom` Option ROM image.
    let mut rom_bytes = vec![0u8; 512];
    rom_bytes[0] = 0x55;
    rom_bytes[1] = 0xaa;
    rom_bytes[0x20..0x26].copy_from_slice(b"KOSMFB");

    let mut cfg = PvgFwdConfig::kosm_only(PathBuf::from("/unused"));
    cfg.hostmem_size = PVG_FWD_HOSTMEM_MIN; // 256 MiB lazy anonymous shared memory
    cfg.rom_bytes = Some(rom_bytes);

    // Spawn mock `guesthouse-pvg-host` handshake & message recorder.
    let host_thread = thread::spawn(move || {
        // 1. Expect HELLO.
        let (hello, fd) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(hello.kind, PVG_FWD_HELLO);
        assert_eq!(hello.arg, PVG_FWD_PROTOCOL);
        assert_eq!(hello.a, 1);
        assert!(fd.is_none());

        // 2. Expect RANGE with Guest RAM SCM_RIGHTS fd; mmap & verify canary byte parity!
        let (range, ram_fd) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(range.kind, PVG_FWD_RANGE);
        assert_eq!(range.a, RAM_BASE);
        assert_eq!(range.b, ram_size as u64);
        assert_eq!(range.c, 0);
        let ram_fd = ram_fd.expect("RANGE must attach Guest RAM fd");
        // SAFETY: mapping received Guest RAM fd for byte-parity verification.
        let mapped = unsafe {
            libc::mmap(ptr::null_mut(), ram_size, libc::PROT_READ, libc::MAP_SHARED, ram_fd.as_raw_fd(), 0)
        };
        assert_ne!(mapped, libc::MAP_FAILED);
        // SAFETY: offset 0x100 is within mapped ram_size.
        let canary = unsafe { ptr::read_unaligned(mapped.cast::<u8>().add(0x100).cast::<u64>()) };
        assert_eq!(u64::from_le(canary), 0x1122_3344_5566_7788);
        // SAFETY: unmapping the test mapping.
        unsafe { libc::munmap(mapped, ram_size) };

        // 3. Send READY (kosm_only + kosm + hostmem, 1280x800 early FB mode).
        let ready = PvgFwdMessage {
            kind: PVG_FWD_READY,
            arg: 0,
            a: 1280u64 | (800u64 << 32),
            b: 0,
            c: PVG_FWD_KOSM_READY_BIT | PVG_FWD_KOSM_ONLY_BIT | PVG_FWD_KOSM_HOSTMEM_BIT,
        };
        send_msg_raw(&host_sock, ready, None).unwrap();

        // 4. Expect DOORBELL with pipe read fd.
        let (db_msg, db_fd) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(db_msg.kind, PVG_FWD_DOORBELL);
        let db_fd = db_fd.expect("DOORBELL must attach pipe read fd");

        // 5. Expect HOSTMEM with 256 MiB SHM fd.
        let (hm_msg, hm_fd) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(hm_msg.kind, PVG_FWD_HOSTMEM);
        assert_eq!(hm_msg.a, PVG_FWD_HOSTMEM_MIN);
        let hm_fd = hm_fd.expect("HOSTMEM must attach shm fd");

        // 6. Expect initial CLOCK message.
        let (clk0, _) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(clk0.kind, PVG_FWD_CLOCK);
        assert_eq!(clk0.a, 0x0000_1234_5678_9abc);

        (host_sock, db_fd, hm_fd)
    });

    let dev = Arc::new(
        PvgFwdPci::from_stream(
            vmm_sock,
            cfg,
            mem.clone(),
            irq.clone(),
            stage2.clone(),
            Arc::new(move || clock_cb_val.load(Ordering::Acquire)),
        )
        .unwrap(),
    );
    let (mut host_sock, db_fd, _hm_fd) = host_thread.join().unwrap();

    // Register on PciBus and verify PCI identity & Option ROM & BARs.
    let bus = Arc::new(PciBus::new());
    let bdf = PciBdf::new(0, 0x10, 0);
    bus.add_device(dev.clone()).unwrap();
    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();
    let mmio64 = bus.mmio64_device();

    // PCI Vendor/Device = 1af4:10f1, Class = 03:80:00.
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(bdf, 0x00), 4), 0x10f1_1af4);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(bdf, 0x08), 4) >> 8, 0x038000);

    // Enable MEMORY decoding -> BAR 2 hostmem mapped in Stage-2 + HOSTMEM_GPA sent!
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    let bar2_ipa = bus.mapped_bar_ipa(bdf, PVG_FWD_BAR_HOSTMEM).expect("BAR 2 mapped");
    let bar4_ipa = bus.mapped_bar_ipa(bdf, PVG_FWD_BAR_KOSM).expect("BAR 4 mapped");
    assert_eq!(stage2.mappings().len(), 1);
    assert_eq!(stage2.mappings()[0].1, bar2_ipa);
    assert_eq!(stage2.mappings()[0].2, PVG_FWD_HOSTMEM_MIN as usize);

    let (hm_gpa_msg, _) = recv_msg_with_fd(&mut host_sock).unwrap();
    assert_eq!(hm_gpa_msg.kind, PVG_FWD_HOSTMEM_GPA);
    assert_eq!(hm_gpa_msg.a, bar2_ipa);
    assert_eq!(hm_gpa_msg.b, PVG_FWD_HOSTMEM_MIN);

    // Enable Option ROM BAR 0x30 and verify `kosmfb.rom` readback!
    let rom_base = (ecam.read(PciEcamDevice::encode_offset(bdf, 0x30), 4) as u32) & !1;
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x30), 4, u64::from(rom_base | 1));
    let rom_rel = u64::from(rom_base) - PCIE_MMIO32_BASE;
    assert_eq!(mmio32.read(rom_rel, 2), 0xaa55);
    assert_eq!(mmio32.read(rom_rel + 0x20, 4), u64::from(u32::from_le_bytes(*b"KOSM")));

    // Helper to read/write BAR 4 (allocated in MMIO32 since non-prefetchable).
    let bar4_read = |off: u64, sz: usize| {
        if bar4_ipa >= PCIE_MMIO64_BASE {
            mmio64.read(bar4_ipa - PCIE_MMIO64_BASE + off, sz)
        } else {
            mmio32.read(bar4_ipa - PCIE_MMIO32_BASE + off, sz)
        }
    };
    let bar4_write = |off: u64, sz: usize, val: u64| {
        if bar4_ipa >= PCIE_MMIO64_BASE {
            mmio64.write(bar4_ipa - PCIE_MMIO64_BASE + off, sz, val);
        } else {
            mmio32.write(bar4_ipa - PCIE_MMIO32_BASE + off, sz, val);
        }
    };

    // Verify Kosmodrom ID, STATUS, HOSTMEM_SIZE registers in BAR 4 Page 1.
    assert_eq!(bar4_read(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_ID, 4), u64::from(PVG_FWD_KOSM_ID_VALUE));
    assert_eq!(bar4_read(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_STATUS, 4), u64::from(PVG_FWD_KOSM_STATUS_READY));
    assert_eq!(bar4_read(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_HOSTMEM_SIZE, 8), PVG_FWD_HOSTMEM_MIN);

    // Ring BAR 4 Page 0 doorbell -> verify byte arrives on pipe read fd immediately!
    bar4_write(0, 4, 1);
    let mut db_byte = [0u8; 4];
    // SAFETY: reading from valid non-blocking pipe read end.
    let db_n = unsafe { libc::read(db_fd.as_raw_fd(), db_byte.as_mut_ptr().cast(), db_byte.len()) };
    assert_eq!(db_n, 1);

    // Exercise Early Framebuffer (kosmfb GOP) registers at BAR 4 + 0x4100..0x4120.
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_ON, 4, 1);
    assert_eq!(bar4_read(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_COUNT, 4), 1);
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_SELECT, 4, 0);
    let mode_word = bar4_read(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_SIZE, 4) as u32;
    assert_eq!(mode_word, (800 << 16) | 1280);
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_DEPTH, 4, 32);
    // Both the pixels and the whole advertised length must fit. The valid
    // framebuffer below ends exactly at the end of RAM.
    for (gpa, len) in [
        (RAM_BASE - PVG_FWD_KOSM_PAGE, ram_size as u64),
        (RAM_BASE + PVG_FWD_KOSM_PAGE, ram_size as u64),
        (RAM_BASE, ram_size as u64 + 1),
    ] {
        bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_PAGE, 4, gpa >> 14);
        bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_LENGTH, 4, len);
        bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_MODE, 4, u64::from(mode_word));
        assert!(!dev.regs.lock().unwrap().fb_shown);
    }
    assert_no_ipc(&mut host_sock);
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_PAGE, 4, RAM_BASE >> 14);
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_LENGTH, 4, 1280 * 800 * 4);
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_FB_MODE, 4, u64::from(mode_word));

    let (fb_msg, _) = recv_msg_with_fd(&mut host_sock).unwrap();
    assert_eq!(fb_msg.kind, PVG_FWD_EARLY_FB);
    assert_eq!(fb_msg.a, RAM_BASE);
    assert_eq!(fb_msg.b, 1280u64 | (800u64 << 32));
    assert_eq!(fb_msg.c, 1280 * 800 * 4);

    // Exercise BAR 2 Hostmem discard via DISCARD_OFF / DISCARD_LEN (32-bit split & 64-bit).
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DISCARD_OFF, 8, host_page_size() as u64);
    assert_eq!(bar4_read(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DISCARD_OFF, 8), host_page_size() as u64);
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DISCARD_LEN, 8, (2 * host_page_size()) as u64);

    // Write KBLOCK / KBLOCK_SIZE / DEVPAGE / SETUP -> sends CLOCK, HOSTMEM_GPA, SETUP_KOSM!
    let kblock_gpa = RAM_BASE + 0x4000;
    let devpage_gpa = RAM_BASE + 0x8000;
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_KBLOCK, 8, kblock_gpa);
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_KBLOCK_SIZE, 8, 0x10000);
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DEVPAGE, 8, devpage_gpa);
    bar4_write(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_SETUP, 4, 1);

    let (clk1, _) = recv_msg_with_fd(&mut host_sock).unwrap();
    assert_eq!(clk1.kind, PVG_FWD_CLOCK);
    assert_eq!(clk1.a, 0x0000_1234_5678_9abc);
    let (gpa1, _) = recv_msg_with_fd(&mut host_sock).unwrap();
    assert_eq!(gpa1.kind, PVG_FWD_HOSTMEM_GPA);
    assert_eq!(gpa1.a, bar2_ipa);
    let (setup_msg, _) = recv_msg_with_fd(&mut host_sock).unwrap();
    assert_eq!(setup_msg.kind, PVG_FWD_SETUP_KOSM);
    assert_eq!(setup_msg.a, kblock_gpa);
    assert_eq!(setup_msg.b, devpage_gpa);
    assert_eq!(setup_msg.c, 0x10000);
    assert_eq!(
        bar4_read(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_STATUS, 4),
        u64::from(PVG_FWD_KOSM_STATUS_READY | PVG_FWD_KOSM_STATUS_SET)
    );

    // Patch 0033: VM stop/cont resends PVG_FWD_CLOCK with updated vtimer_offset!
    clock_val.store(0x0000_9999_8888_7777, Ordering::Release);
    dev.vm_state_change(false); // stop does not send
    dev.vm_state_change(true); // resume sends new CLOCK offset!
    let (clk_resume, _) = recv_msg_with_fd(&mut host_sock).unwrap();
    assert_eq!(clk_resume.kind, PVG_FWD_CLOCK);
    assert_eq!(clk_resume.a, 0x0000_9999_8888_7777);

    // Configure PCI MSI (4 vectors, MME = 2) and send PVG_FWD_INTERRUPT vector 2 from helper!
    ecam.write(PciEcamDevice::encode_offset(bdf, MSI_CAP_OFFSET + 0x04), 4, GICM_DOORBELL_IPA);
    ecam.write(PciEcamDevice::encode_offset(bdf, MSI_CAP_OFFSET + 0x08), 4, 0);
    ecam.write(PciEcamDevice::encode_offset(bdf, MSI_CAP_OFFSET + 0x0c), 2, u64::from(MSI_INTID_BASE));
    ecam.write(
        PciEcamDevice::encode_offset(bdf, MSI_CAP_OFFSET + 0x02),
        2,
        0x0021, // MSI Enable (1) | MME=2 (4 vectors)
    );

    send_msg_raw(
        &host_sock,
        PvgFwdMessage { kind: PVG_FWD_INTERRUPT, arg: PVG_FWD_KOSM_VECTOR, ..Default::default() },
        None,
    )
    .unwrap();

    // Wait briefly for `pvg-fwd-rx` thread to deliver lock-free MSI vector 2.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while Instant::now() < deadline {
        events = irq.take_events();
        if !events.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        events,
        vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + PVG_FWD_KOSM_VECTOR }]
    );

    // Closing helper socket sets GONE status, writes HELPER_GONE into devpage+12, and raises vector 2!
    drop(host_sock);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !dev.is_gone() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(dev.is_gone());
    assert_eq!(mem.read_u32_le(devpage_gpa + PVG_FWD_KOSM_HELPER_STATE_OFF), Some(PVG_FWD_KOSM_HELPER_GONE));
    assert_ne!(
        bar4_read(PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_STATUS, 4) & u64::from(PVG_FWD_KOSM_STATUS_GONE),
        0
    );

    // Reset unmaps BAR 2 from Stage-2 cleanly.
    bus.reset_all();
    assert!(stage2.mappings().is_empty());
}

#[test]
fn pvg_fwd_full_mode_synchronous_bar0_mmio_and_reset_roundtrip() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, (64 * 1024).max(4 * host_page_size())).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let (vmm_sock, mut host_sock) = UnixStream::pair().unwrap();

    let cfg = PvgFwdConfig {
        bdf: PciBdf::new(0, 0x10, 0),
        socket_path: PathBuf::from("/unused"),
        kosm_only: false,
        hostmem_size: 0,
        rom_path: None,
        rom_bytes: None,
        connect_timeout: Duration::from_secs(1),
        max_ipa_bits: 40,
    };

    let host_thread = thread::spawn(move || {
        let (hello, _) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(hello.kind, PVG_FWD_HELLO);
        let (range, ram_fd) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(range.kind, PVG_FWD_RANGE);
        assert!(ram_fd.is_some());

        // READY with 64 KiB BAR 0 and 16 KiB BAR 2, no Kosmodrom.
        send_msg_raw(
            &host_sock,
            PvgFwdMessage { kind: PVG_FWD_READY, arg: 0, a: 0x1_0000, b: 0x4000, c: 0 },
            None,
        )
        .unwrap();

        // Serve one BAR 0 read, one BAR 0 write, and one RESET synchronously.
        let (rd, _) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(rd.kind, PVG_FWD_READ);
        assert_eq!(rd.arg, u32::from(PVG_FWD_BAR_DEVICE) | (4 << 8));
        assert_eq!(rd.a, 0x1200);
        send_msg_raw(
            &host_sock,
            PvgFwdMessage { kind: PVG_FWD_REPLY, b: 0xcafe_babe, ..Default::default() },
            None,
        )
        .unwrap();

        let (wr, _) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(wr.kind, PVG_FWD_WRITE);
        assert_eq!(wr.arg, u32::from(PVG_FWD_BAR_DEVICE) | (4 << 8));
        assert_eq!(wr.a, 0x1204);
        assert_eq!(wr.b, 0x42);
        send_msg_raw(&host_sock, PvgFwdMessage { kind: PVG_FWD_REPLY, b: 0, ..Default::default() }, None)
            .unwrap();

        let (rst, _) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(rst.kind, PVG_FWD_RESET);
        send_msg_raw(&host_sock, PvgFwdMessage { kind: PVG_FWD_REPLY, b: 0, ..Default::default() }, None)
            .unwrap();
    });

    let dev = Arc::new(PvgFwdPci::from_stream(vmm_sock, cfg, mem, irq, stage2, Arc::new(|| 0)).unwrap());
    let bus = Arc::new(PciBus::new());
    let bdf = PciBdf::new(0, 0x10, 0);
    bus.add_device(dev).unwrap();
    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();

    // Non-kosm-only PCI ID = 106b:eeee.
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(bdf, 0x00), 4), 0xeeee_106b);
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    let bar0_rel = bus.mapped_bar_ipa(bdf, PVG_FWD_BAR_DEVICE).unwrap() - PCIE_MMIO32_BASE;

    assert_eq!(mmio32.read(bar0_rel + 0x1200, 4), 0xcafe_babe);
    mmio32.write(bar0_rel + 0x1204, 4, 0x42);

    bus.reset_all();
    host_thread.join().unwrap();
}

#[test]
fn pvg_fwd_connect_retries_until_socket_appears_loads_rom_file_and_falls_back_to_intx() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock_path = dir.path().join("host.sock");
    let rom_path = dir.path().join("kosmfb.rom");
    let mut rom_data = vec![0u8; 4096];
    rom_data[0] = 0x55;
    rom_data[1] = 0xaa;
    rom_data[0x10..0x18].copy_from_slice(&0x0123_4567_89ab_cdefu64.to_le_bytes());
    std::fs::write(&rom_path, &rom_data).unwrap();

    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, (64 * 1024).max(4 * host_page_size())).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());

    let bind_path = sock_path.clone();
    let server = thread::spawn(move || {
        // Delay binding slightly to exercise `PvgFwdPci::connect` retry/backoff.
        thread::sleep(Duration::from_millis(50));
        let listener = std::os::unix::net::UnixListener::bind(&bind_path).unwrap();
        let (mut stream, _) = listener.accept().unwrap();

        let (hello, _) = recv_msg_with_fd(&mut stream).unwrap();
        assert_eq!(hello.kind, PVG_FWD_HELLO);
        let (range, ram_fd) = recv_msg_with_fd(&mut stream).unwrap();
        assert_eq!(range.kind, PVG_FWD_RANGE);
        assert!(ram_fd.is_some());

        send_msg_raw(
            &stream,
            PvgFwdMessage {
                kind: PVG_FWD_READY,
                arg: 0,
                a: 0,
                b: 0,
                c: PVG_FWD_KOSM_READY_BIT | PVG_FWD_KOSM_ONLY_BIT,
            },
            None,
        )
        .unwrap();

        let (db, db_fd) = recv_msg_with_fd(&mut stream).unwrap();
        assert_eq!(db.kind, PVG_FWD_DOORBELL);
        assert!(db_fd.is_some());
        let (clk, _) = recv_msg_with_fd(&mut stream).unwrap();
        assert_eq!(clk.kind, PVG_FWD_CLOCK);

        // Send an interrupt while MSI is disabled -> device must fall back to legacy INTx!
        send_msg_raw(
            &stream,
            PvgFwdMessage { kind: PVG_FWD_INTERRUPT, arg: PVG_FWD_KOSM_VECTOR, ..Default::default() },
            None,
        )
        .unwrap();

        // Keep socket alive until VMM drops the device.
        let _ = recv_msg_with_fd(&mut stream);
    });

    let mut cfg = PvgFwdConfig::kosm_only(sock_path);
    cfg.rom_path = Some(rom_path);
    cfg.connect_timeout = Duration::from_secs(2);

    let dev = Arc::new(PvgFwdPci::connect(cfg, mem, irq.clone(), stage2, Arc::new(|| 0)).unwrap());
    assert_eq!(dev.rom_size(), 4096);
    assert_eq!(dev.rom_read(0, 2), 0xaa55);
    assert_eq!(dev.rom_read(0x10, 8), 0x0123_4567_89ab_cdef);

    // Expect legacy INTx SPI pulse on INTID_PCIE_INTA + (0x10 % 4) = 36.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while Instant::now() < deadline {
        events = irq.take_events();
        if !events.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        events,
        vec![
            IrqEvent::Spi { intid: INTID_PCIE_INTA, level: true },
            IrqEvent::Spi { intid: INTID_PCIE_INTA, level: false },
        ]
    );

    drop(dev);
    server.join().unwrap();
}

#[test]
fn t_teardown_1_unresponsive_pvg_fwd_peer_times_out_and_tears_down_cleanly() {
    // Part A: unresponsive peer during synchronous BAR0 RPC returns within bounded timeout
    // and marks helper gone instead of hanging the vCPU indefinitely.
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, (64 * 1024).max(4 * host_page_size())).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let (vmm_sock, mut host_sock) = UnixStream::pair().unwrap();

    let cfg = PvgFwdConfig {
        bdf: PciBdf::new(0, 0x10, 0),
        socket_path: PathBuf::from("/unused"),
        kosm_only: false,
        hostmem_size: 0,
        rom_path: None,
        rom_bytes: None,
        connect_timeout: Duration::from_secs(1),
        max_ipa_bits: 40,
    };

    let host_handshake = thread::spawn(move || {
        assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, PVG_FWD_HELLO);
        assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, PVG_FWD_RANGE);
        send_msg_raw(
            &host_sock,
            PvgFwdMessage { kind: PVG_FWD_READY, arg: 0, a: 0x1_0000, b: 0x4000, c: 0 },
            None,
        )
        .unwrap();
        // Keep `host_sock` open without ever answering RPCs!
        host_sock
    });

    let dev = PvgFwdPci::from_stream_with_rpc_timeout(
        vmm_sock,
        cfg,
        mem.clone(),
        irq.clone(),
        stage2.clone(),
        Arc::new(|| 0),
        Duration::from_millis(120),
    )
    .unwrap();
    let _stuck_peer = host_handshake.join().unwrap();

    let t0 = Instant::now();
    let val = dev.bar_read(PVG_FWD_BAR_DEVICE, 0x100, 4);
    let elapsed = t0.elapsed();
    assert_eq!(val, 0);
    assert!(dev.is_gone(), "timed-out RPC must mark helper gone");
    assert!(elapsed < Duration::from_secs(1), "RPC did not return within bounded timeout: {elapsed:?}");

    let t_drop = Instant::now();
    drop(dev);
    assert!(t_drop.elapsed() < Duration::from_secs(1), "Drop hung on unresponsive peer");

    // Part B: teardown with `begin_shutdown()` + `reset()` + `defer_socket_close_for_exit()`
    // skips blocking `PVG_FWD_RESET` and joins `pvg-fwd-rx` cleanly while peer stays open!
    let (vmm_sock2, mut host_sock2) = UnixStream::pair().unwrap();
    let host_handshake2 = thread::spawn(move || {
        assert_eq!(recv_msg_with_fd(&mut host_sock2).unwrap().0.kind, PVG_FWD_HELLO);
        assert_eq!(recv_msg_with_fd(&mut host_sock2).unwrap().0.kind, PVG_FWD_RANGE);
        send_msg_raw(
            &host_sock2,
            PvgFwdMessage {
                kind: PVG_FWD_READY,
                arg: 0,
                a: 0,
                b: 0,
                c: PVG_FWD_KOSM_READY_BIT | PVG_FWD_KOSM_ONLY_BIT,
            },
            None,
        )
        .unwrap();
        assert_eq!(recv_msg_with_fd(&mut host_sock2).unwrap().0.kind, PVG_FWD_DOORBELL);
        assert_eq!(recv_msg_with_fd(&mut host_sock2).unwrap().0.kind, PVG_FWD_CLOCK);
        // Never send another byte and keep `host_sock2` open across VMM teardown!
        host_sock2
    });

    let dev2 = PvgFwdPci::from_stream_with_rpc_timeout(
        vmm_sock2,
        PvgFwdConfig::kosm_only(PathBuf::from("/unused")),
        mem,
        irq,
        stage2,
        Arc::new(|| 0),
        Duration::from_secs(5),
    )
    .unwrap();
    let _stuck_peer2 = host_handshake2.join().unwrap();

    let t_teardown = Instant::now();
    dev2.begin_shutdown();
    dev2.reset();
    let hold_sock = dev2.defer_socket_close_for_exit();
    assert!(hold_sock.is_some());
    drop(dev2);
    assert!(
        t_teardown.elapsed() < Duration::from_millis(500),
        "teardown with defer_socket_close must not hang on unresponsive peer: {:?}",
        t_teardown.elapsed()
    );
    drop(hold_sock);
}

#[test]
fn pvg_fwd_doorbell_coalesces_when_helper_awake_and_wakes_when_sleeping() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, (64 * 1024).max(4 * host_page_size())).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let (vmm_sock, mut host_sock) = UnixStream::pair().unwrap();

    let host = thread::spawn(move || {
        assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, PVG_FWD_HELLO);
        assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, PVG_FWD_RANGE);
        send_msg_raw(
            &host_sock,
            PvgFwdMessage {
                kind: PVG_FWD_READY,
                c: PVG_FWD_KOSM_READY_BIT | PVG_FWD_KOSM_ONLY_BIT,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let (db_msg, db_fd) = recv_msg_with_fd(&mut host_sock).unwrap();
        assert_eq!(db_msg.kind, PVG_FWD_DOORBELL);
        assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, PVG_FWD_CLOCK);
        (host_sock, db_fd.unwrap())
    });

    let dev = PvgFwdPci::from_stream(
        vmm_sock,
        PvgFwdConfig::kosm_only(PathBuf::from("/unused")),
        mem.clone(),
        irq,
        stage2,
        Arc::new(|| 0),
    )
    .unwrap();
    let (mut host_sock, db_fd) = host.join().unwrap();

    let devpage_gpa = RAM_BASE + 2 * host_page_size() as u64;
    dev.bar_write(
        PVG_FWD_BAR_KOSM,
        PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_KBLOCK,
        8,
        RAM_BASE + host_page_size() as u64,
    );
    dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_KBLOCK_SIZE, 8, 0x4000);
    dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DEVPAGE, 8, devpage_gpa);
    dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_SETUP, 4, 1);
    assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, PVG_FWD_CLOCK);
    assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, PVG_FWD_SETUP_KOSM);

    // Publish live Kosmodrom device page with `helper_sleeping = 0` (helper awake/spinning).
    mem.write_u32_le(devpage_gpa, PVG_FWD_KOSM_MAGIC).unwrap();
    mem.write_u32_le(devpage_gpa + PVG_FWD_KOSM_SLEEPING_OFF, 0).unwrap();

    // 100 doorbell writes while helper is awake must emit 0 pipe bytes!
    for _ in 0..100 {
        dev.bar_write(PVG_FWD_BAR_KOSM, 0, 4, 1);
    }
    let mut buf = [0u8; 16];
    let n_awake = unsafe { libc::read(db_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    assert!(n_awake < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN));

    // When helper sets `helper_sleeping = 1`, doorbell write MUST deliver wake byte immediately.
    mem.write_u32_le(devpage_gpa + PVG_FWD_KOSM_SLEEPING_OFF, 1).unwrap();
    dev.bar_write(PVG_FWD_BAR_KOSM, 0, 4, 1);
    let n_sleep = unsafe { libc::read(db_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    assert_eq!(n_sleep, 1);
}

/// A Stage-2 whose map and unmap can be told to fail.
#[derive(Default)]
struct BrokenStage2 {
    inner: FakeStage2Mapper,
    map_fails: AtomicBool,
    unmap_fails: AtomicBool,
}

impl BrokenStage2 {
    /// The addresses at which something is mapped.
    fn at(&self) -> Vec<u64> {
        self.inner.mappings().iter().map(|mapping| mapping.1).collect()
    }
}

impl Stage2Mapper for BrokenStage2 {
    fn map(&self, host_ptr: *mut u8, ipa: u64, size: usize, writable: bool) -> Result<(), VmmError> {
        if self.map_fails.load(Ordering::Relaxed) {
            return Err(VmmError::NoResources);
        }
        self.inner.map(host_ptr, ipa, size, writable)
    }
    fn unmap(&self, ipa: u64, size: usize) -> Result<(), VmmError> {
        if self.unmap_fails.load(Ordering::Relaxed) {
            return Err(VmmError::NoResources);
        }
        self.inner.unmap(ipa, size)
    }
}

/// A device with hostmem on `stage2`, and the helper's end of its socket after the handshake.
fn hostmem_device(stage2: &Arc<BrokenStage2>) -> (PvgFwdPci, UnixStream) {
    hostmem_device_with_clock(stage2, Arc::new(|| 0))
}

fn hostmem_device_with_clock(stage2: &Arc<BrokenStage2>, clock: ClockOffsetFn) -> (PvgFwdPci, UnixStream) {
    let ram_size = (4 * PVG_FWD_KOSM_PAGE as usize).max(4 * host_page_size());
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, ram_size).unwrap());
    let (vmm_sock, mut host_sock) = UnixStream::pair().unwrap();
    let helper = thread::spawn(move || {
        for kind in [PVG_FWD_HELLO, PVG_FWD_RANGE] {
            assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, kind);
        }
        let c = PVG_FWD_KOSM_READY_BIT | PVG_FWD_KOSM_ONLY_BIT | PVG_FWD_KOSM_HOSTMEM_BIT;
        send_msg_raw(&host_sock, PvgFwdMessage { kind: PVG_FWD_READY, c, ..Default::default() }, None)
            .unwrap();
        for kind in [PVG_FWD_DOORBELL, PVG_FWD_HOSTMEM, PVG_FWD_CLOCK] {
            assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, kind);
        }
        host_sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        host_sock
    });
    let mut cfg = PvgFwdConfig::kosm_only(PathBuf::from("/unused"));
    cfg.hostmem_size = PVG_FWD_HOSTMEM_MIN;
    let irq = Arc::new(FakeIrqSink::new());
    let dev = PvgFwdPci::from_stream(vmm_sock, cfg, mem, irq, stage2.clone(), clock).unwrap();
    (dev, helper.join().unwrap())
}

const HOSTMEM_A: u64 = PCIE_MMIO64_BASE;
const HOSTMEM_B: u64 = PCIE_MMIO64_BASE + PVG_FWD_HOSTMEM_MIN;

/// The next address that the helper is told BAR 2 has.
fn told_gpa(helper: &mut UnixStream) -> u64 {
    let msg = recv_msg_with_fd(helper).unwrap().0;
    assert_eq!(msg.kind, PVG_FWD_HOSTMEM_GPA);
    msg.a
}

#[test]
fn hostmem_that_stage2_does_not_let_go_of_is_not_mapped_twice() {
    let stage2 = Arc::new(BrokenStage2::default());
    let (dev, mut helper) = hostmem_device(&stage2);
    dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_A);
    assert_eq!(told_gpa(&mut helper), HOSTMEM_A);

    // The guest moves the BAR, but the old mapping stays.
    stage2.unmap_fails.store(true, Ordering::Relaxed);
    assert!(!dev.on_bar_unmapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_A));
    assert_eq!(told_gpa(&mut helper), 0);
    assert!(!dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_B));
    assert_eq!(stage2.at(), [HOSTMEM_A]);
    assert_eq!(dev.regs.lock().unwrap().mapped_bar2_ipa, Some(HOSTMEM_A));

    // Back where the mapping still is, it works without a new one.
    assert!(dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_A));
    assert_eq!(told_gpa(&mut helper), HOSTMEM_A);

    // Without an unmap callback before it, a move that fails tells the helper too.
    dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_B);
    assert_eq!(told_gpa(&mut helper), 0);
    assert_eq!(stage2.at(), [HOSTMEM_A]);

    // The next move makes up for the failed unmap.
    stage2.unmap_fails.store(false, Ordering::Relaxed);
    dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_B);
    assert_eq!(told_gpa(&mut helper), HOSTMEM_B);
    assert_eq!(stage2.at(), [HOSTMEM_B]);
}

#[test]
fn the_helper_is_told_when_hostmem_could_not_be_mapped_again() {
    let stage2 = Arc::new(BrokenStage2::default());
    let (dev, mut helper) = hostmem_device(&stage2);
    dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_A);
    assert_eq!(told_gpa(&mut helper), HOSTMEM_A);

    stage2.map_fails.store(true, Ordering::Relaxed);
    assert!(!dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_B));
    assert_eq!(told_gpa(&mut helper), 0);
    assert!(stage2.at().is_empty());
    {
        let regs = dev.regs.lock().unwrap();
        assert_eq!((regs.hostmem_gpa, regs.mapped_bar2_ipa), (0, None));
    }

    stage2.map_fails.store(false, Ordering::Relaxed);
    assert!(dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_B));
    // No second 0 came in between.
    assert_eq!(told_gpa(&mut helper), HOSTMEM_B);
}

#[test]
fn hostmem_outlives_the_device_when_stage2_still_has_it() {
    let stage2 = Arc::new(BrokenStage2::default());
    let (dev, _helper) = hostmem_device(&stage2);
    dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_A);
    let ptr = dev.hostmem.as_ref().unwrap().host_ptr();
    stage2.unmap_fails.store(true, Ordering::Relaxed);
    drop(dev);
    assert_eq!(stage2.at(), [HOSTMEM_A]);

    // SAFETY: msync only looks the range up, and says ENOMEM if it isn't mapped.
    assert_eq!(unsafe { libc::msync(ptr.cast(), host_page_size(), libc::MS_ASYNC) }, 0);
    // SAFETY: the device leaked this mapping, which nobody else knows of. It's given back here.
    assert_eq!(unsafe { libc::munmap(ptr.cast(), PVG_FWD_HOSTMEM_MIN as usize) }, 0);
}

#[test]
fn hostmem_on_a_bus_keeps_its_place_or_gets_another_try_when_stage2_fails() {
    let stage2 = Arc::new(BrokenStage2::default());
    let (dev, mut helper) = hostmem_device(&stage2);
    let bdf = dev.bdf();
    let bus = PciBus::new();
    bus.add_device(Arc::new(dev)).unwrap();
    let place = |ipa: u64| {
        bus.config_write(bdf, 0x04, 2, 0);
        bus.config_write(bdf, 0x18, 4, ipa & 0xffff_ffff);
        bus.config_write(bdf, 0x1c, 4, ipa >> 32);
        bus.config_write(bdf, 0x04, 2, u64::from(PCI_COMMAND_MEMORY));
    };
    let at = || bus.mapped_bar_ipa(bdf, PVG_FWD_BAR_HOSTMEM);
    place(HOSTMEM_A);
    assert_eq!(told_gpa(&mut helper), HOSTMEM_A);

    stage2.unmap_fails.store(true, Ordering::Relaxed);
    place(HOSTMEM_B);
    assert_eq!(told_gpa(&mut helper), 0);
    assert_eq!((at(), stage2.at()), (Some(HOSTMEM_A), vec![HOSTMEM_A]));
    place(HOSTMEM_A);
    assert_eq!(told_gpa(&mut helper), HOSTMEM_A);

    stage2.unmap_fails.store(false, Ordering::Relaxed);
    stage2.map_fails.store(true, Ordering::Relaxed);
    place(HOSTMEM_B);
    assert_eq!(told_gpa(&mut helper), 0);
    assert_eq!((at(), stage2.at()), (None, vec![]));
    // The same address again.
    stage2.map_fails.store(false, Ordering::Relaxed);
    bus.config_write(bdf, 0x1c, 4, HOSTMEM_B >> 32);
    assert_eq!(told_gpa(&mut helper), HOSTMEM_B);
    assert_eq!((at(), stage2.at()), (Some(HOSTMEM_B), vec![HOSTMEM_B]));
}

fn assert_no_ipc(helper: &mut UnixStream) {
    helper.set_nonblocking(true).unwrap();
    assert_eq!(helper.read(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    helper.set_nonblocking(false).unwrap();
}

fn write_setup(dev: &PvgFwdPci, kblock: u64, len: u64, devpage: u64) {
    for (reg, value) in
        [(PVG_FWD_KOSM_KBLOCK, kblock), (PVG_FWD_KOSM_KBLOCK_SIZE, len), (PVG_FWD_KOSM_DEVPAGE, devpage)]
    {
        dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + reg, 8, value);
    }
    dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_SETUP, 4, 1);
}

fn set_up_kosm(dev: &PvgFwdPci) {
    write_setup(dev, RAM_BASE, PVG_FWD_KOSM_PAGE, RAM_BASE + PVG_FWD_KOSM_PAGE);
}

#[test]
fn invalid_kosm_setup_neither_sends_ipc_nor_publishes_a_device_page() {
    let (dev, mut helper) = hostmem_device(&Arc::new(BrokenStage2::default()));
    let end = RAM_BASE + dev.shared.mem.size() as u64;
    let page = end - PVG_FWD_KOSM_PAGE;
    for (gpa, len, devpage) in [
        (RAM_BASE, 0, page),
        (RAM_BASE - 1, 1, page),
        (end - 1, 2, page),
        (RAM_BASE, u64::MAX, page),
        (u64::MAX - 1, 4, page),
        (RAM_BASE, 1, RAM_BASE - 1),
        (RAM_BASE, 1, page + 1),
        (RAM_BASE, 1, u64::MAX),
    ] {
        write_setup(&dev, gpa, len, devpage);
        assert!(!dev.shared.kosm_set.load(Ordering::Acquire));
        assert_eq!(dev.shared.devpage_gpa.load(Ordering::Acquire), 0);
        assert_eq!(dev.regs.lock().unwrap().kosm_status & PVG_FWD_KOSM_STATUS_SET, 0);
        assert_no_ipc(&mut helper);
    }
    write_setup(&dev, RAM_BASE, page - RAM_BASE, page);
    for kind in [PVG_FWD_CLOCK, PVG_FWD_HOSTMEM_GPA, PVG_FWD_SETUP_KOSM] {
        assert_eq!(recv_msg_with_fd(&mut helper).unwrap().0.kind, kind);
    }
    assert!(dev.shared.kosm_set.load(Ordering::Acquire));
    write_setup(&dev, RAM_BASE, 1, page + 1);
    assert_eq!(dev.shared.devpage_gpa.load(Ordering::Acquire), page);
    assert_no_ipc(&mut helper);
}

#[test]
fn a_setup_sends_the_address_that_hostmem_has_after_the_clock() {
    // While SETUP is at the clock, another vCPU moves the BAR.
    type Hook = Box<dyn FnOnce() + Send>;
    let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
    let at_clock = Arc::clone(&hook);
    let clock = move || {
        let hook = at_clock.lock().unwrap().take();
        if let Some(hook) = hook {
            thread::spawn(hook).join().unwrap();
        }
        0
    };
    let stage2 = Arc::new(BrokenStage2::default());
    let (dev, mut helper) = hostmem_device_with_clock(&stage2, Arc::new(clock));
    let dev = Arc::new(dev);
    assert!(dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_A));
    let mover = Arc::downgrade(&dev);
    *hook.lock().unwrap() = Some(Box::new(move || {
        let dev = mover.upgrade().unwrap();
        assert!(dev.on_bar_unmapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_A));
        assert!(dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, HOSTMEM_B));
    }));
    set_up_kosm(&dev);
    for gpa in [HOSTMEM_A, 0, HOSTMEM_B] {
        assert_eq!(told_gpa(&mut helper), gpa);
    }
    assert_eq!(recv_msg_with_fd(&mut helper).unwrap().0.kind, PVG_FWD_CLOCK);
    assert_eq!(told_gpa(&mut helper), HOSTMEM_B);
    assert_eq!(recv_msg_with_fd(&mut helper).unwrap().0.kind, PVG_FWD_SETUP_KOSM);
}

#[test]
fn setups_during_moves_of_hostmem_never_send_an_old_address() {
    const MOVES: usize = 2000;
    let stage2 = Arc::new(BrokenStage2::default());
    let (dev, mut helper) = hostmem_device(&stage2);
    let reader = thread::spawn(move || {
        let mut told = Vec::new();
        while let Ok((msg, _)) = recv_msg_with_fd(&mut helper) {
            if msg.kind == PVG_FWD_HOSTMEM_GPA {
                told.push(msg.a);
            }
        }
        told
    });
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    set_up_kosm(&dev);
                }
            });
        }
        for i in 0..MOVES {
            let ipa = [HOSTMEM_A, HOSTMEM_B][i % 2];
            assert!(dev.on_bar_mapped(PVG_FWD_BAR_HOSTMEM, ipa));
            assert!(dev.on_bar_unmapped(PVG_FWD_BAR_HOSTMEM, ipa));
        }
        done.store(true, Ordering::Relaxed);
    });
    drop(dev);
    let mut told = reader.join().unwrap();
    // A setup repeats the current address, and does nothing else to the order of the moves.
    told.dedup();
    if told.first() == Some(&0) {
        told.remove(0);
    }
    let moves: Vec<u64> = (0..MOVES).flat_map(|i| [[HOSTMEM_A, HOSTMEM_B][i % 2], 0]).collect();
    assert!(told == moves, "{} addresses in {} moves", told.len(), MOVES);
}
