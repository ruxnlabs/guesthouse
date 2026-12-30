// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for BAR 2 `hostmem_discard` bounds/alignment and doorbell suppression edge cases.

use super::*;

#[test]
fn hostmem_discard_enforces_bounds_alignment_and_max_span() {
    let stage2 = Arc::new(BrokenStage2::default());
    let (dev, _helper) = hostmem_device(&stage2);
    let page = host_page_size() as u64;
    let total = PVG_FWD_HOSTMEM_MIN;

    // Invalid lengths, alignments, out-of-bounds spans, and integer wraparound are rejected.
    for (off, len) in [
        (0, 0),
        (0, PVG_FWD_HOSTMEM_DISCARD_MAX + page),
        (1, page),
        (page - 1, page),
        (page + 1, page),
        (0, 1),
        (0, page - 1),
        (0, page + 1),
        (total, page),
        (total + page, page),
        (total - page, 2 * page),
        (u64::MAX - page + 1, page),
        (u64::MAX, page),
    ] {
        assert_eq!(dev.hostmem_discard(off, len), None, "expected reject for off={off:#x} len={len:#x}");
    }

    // Valid page-aligned in-bounds spans succeed, including exact upper boundary and max span.
    assert_eq!(dev.hostmem_discard(page, 2 * page), Some((2 * page) as usize));
    assert_eq!(dev.hostmem_discard(total - page, page), Some(page as usize));
    assert_eq!(
        dev.hostmem_discard(0, PVG_FWD_HOSTMEM_DISCARD_MAX),
        Some(PVG_FWD_HOSTMEM_DISCARD_MAX as usize)
    );

    // Also verify MMIO split 32-bit and 64-bit register writes preserve DISCARD_OFF and stay safe.
    dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DISCARD_OFF, 4, page);
    dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DISCARD_OFF + 4, 4, 0);
    assert_eq!(dev.bar_read(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DISCARD_OFF, 8), page);
    dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DISCARD_LEN, 4, page);
    dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DISCARD_LEN + 4, 4, 0);
    dev.bar_write(PVG_FWD_BAR_KOSM, PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_DISCARD_LEN, 8, 2 * page);

    // Without BAR 2 hostmem configured, discard returns None.
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, (64 * 1024).max(4 * host_page_size())).unwrap());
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
        assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, PVG_FWD_DOORBELL);
        assert_eq!(recv_msg_with_fd(&mut host_sock).unwrap().0.kind, PVG_FWD_CLOCK);
        host_sock
    });
    let no_hm = PvgFwdPci::from_stream(
        vmm_sock,
        PvgFwdConfig::kosm_only(PathBuf::from("/unused")),
        mem,
        Arc::new(FakeIrqSink::new()),
        Arc::new(FakeStage2Mapper::new()),
        Arc::new(|| 0),
    )
    .unwrap();
    let _host = host.join().unwrap();
    assert_eq!(no_hm.hostmem_discard(0, page), None);
}

