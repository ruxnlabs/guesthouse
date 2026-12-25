// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

pub(super) fn assert_no_ipc(helper: &mut UnixStream) {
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

pub(super) fn set_up_kosm(dev: &PvgFwdPci) {
    write_setup(dev, RAM_BASE, PVG_FWD_KOSM_PAGE, RAM_BASE + PVG_FWD_KOSM_PAGE);
}

fn clock_peer(extra_caps: u64, timeout: Duration) -> (PvgFwdPci, UnixStream) {
    let offset = AtomicU64::new(0);
    let (dev, mut helper) = hostmem_peer(
        &Arc::new(BrokenStage2::default()),
        Arc::new(move || offset.fetch_add(1, Ordering::Relaxed)),
        extra_caps,
        timeout,
    );
    dev.vm_state_change(true); // No device page yet.
    set_up_kosm(&dev);
    let setup_clock = recv_msg_exact(&mut helper).unwrap();
    assert_eq!((setup_clock.kind, setup_clock.arg, setup_clock.a), (PVG_FWD_CLOCK, 0, 1));
    assert_eq!(told_gpa(&mut helper), 0);
    assert_eq!(recv_msg_exact(&mut helper).unwrap().kind, PVG_FWD_SETUP_KOSM);
    dev.vm_state_change(false);
    (dev, helper)
}

#[test]
fn resume_waits_for_the_negotiated_clock_ack_and_serializes_untagged_replies() {
    let (dev, mut helper) = clock_peer(PVG_FWD_KOSM_CLOCK_ACK_BIT, PVG_FWD_RPC_TIMEOUT);
    thread::scope(|scope| {
        let resume = scope.spawn(|| dev.vm_state_change(true));
        let msg = recv_msg_exact(&mut helper).unwrap();
        assert_eq!((msg.kind, msg.arg, msg.a), (PVG_FWD_CLOCK, PVG_FWD_CLOCK_FLAG_ACK, 2));
        let read = scope.spawn(|| dev.call(PvgFwdMessage { kind: PVG_FWD_READ, ..Default::default() }));
        helper.set_read_timeout(Some(Duration::from_millis(30))).unwrap();
        let err = helper.read(&mut [0]).unwrap_err();
        assert!(matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut));
        assert!(!resume.is_finished());
        helper.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        send_msg_raw(&helper, PvgFwdMessage { kind: PVG_FWD_REPLY, ..Default::default() }, None).unwrap();
        resume.join().unwrap();
        assert_eq!(recv_msg_exact(&mut helper).unwrap().kind, PVG_FWD_READ);
        send_msg_raw(&helper, PvgFwdMessage { kind: PVG_FWD_REPLY, b: 42, ..Default::default() }, None)
            .unwrap();
        assert_eq!(read.join().unwrap(), 42);
    });
    assert!(!dev.is_gone());
}

#[test]
fn resume_without_clock_ack_support_sends_an_unflagged_clock_and_keeps_running() {
    let (dev, mut helper) = clock_peer(0, PVG_FWD_RPC_TIMEOUT);
    let start = Instant::now();
    dev.vm_state_change(true);
    assert!(start.elapsed() < Duration::from_millis(100));
    let msg = recv_msg_exact(&mut helper).unwrap();
    assert_eq!((msg.kind, msg.arg, msg.a), (PVG_FWD_CLOCK, 0, 2));
    assert!(!dev.is_gone());
}