#[test]
fn ring_kosm_doorbell_suppresses_only_with_live_magic_and_helper_awake() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, (64 * 1024).max(4 * host_page_size())).unwrap());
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
        Arc::new(FakeIrqSink::new()),
        Arc::new(FakeStage2Mapper::new()),
        Arc::new(|| 0),
    )
    .unwrap();
    let (mut host_sock, db_fd) = host.join().unwrap();

    let read_db = || {
        let mut buf = [0u8; 16];
        // SAFETY: reading from a valid non-blocking pipe read end.
        let n = unsafe { libc::read(db_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN) {
            0
        } else {
            assert!(n >= 0, "unexpected pipe read error: {}", io::Error::last_os_error());
            n as usize
        }
    };

    let devpage_gpa = RAM_BASE + 2 * host_page_size() as u64;
    mem.write_u32_le(devpage_gpa, PVG_FWD_KOSM_MAGIC).unwrap();
    mem.write_u32_le(devpage_gpa + PVG_FWD_KOSM_SLEEPING_OFF, 0).unwrap();

    // Before SETUP completes (`kosm_set == false`), never suppress the doorbell.
    dev.bar_write(PVG_FWD_BAR_KOSM, 0, 4, 1);
    assert_eq!(read_db(), 1);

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

    // Unset magic (0) with helper_sleeping == 0 must NOT suppress.
    mem.write_u32_le(devpage_gpa, 0).unwrap();
    mem.write_u32_le(devpage_gpa + PVG_FWD_KOSM_SLEEPING_OFF, 0).unwrap();
    dev.bar_write(PVG_FWD_BAR_KOSM, 0, 4, 1);
    assert_eq!(read_db(), 1);

    // Wrong magic with helper_sleeping == 0 must NOT suppress.
    mem.write_u32_le(devpage_gpa, 0xdead_beef).unwrap();
    mem.write_u32_le(devpage_gpa + PVG_FWD_KOSM_SLEEPING_OFF, 0).unwrap();
    dev.bar_write(PVG_FWD_BAR_KOSM, 0, 4, 1);
    assert_eq!(read_db(), 1);

    // Live magic with helper_sleeping == 0 suppresses MMIO pipe writes.
    mem.write_u32_le(devpage_gpa, PVG_FWD_KOSM_MAGIC).unwrap();
    mem.write_u32_le(devpage_gpa + PVG_FWD_KOSM_SLEEPING_OFF, 0).unwrap();
    dev.bar_write(PVG_FWD_BAR_KOSM, 0, 4, 1);
    assert_eq!(read_db(), 0);

    // Live magic with helper_sleeping == 1 rings immediately.
    mem.write_u32_le(devpage_gpa + PVG_FWD_KOSM_SLEEPING_OFF, 1).unwrap();
    dev.bar_write(PVG_FWD_BAR_KOSM, 0, 4, 1);
    assert_eq!(read_db(), 1);
}

#[test]
fn reset_zeroes_written_hostmem_without_faulting_untouched_pages() {
    let stage2 = Arc::new(BrokenStage2::default());
    let (dev, mut helper) = hostmem_device(&stage2);
    let page = host_page_size();
    let hm = dev.hostmem.as_ref().expect("hostmem must be configured");

    // Map a peer MAP_SHARED view of BAR 2 to simulate writes from Stage-2 or pvg-host.
    let peer_len = 4 * page;
    // SAFETY: mapping 4 host pages at offset 0 of the valid BAR 2 shm descriptor.
    let peer = unsafe {
        libc::mmap(
            ptr::null_mut(),
            peer_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            hm.fd().as_raw_fd(),
            0,
        )
    };
    assert_ne!(peer, libc::MAP_FAILED);

    // Dirty page 1 directly and page 3 only through the peer mapping.
    hm.write_u64_le(page as u64, 0xdead_beef_cafe_babe).unwrap();
    // SAFETY: page 3 is inside the writable `peer` mapping.
    unsafe {
        peer.cast::<u8>().add(3 * page).cast::<u64>().write_volatile(0x1122_3344_5566_7788);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert_eq!(hm.resident_bytes(), Some(2 * page as u64));

    let responder = thread::spawn(move || {
        assert_eq!(recv_msg_with_fd(&mut helper).unwrap().0.kind, PVG_FWD_RESET);
        send_msg_raw(&helper, PvgFwdMessage { kind: PVG_FWD_REPLY, ..Default::default() }, None).unwrap();
        helper
    });

    dev.reset();
    let _helper = responder.join().unwrap();

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert!(hm.resident_bytes().unwrap() <= 2 * page as u64, "reset must not fault untouched BAR 2 pages");

    // Both directly written and peer-written bytes must read back as zero.
    assert_eq!(hm.read_u64_le(page as u64), Some(0));
    assert_eq!(hm.read_u64_le((3 * page) as u64), Some(0));
    // Verify the reset did not leave extra pages resident.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert!(
        hm.resident_bytes().unwrap() <= 2 * page as u64,
        "reading back reset pages must keep untouched BAR 2 pages unallocated"
    );
    // SAFETY: unmapping the peer mapping created above.
    unsafe { libc::munmap(peer, peer_len) };
}