#[test]
fn slow_clock_ack_returns_at_resume_deadline_keeps_peer_alive_and_discards_late_reply() {
    let (dev, mut helper) = clock_peer(PVG_FWD_KOSM_CLOCK_ACK_BIT, Duration::from_millis(200));
    let start = Instant::now();
    dev.vm_state_change(true);
    let elapsed = start.elapsed();
    let limit = Duration::from_millis(200);
    assert!(elapsed >= limit && elapsed < limit + Duration::from_millis(250), "{elapsed:?}");
    let msg = recv_msg_exact(&mut helper).unwrap();
    assert_eq!((msg.kind, msg.arg), (PVG_FWD_CLOCK, PVG_FWD_CLOCK_FLAG_ACK));
    // A transient 500 ms stall at resume must NOT permanently kill the GPU helper.
    assert!(!dev.is_gone());
    assert_eq!(
        dev.shared.mem.read_u32_le(RAM_BASE + PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_HELPER_STATE_OFF),
        Some(0)
    );

    // A subsequent RPC waits until the single abandoned CLOCK REPLY arrives and is
    // discarded, then sends its own request and receives its own reply cleanly.
    thread::scope(|scope| {
        let read = scope.spawn(|| dev.call(PvgFwdMessage { kind: PVG_FWD_READ, ..Default::default() }));
        helper.set_read_timeout(Some(Duration::from_millis(30))).unwrap();
        let err = helper.read(&mut [0]).unwrap_err();
        assert!(matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut));
        helper.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

        // Send the stale CLOCK reply (value 11) — must be discarded, not returned to READ.
        send_msg_raw(&helper, PvgFwdMessage { kind: PVG_FWD_REPLY, b: 11, ..Default::default() }, None)
            .unwrap();
        assert_eq!(recv_msg_exact(&mut helper).unwrap().kind, PVG_FWD_READ);
        send_msg_raw(&helper, PvgFwdMessage { kind: PVG_FWD_REPLY, b: 77, ..Default::default() }, None)
            .unwrap();
        assert_eq!(read.join().unwrap(), 77);
    });
    assert!(!dev.is_gone());
}

#[test]
fn rpc_timeout_retires_peer_and_shuts_down_socket_so_helper_observes_eof() {
    let (dev, mut helper) = clock_peer(PVG_FWD_KOSM_CLOCK_ACK_BIT, Duration::from_millis(120));
    assert_eq!(dev.call(PvgFwdMessage { kind: PVG_FWD_READ, ..Default::default() }), 0);
    assert!(dev.is_gone());
    assert_eq!(
        dev.shared.mem.read_u32_le(RAM_BASE + PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_HELPER_STATE_OFF),
        Some(PVG_FWD_KOSM_HELPER_GONE)
    );
    assert_eq!(recv_msg_exact(&mut helper).unwrap().kind, PVG_FWD_READ);
    // Peer must observe EOF on the socket after `mark_lost()` shuts it down.
    helper.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(helper.read(&mut byte).unwrap(), 0, "lost connection must close peer socket");
}

#[test]
fn a_stalled_rpc_cannot_hold_resume_for_the_normal_rpc_timeout() {
    let (dev, mut helper) = clock_peer(PVG_FWD_KOSM_CLOCK_ACK_BIT, Duration::from_secs(2));
    thread::scope(|scope| {
        let read = scope.spawn(|| dev.call(PvgFwdMessage { kind: PVG_FWD_READ, ..Default::default() }));
        assert_eq!(recv_msg_exact(&mut helper).unwrap().kind, PVG_FWD_READ);
        let start = Instant::now();
        dev.vm_state_change(true);
        assert!(start.elapsed() < Duration::from_secs(1));
        // Resume fell back to unflagged CLOCK without killing the in-flight RPC; replying to
        // READ still succeeds and delivers the unflagged CLOCK in FIFO order.
        let fallback_clock = recv_msg_exact(&mut helper).unwrap();
        assert_eq!((fallback_clock.kind, fallback_clock.arg), (PVG_FWD_CLOCK, 0));
        send_msg_raw(&helper, PvgFwdMessage { kind: PVG_FWD_REPLY, b: 99, ..Default::default() }, None)
            .unwrap();
        assert_eq!(read.join().unwrap(), 99);
        assert!(!dev.is_gone());
    });
}

#[test]
fn shutdown_interrupts_an_outstanding_clock_ack() {
    let (dev, mut helper) = clock_peer(PVG_FWD_KOSM_CLOCK_ACK_BIT, PVG_FWD_RPC_TIMEOUT);
    thread::scope(|scope| {
        let resume = scope.spawn(|| dev.vm_state_change(true));
        assert_eq!(recv_msg_exact(&mut helper).unwrap().kind, PVG_FWD_CLOCK);
        let start = Instant::now();
        dev.begin_shutdown();
        resume.join().unwrap();
        assert!(start.elapsed() < Duration::from_millis(100));
        assert!(!dev.is_gone());
    });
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
