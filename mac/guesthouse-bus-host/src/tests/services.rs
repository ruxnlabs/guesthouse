// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::{MappedView, MsixRecorder, TempRunDir, make_host};
use crate::ffi::{
    GuesthouseBusAudioConfig, GuesthouseBusFsConfig, GuesthouseBusHostConfig, GuesthouseBusNetConfig,
    GuesthouseBusNetGuestFwd, GuesthouseBusNetHostFwd, GuesthouseBusSliceInfo,
    guesthouse_bus_host_audio_mixer, guesthouse_bus_host_create, guesthouse_bus_host_destroy,
    guesthouse_bus_host_list_doorbells, guesthouse_bus_host_list_slices, guesthouse_bus_host_mmio_read,
};
use crate::{
    GH_BUS_HOST_SVC_AUDIO, GH_BUS_HOST_SVC_FS, GH_BUS_HOST_SVC_INPUT, GH_BUS_HOST_SVC_NET,
    GH_BUS_HOST_SVC_STREAM,
};
use guesthouse_bus_proto::{
    GH_AUDIO_MAGIC, GH_BUS_BAR4_INPUT_OFFSET, GH_BUS_BAR4_INPUT_SIZE, GH_BUS_BAR4_STREAM_OFFSET,
    GH_BUS_BAR4_VDEC_SIZE, GH_BUS_F_SVC_AUDIO, GH_BUS_F_SVC_FS, GH_BUS_F_SVC_NET, GH_BUS_MSIX_INPUT_BASE,
    GH_BUS_MSIX_STREAM_AGENT, GH_BUS_MSIX_STREAM_DROP, GH_BUS_MSIX_STREAM_VDEC, GH_BUS_REG_FEATURES_LO,
    GH_BUS_RING_MAGIC, GH_BUS_SVC_AUDIO, GH_BUS_SVC_FS, GH_BUS_SVC_INPUT, GH_BUS_SVC_NET, GH_BUS_SVC_STREAM,
    GH_DROP_SPACE_WAKE_FILE, GH_FS_CTRL_MAGIC, GH_INPUT_CAP_KBD, GH_INPUT_CAP_MOUSE, GH_INPUT_CAP_TABLET,
    GH_INPUT_SHM_FILE, GH_INPUT_SLICE_CAPACITY, GH_INPUT_SLICE_DESC_OFFSET, GH_INPUT_SLICE_ENTRY_SIZE,
    GH_INPUT_SVC_STATE_CAPS_OFF, GH_INPUT_WAKE_FILE, GH_IRQ_ALWAYS, GH_IRQ_FIRED, GH_NET_DEFAULT_GUEST_IPV4,
    GH_NET_MAGIC, GH_STREAM_AGENT_RX_DATA_SIZE, GH_STREAM_AGENT_RX_OFFSET, GH_STREAM_AGENT_SOCK,
    GH_STREAM_AGENT_TX_DATA_SIZE, GH_STREAM_AGENT_TX_OFFSET, GH_STREAM_CH_AGENT, GH_STREAM_CH_DROP,
    GH_STREAM_CH_VDEC, GH_STREAM_DROP_RX_DATA_SIZE, GH_STREAM_DROP_RX_OFFSET, GH_STREAM_DROP_TX_OFFSET,
    GH_STREAM_RING_DATA_OFFSET, GH_STREAM_SHM_FILE, GH_STREAM_STATE_DIRECT_SHM_OFF,
    GH_STREAM_STATE_HOST_CONN_OFF, GH_STREAM_VDEC_RX_DATA_SIZE, GH_STREAM_VDEC_RX_OFFSET,
    GH_STREAM_VDEC_SOCK, GH_STREAM_VDEC_TX_DATA_SIZE, GH_STREAM_VDEC_TX_OFFSET, GH_STREAM_WAKE_FILE,
    GH_VDEC_SHM_MAGIC, GH_VDEC_SHM_NUM_FDS, GH_VDEC_SHM_VERSION, GhInputEvent, GhVdecShmHello,
    dekker_mark_sleeping, dekker_try_wake, doorbell_offset, irq_arm, irq_try_fire,
};
use std::ffi::{CStr, CString, c_char};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn input_slice_wake_raises_msix_4_with_coalescing() {
    let dir = TempRunDir::new("input");
    let msix = MsixRecorder::new();
    let host = make_host(dir.path(), GH_BUS_HOST_SVC_INPUT, Arc::clone(&msix), Arc::new(AtomicU64::new(0)));

    let inp_slice = host.slices().iter().find(|s| s.service_id == GH_BUS_SVC_INPUT).expect("input slice");
    assert_eq!(inp_slice.bar4_offset, GH_BUS_BAR4_INPUT_OFFSET);
    assert_eq!(inp_slice.size, GH_BUS_BAR4_INPUT_SIZE);
    assert!(dir.path().join(GH_INPUT_SHM_FILE).is_file());

    let view = MappedView::map_fd(inp_slice.fd, inp_slice.size as usize);
    let hdr = view.ring_hdr(0);
    assert_eq!(hdr.magic.load(Ordering::Acquire), GH_BUS_RING_MAGIC);
    assert_eq!(hdr.capacity.load(Ordering::Relaxed), GH_INPUT_SLICE_CAPACITY);
    assert_eq!(hdr.entry_size.load(Ordering::Relaxed), GH_INPUT_SLICE_ENTRY_SIZE);
    assert_eq!(hdr.desc_offset.load(Ordering::Relaxed), GH_INPUT_SLICE_DESC_OFFSET);
    assert_eq!(hdr.msix_vector.load(Ordering::Relaxed), u32::from(GH_BUS_MSIX_INPUT_BASE));
    assert_eq!(
        hdr.svc_state_load_u32(GH_INPUT_SVC_STATE_CAPS_OFF, Ordering::Acquire),
        GH_INPUT_CAP_MOUSE | GH_INPUT_CAP_TABLET | GH_INPUT_CAP_KBD
    );

    // Write a GhInputEvent into slot 0 and wake via guesthouse-input.wake
    let ev = GhInputEvent { kind: 8, flags: 1, pad: 0, code: 12, value: -7, seq_or_ts: 1 };
    unsafe {
        std::ptr::write(view.ptr.add(GH_INPUT_SLICE_DESC_OFFSET as usize).cast::<GhInputEvent>(), ev);
    }
    hdr.head.store(1, Ordering::Release);

    let c_wake = CString::new(dir.path().join(GH_INPUT_WAKE_FILE).as_os_str().as_bytes()).expect("c_wake");
    let wake_fd = unsafe {
        let raw = libc::open(c_wake.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC);
        assert!(raw >= 0, "open guesthouse-input.wake failed: {}", io::Error::last_os_error());
        OwnedFd::from_raw_fd(raw)
    };

    // 1. Default GH_IRQ_ALWAYS fires MSI-X 4
    let one = [1u8; 1];
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), one.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(GH_BUS_MSIX_INPUT_BASE), 1, Duration::from_secs(2)), 1);

    // 2. Direct wake while ARMED transitions ARMED -> FIRED and raises MSI-X 4.
    irq_arm(&hdr.irq_state);
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), one.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(GH_BUS_MSIX_INPUT_BASE), 2, Duration::from_secs(2)), 2);
    assert_eq!(hdr.irq_state.load(Ordering::Acquire), GH_IRQ_FIRED);

    // 3. Producer-side ARMED -> FIRED CAS (matching mac/host InputRingWriter) followed
    //    by writing `guesthouse-input.wake` MUST still deliver MSI-X 4 (no double-CAS drop).
    irq_arm(&hdr.irq_state);
    assert!(irq_try_fire(&hdr.irq_state));
    assert_eq!(hdr.irq_state.load(Ordering::Acquire), GH_IRQ_FIRED);
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), one.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(GH_BUS_MSIX_INPUT_BASE), 3, Duration::from_secs(2)), 3);
}

/// Guest-side helper writing `data` into a byte-stream TX ring with Dekker wakeup.
fn guest_stream_write_all(view: &MappedView, ring_off: usize, cap: usize, data: &[u8], kick_tx: impl Fn()) {
    let hdr = view.ring_hdr(ring_off);
    let data_base = unsafe { view.ptr.add(ring_off + GH_STREAM_RING_DATA_OFFSET as usize) };
    let mask = (cap - 1) as u64;
    let mut written = 0usize;

    while written < data.len() {
        let head = hdr.head.load(Ordering::Relaxed);
        let tail = hdr.tail.load(Ordering::Acquire);
        let used = head.wrapping_sub(tail) as usize;
        let free = cap - used;
        if free == 0 {
            dekker_mark_sleeping(&hdr.prod_sleeping);
            if (head.wrapping_sub(hdr.tail.load(Ordering::Acquire)) as usize) < cap {
                hdr.prod_sleeping.store(0, Ordering::Release);
                continue;
            }
            kick_tx();
            thread::sleep(Duration::from_micros(200));
            continue;
        }
        let chunk = free.min(data.len() - written);
        let pos = (head & mask) as usize;
        let first = chunk.min(cap - pos);
        let second = chunk - first;
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr().add(written), data_base.add(pos), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(data.as_ptr().add(written + first), data_base, second);
            }
        }
        hdr.head.store(head.wrapping_add(chunk as u64), Ordering::Release);
        if dekker_try_wake(&hdr.cons_sleeping) {
            kick_tx();
        }
        written += chunk;
    }
}

/// Guest-side helper reading exactly `total` bytes from a byte-stream RX ring.
pub(super) fn guest_stream_read_exact(
    view: &MappedView,
    ring_off: usize,
    cap: usize,
    total: usize,
    kick_rx: impl Fn(),
) -> Vec<u8> {
    let hdr = view.ring_hdr(ring_off);
    let data_base = unsafe { view.ptr.add(ring_off + GH_STREAM_RING_DATA_OFFSET as usize) };
    let mask = (cap - 1) as u64;
    let mut out = vec![0u8; total];
    let mut got = 0usize;
    let deadline = Instant::now() + Duration::from_secs(10);

    while got < total {
        assert!(Instant::now() < deadline, "timed out reading stream RX ring ({got}/{total})");
        let tail = hdr.tail.load(Ordering::Relaxed);
        let head = hdr.head.load(Ordering::Acquire);
        let avail = head.wrapping_sub(tail) as usize;
        if avail == 0 {
            thread::sleep(Duration::from_micros(100));
            continue;
        }
        let chunk = avail.min(total - got);
        let pos = (tail & mask) as usize;
        let first = chunk.min(cap - pos);
        let second = chunk - first;
        unsafe {
            std::ptr::copy_nonoverlapping(data_base.add(pos), out.as_mut_ptr().add(got), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(data_base, out.as_mut_ptr().add(got + first), second);
            }
        }
        hdr.tail.store(tail.wrapping_add(chunk as u64), Ordering::Release);
        if dekker_try_wake(&hdr.prod_sleeping) {
            kick_rx();
        }
        got += chunk;
    }
    out
}

fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| seed.wrapping_add((i as u8).wrapping_mul(31)).wrapping_add((i >> 8) as u8)).collect()
}

#[test]
fn agent_socket_bidirectional_loopback_64k_and_4m() {
    let dir = TempRunDir::new("agent");
    let msix = MsixRecorder::new();
    let host = Arc::new(make_host(
        dir.path(),
        GH_BUS_HOST_SVC_STREAM,
        Arc::clone(&msix),
        Arc::new(AtomicU64::new(0)),
    ));

    let stream_slice = host
        .slices()
        .iter()
        .find(|s| s.service_id == GH_BUS_SVC_STREAM && s.bar4_offset == GH_BUS_BAR4_STREAM_OFFSET)
        .expect("stream slice");
    let view = Arc::new(MappedView::map_fd(stream_slice.fd, stream_slice.size as usize));
    let tx_hdr = view.ring_hdr(GH_STREAM_AGENT_TX_OFFSET as usize);
    let rx_hdr = view.ring_hdr(GH_STREAM_AGENT_RX_OFFSET as usize);
    assert_eq!(tx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 0);
    assert_eq!(tx_hdr.svc_state_load_u32(GH_STREAM_STATE_DIRECT_SHM_OFF, Ordering::Acquire), 0);

    let sock_path = dir.path().join(GH_STREAM_AGENT_SOCK);
    let mut client = UnixStream::connect(&sock_path).expect("connect agent.sock");
    client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    client.set_write_timeout(Some(Duration::from_secs(5))).unwrap();

    // Wait for host_connected = 1 and MSI-X 10
    assert!(msix.wait_at_least(u32::from(GH_BUS_MSIX_STREAM_AGENT), 1, Duration::from_secs(2)) >= 1);
    assert_eq!(tx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);
    assert_eq!(rx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);

    let tx_db_off = u64::from(doorbell_offset(GH_BUS_SVC_STREAM, GH_STREAM_CH_AGENT * 2).unwrap());
    let rx_db_off = u64::from(doorbell_offset(GH_BUS_SVC_STREAM, GH_STREAM_CH_AGENT * 2 + 1).unwrap());

    // Phase 1: 64 KiB bidirectional test
    let tx_64k = pattern_bytes(64 * 1024, 0x17);
    let rx_64k = pattern_bytes(64 * 1024, 0xA3);
    guest_stream_write_all(
        &view,
        GH_STREAM_AGENT_TX_OFFSET as usize,
        GH_STREAM_AGENT_TX_DATA_SIZE as usize,
        &tx_64k,
        || host.mmio_write(tx_db_off, 1, 4),
    );
    let mut host_got_64k = vec![0u8; tx_64k.len()];
    client.read_exact(&mut host_got_64k).expect("host read 64k");
    assert_eq!(host_got_64k, tx_64k);

    client.write_all(&rx_64k).expect("host write 64k");
    let guest_got_64k = guest_stream_read_exact(
        &view,
        GH_STREAM_AGENT_RX_OFFSET as usize,
        GH_STREAM_AGENT_RX_DATA_SIZE as usize,
        rx_64k.len(),
        || host.mmio_write(rx_db_off, 1, 4),
    );
    assert_eq!(guest_got_64k, rx_64k);

    // Phase 2: 4 MiB simultaneous full-duplex stream (8x ring capacity -> wrap + backpressure)
    let tx_4m = pattern_bytes(4 * 1024 * 1024, 0x55);
    let rx_4m = pattern_bytes(4 * 1024 * 1024, 0xCC);

    let mut client_reader = client.try_clone().expect("clone socket");
    let tx_4m_expected = tx_4m.clone();
    let rx_4m_to_send = rx_4m.clone();

    let host_rx_thr = thread::spawn(move || {
        let mut got = vec![0u8; tx_4m_expected.len()];
        client_reader.read_exact(&mut got).expect("host read 4m");
        assert_eq!(got, tx_4m_expected);
    });
    let host_tx_thr = thread::spawn(move || {
        client.write_all(&rx_4m_to_send).expect("host write 4m");
        // Drop socket after write completes to test clean EOF detection below.
        drop(client);
    });

    let view_tx = Arc::clone(&view);
    let host_tx = Arc::clone(&host);
    let guest_tx_thr = thread::spawn(move || {
        guest_stream_write_all(
            &view_tx,
            GH_STREAM_AGENT_TX_OFFSET as usize,
            GH_STREAM_AGENT_TX_DATA_SIZE as usize,
            &tx_4m,
            || host_tx.mmio_write(tx_db_off, 1, 4),
        );
    });

    let guest_got_4m = guest_stream_read_exact(
        &view,
        GH_STREAM_AGENT_RX_OFFSET as usize,
        GH_STREAM_AGENT_RX_DATA_SIZE as usize,
        rx_4m.len(),
        || host.mmio_write(rx_db_off, 1, 4),
    );
    assert_eq!(guest_got_4m, rx_4m);

    guest_tx_thr.join().expect("guest tx join");
    host_rx_thr.join().expect("host rx join");
    host_tx_thr.join().expect("host tx join");

    // Once both ends of the host UnixStream are dropped, host_connected must return to 0.
    let deadline = Instant::now() + Duration::from_secs(2);
    while tx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != 0 {
        assert!(Instant::now() < deadline, "host_connected did not clear after disconnect");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(rx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 0);
}

#[test]
fn stream_wake_drop_ch2_raises_msix_12_and_space_wake() {
    let dir = TempRunDir::new("drop");
    let msix = MsixRecorder::new();
    let host = make_host(dir.path(), GH_BUS_HOST_SVC_STREAM, Arc::clone(&msix), Arc::new(AtomicU64::new(0)));

    let stream_slice = host
        .slices()
        .iter()
        .find(|s| s.service_id == GH_BUS_SVC_STREAM && s.bar4_offset == GH_BUS_BAR4_STREAM_OFFSET)
        .expect("stream slice");
    assert!(dir.path().join(GH_STREAM_SHM_FILE).is_file());

    let view = MappedView::map_fd(stream_slice.fd, stream_slice.size as usize);
    let drop_tx = view.ring_hdr(GH_STREAM_DROP_TX_OFFSET as usize);
    let drop_rx = view.ring_hdr(GH_STREAM_DROP_RX_OFFSET as usize);
    assert_eq!(drop_rx.capacity.load(Ordering::Relaxed), GH_STREAM_DROP_RX_DATA_SIZE);
    assert_eq!(drop_tx.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);
    assert_eq!(drop_rx.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);
    assert_eq!(drop_tx.svc_state_load_u32(GH_STREAM_STATE_DIRECT_SHM_OFF, Ordering::Acquire), 1);
    assert_eq!(drop_rx.svc_state_load_u32(GH_STREAM_STATE_DIRECT_SHM_OFF, Ordering::Acquire), 1);

    let c_wake = CString::new(dir.path().join(GH_STREAM_WAKE_FILE).as_os_str().as_bytes()).expect("c_wake");
    let wake_fd = unsafe {
        let raw = libc::open(c_wake.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC);
        assert!(raw >= 0, "open guesthouse-stream.wake failed");
        OwnedFd::from_raw_fd(raw)
    };

    // 1. Direct wake while ARMED transitions ARMED -> FIRED and raises MSI-X 12.
    irq_arm(&drop_rx.irq_state);
    let ch_byte = [GH_STREAM_CH_DROP as u8];
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), ch_byte.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(GH_BUS_MSIX_STREAM_DROP), 1, Duration::from_secs(2)), 1);
    assert_eq!(drop_rx.irq_state.load(Ordering::Acquire), GH_IRQ_FIRED);

    // 2. Producer-side ARMED -> FIRED CAS (matching mac/host guest_files.rs DropShmWriter)
    //    followed by wake byte 2 MUST still raise MSI-X 12 (no double-CAS drop).
    irq_arm(&drop_rx.irq_state);
    assert!(irq_try_fire(&drop_rx.irq_state));
    assert_eq!(drop_rx.irq_state.load(Ordering::Acquire), GH_IRQ_FIRED);
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), ch_byte.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(GH_BUS_MSIX_STREAM_DROP), 2, Duration::from_secs(2)), 2);

    // 3. Switch back to ALWAYS -> fires immediately
    drop_rx.irq_state.store(GH_IRQ_ALWAYS, Ordering::Release);
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), ch_byte.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(GH_BUS_MSIX_STREAM_DROP), 3, Duration::from_secs(2)), 3);

    // Verify VMM->host space wakeup via guesthouse-drop-space.wake when prod_sleeping == 1
    let c_space =
        CString::new(dir.path().join(GH_DROP_SPACE_WAKE_FILE).as_os_str().as_bytes()).expect("c_space");
    let space_fd = unsafe {
        let raw = libc::open(c_space.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC);
        assert!(raw >= 0, "open guesthouse-drop-space.wake failed");
        OwnedFd::from_raw_fd(raw)
    };
    dekker_mark_sleeping(&drop_rx.prod_sleeping);
    host.doorbell_kick(GH_BUS_SVC_STREAM, GH_STREAM_CH_DROP * 2 + 1, 0);

    let mut pfd = libc::pollfd { fd: space_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    assert_eq!(unsafe { libc::poll(&mut pfd, 1, 2000) }, 1);
    let mut got = [0u8; 4];
    let n = unsafe { libc::read(space_fd.as_raw_fd(), got.as_mut_ptr().cast(), got.len()) };
    assert_eq!(n, 1);
    assert_eq!(got[0], (GH_STREAM_CH_DROP * 2 + 1) as u8);
    assert_eq!(drop_rx.prod_sleeping.load(Ordering::Acquire), 0);
}

pub(super) fn recv_vdec_hello(sock: &UnixStream) -> (GhVdecShmHello, [OwnedFd; GH_VDEC_SHM_NUM_FDS]) {
    let mut hello = GhVdecShmHello::default();
    let mut iov = libc::iovec {
        iov_base: (&mut hello as *mut GhVdecShmHello).cast(),
        iov_len: size_of::<GhVdecShmHello>(),
    };

    #[repr(C, align(8))]
    struct Ctrl([u8; 128]);
    let mut ctrl = Ctrl([0u8; 128]);
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.0.as_mut_ptr().cast();
    msg.msg_controllen = ctrl.0.len() as _;

    let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, 0) };
    assert_eq!(n, size_of::<GhVdecShmHello>() as isize, "recvmsg failed: {}", io::Error::last_os_error());

    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    assert!(!cmsg.is_null(), "missing SCM_RIGHTS control message");
    let (level, ty, len) = unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type, (*cmsg).cmsg_len) };
    assert_eq!(level, libc::SOL_SOCKET);
    assert_eq!(ty, libc::SCM_RIGHTS);
    let expected_len =
        unsafe { libc::CMSG_LEN((GH_VDEC_SHM_NUM_FDS * size_of::<libc::c_int>()) as libc::c_uint) };
    assert_eq!(len, expected_len as _);

    let mut raw_fds = [-1 as libc::c_int; GH_VDEC_SHM_NUM_FDS];
    unsafe {
        let data = libc::CMSG_DATA(cmsg);
        std::ptr::copy_nonoverlapping(
            data,
            raw_fds.as_mut_ptr().cast::<u8>(),
            GH_VDEC_SHM_NUM_FDS * size_of::<libc::c_int>(),
        );
    }
    let owned =
        [unsafe { OwnedFd::from_raw_fd(raw_fds[0]) }, unsafe { OwnedFd::from_raw_fd(raw_fds[1]) }, unsafe {
            OwnedFd::from_raw_fd(raw_fds[2])
        }];
    (hello, owned)
}

#[test]
fn vdec_scm_rights_handshake_irq_and_crash_restart() {
    let dir = TempRunDir::new("vdec");
    let msix = MsixRecorder::new();
    let host = make_host(dir.path(), GH_BUS_HOST_SVC_STREAM, Arc::clone(&msix), Arc::new(AtomicU64::new(0)));

    let sock_path = dir.path().join(GH_STREAM_VDEC_SOCK);
    let client1 = UnixStream::connect(&sock_path).expect("connect vdec.sock #1");
    client1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let (hello, [vdec_shm_fd, kick_rx_fd, irq_tx_fd]) = recv_vdec_hello(&client1);

    assert_eq!(hello.magic, GH_VDEC_SHM_MAGIC);
    assert_eq!(hello.version, GH_VDEC_SHM_VERSION);
    assert_eq!(hello.slice_size, GH_BUS_BAR4_VDEC_SIZE);

    // Verify vdec_shm_fd is 4 MiB and maps valid VDEC TX/RX rings
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(vdec_shm_fd.as_raw_fd(), &mut st) }, 0);
    assert_eq!(st.st_size as u64, GH_BUS_BAR4_VDEC_SIZE);

    let view = MappedView::map_fd(vdec_shm_fd.as_raw_fd(), GH_BUS_BAR4_VDEC_SIZE as usize);
    let tx = view.ring_hdr(GH_STREAM_VDEC_TX_OFFSET as usize);
    let rx = view.ring_hdr(GH_STREAM_VDEC_RX_OFFSET as usize);
    assert_eq!(tx.magic.load(Ordering::Acquire), GH_BUS_RING_MAGIC);
    assert_eq!(tx.capacity.load(Ordering::Relaxed), GH_STREAM_VDEC_TX_DATA_SIZE);
    assert_eq!(rx.magic.load(Ordering::Acquire), GH_BUS_RING_MAGIC);
    assert_eq!(rx.capacity.load(Ordering::Relaxed), GH_STREAM_VDEC_RX_DATA_SIZE);
    assert_eq!(tx.svc_state_load_u32(GH_STREAM_STATE_DIRECT_SHM_OFF, Ordering::Acquire), 1);

    // Wait for host_connected = 1 and initial connect MSI-X 13
    let c1 = msix.wait_at_least(u32::from(GH_BUS_MSIX_STREAM_VDEC), 1, Duration::from_secs(2));
    assert!(c1 >= 1);
    assert_eq!(tx.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);

    // Doorbell Page 4 queue 6 & queue 7 wake kick_rx_fd
    host.doorbell_kick(GH_BUS_SVC_STREAM, GH_STREAM_CH_VDEC * 2, 0);
    let mut pfd = libc::pollfd { fd: kick_rx_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    assert_eq!(unsafe { libc::poll(&mut pfd, 1, 1000) }, 1);
    let mut b = [0u8; 8];
    assert!(unsafe { libc::read(kick_rx_fd.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) } >= 1);

    host.doorbell_kick(GH_BUS_SVC_STREAM, GH_STREAM_CH_VDEC * 2 + 1, 0);
    assert_eq!(unsafe { libc::poll(&mut pfd, 1, 1000) }, 1);
    assert!(unsafe { libc::read(kick_rx_fd.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) } >= 1);

    // Writing irq_tx_fd raises MSI-X 13
    let prev_irqs = msix.count(u32::from(GH_BUS_MSIX_STREAM_VDEC));
    let wake = [1u8; 1];
    assert_eq!(unsafe { libc::write(irq_tx_fd.as_raw_fd(), wake.as_ptr().cast(), 1) }, 1);
    assert!(
        msix.wait_at_least(u32::from(GH_BUS_MSIX_STREAM_VDEC), prev_irqs + 1, Duration::from_secs(2),)
            > prev_irqs
    );

    // Simulate crash-restart: drop client1 and its FDs -> host_connected -> 0, epoch bumps
    let epoch_before = tx.epoch.load(Ordering::Acquire);
    drop(irq_tx_fd);
    drop(kick_rx_fd);
    drop(client1);

    let deadline = Instant::now() + Duration::from_secs(2);
    while tx.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != 0 {
        assert!(Instant::now() < deadline, "vdec host_connected did not clear on crash");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(tx.epoch.load(Ordering::Acquire) > epoch_before);

    // Reconnect client2 -> fresh SCM_RIGHTS handshake + working IRQ path
    let client2 = UnixStream::connect(&sock_path).expect("connect vdec.sock #2");
    client2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let (hello2, [_shm2, _kick2, irq_tx2]) = recv_vdec_hello(&client2);
    assert_eq!(hello2, hello);

    let deadline = Instant::now() + Duration::from_secs(2);
    while tx.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != 1 {
        assert!(Instant::now() < deadline, "vdec host_connected did not restore on reconnect");
        thread::sleep(Duration::from_millis(5));
    }
    let prev2 = msix.count(u32::from(GH_BUS_MSIX_STREAM_VDEC));
    assert_eq!(unsafe { libc::write(irq_tx2.as_raw_fd(), wake.as_ptr().cast(), 1) }, 1);
    assert!(
        msix.wait_at_least(u32::from(GH_BUS_MSIX_STREAM_VDEC), prev2 + 1, Duration::from_secs(2),) > prev2
    );
}

#[test]
fn fs_net_audio_config_ffi_slices_and_audio_mixer() {
    let dir = TempRunDir::new("w2cfg");
    let c_dir = CString::new(dir.path().as_os_str().as_bytes()).unwrap();
    let c_share = CString::new(dir.path().as_os_str().as_bytes()).unwrap();
    let c_tag = CString::new("share0").unwrap();
    let c_unix = CString::new("/tmp/guestfwd.sock").unwrap();

    let fs_cfg = GuesthouseBusFsConfig {
        share_path: c_share.as_ptr(),
        fsd_bin: std::ptr::null(),
        tag: c_tag.as_ptr(),
        cache_ms: 1000,
        writable: true,
        project: false,
        noflush: true,
        quarantine: false,
    };
    let host_fwds = [GuesthouseBusNetHostFwd { host_port: 2223, guest_port: 22, udp: false, _pad: [0; 3] }];
    let guest_fwds = [GuesthouseBusNetGuestFwd {
        guest_ipv4: GH_NET_DEFAULT_GUEST_IPV4,
        guest_port: 80,
        _pad: 0,
        unix_path: c_unix.as_ptr(),
    }];
    let net_cfg = GuesthouseBusNetConfig {
        mac: [0x52, 0x54, 0x00, 0xde, 0xad, 0xbe],
        num_queues: 2,
        mtu: 32_768,
        host_loopback: false,
        _pad: [0; 3],
        host_fwds: host_fwds.as_ptr(),
        host_fwd_count: host_fwds.len(),
        guest_fwds: guest_fwds.as_ptr(),
        guest_fwd_count: guest_fwds.len(),
    };
    let audio_cfg = GuesthouseBusAudioConfig {
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 180,
        initial_muted: false,
        enable_capture: true,
        _pad: [0; 3],
    };
    let cfg = GuesthouseBusHostConfig {
        run_dir: c_dir.as_ptr(),
        service_mask: GH_BUS_HOST_SVC_FS | GH_BUS_HOST_SVC_NET | GH_BUS_HOST_SVC_AUDIO,
        _reserved: 0,
        raise_msix: None,
        clock_offset: None,
        opaque: std::ptr::null_mut(),
        fs: &fs_cfg,
        net: &net_cfg,
        audio: &audio_cfg,
    };

    let mut err_buf = [0 as c_char; 256];
    let host = unsafe { guesthouse_bus_host_create(&cfg, err_buf.as_mut_ptr(), err_buf.len()) };
    assert!(!host.is_null(), "create failed: {:?}", unsafe { CStr::from_ptr(err_buf.as_ptr()) });

    // Offered features advertise FS, Net, and Audio
    let offered = unsafe { guesthouse_bus_host_mmio_read(host, u64::from(GH_BUS_REG_FEATURES_LO), 8) };
    assert_ne!(offered & GH_BUS_F_SVC_FS, 0);
    assert_ne!(offered & GH_BUS_F_SVC_NET, 0);
    assert_ne!(offered & GH_BUS_F_SVC_AUDIO, 0);

    // 4 slices: FS, Net, Audio, Admin
    let mut slices =
        [GuesthouseBusSliceInfo { fd: -1, bar4_offset: 0, size: 0, service_id: 0, slice_id: 0 }; 8];
    let n_slices = unsafe { guesthouse_bus_host_list_slices(host, slices.as_mut_ptr(), slices.len()) };
    assert_eq!(n_slices, 4);

    // Doorbells: FS (2) + Net (2 TX + 2 RX = 4) + Audio (2) = 8
    let n_dbs = unsafe { guesthouse_bus_host_list_doorbells(host, std::ptr::null_mut(), 0) };
    assert_eq!(n_dbs, 8);

    // Inspect mapped FS, Net, Audio headers
    let fs_slice = slices[..n_slices].iter().find(|s| s.service_id == GH_BUS_SVC_FS).unwrap();
    let fs_view = MappedView::map_fd(fs_slice.fd, fs_slice.size as usize);
    let fs_hdr = fs_view.fs_ctrl_header();
    assert_eq!(fs_hdr.magic.load(Ordering::Acquire), GH_FS_CTRL_MAGIC);
    assert_eq!(&fs_hdr.tag_bytes()[..7], b"share0\0");

    let net_slice = slices[..n_slices].iter().find(|s| s.service_id == GH_BUS_SVC_NET).unwrap();
    let net_view = MappedView::map_fd(net_slice.fd, net_slice.size as usize);
    let net_hdr = net_view.net_header();
    assert_eq!(net_hdr.magic.load(Ordering::Acquire), GH_NET_MAGIC);
    assert_eq!(net_hdr.mac_bytes(), [0x52, 0x54, 0x00, 0xde, 0xad, 0xbe]);
    assert_eq!(net_hdr.num_queues.load(Ordering::Acquire), 2);

    let audio_slice = slices[..n_slices].iter().find(|s| s.service_id == GH_BUS_SVC_AUDIO).unwrap();
    let audio_view = MappedView::map_fd(audio_slice.fd, audio_slice.size as usize);
    let audio_hdr = audio_view.audio_header();
    assert_eq!(audio_hdr.magic.load(Ordering::Acquire), GH_AUDIO_MAGIC);

    // Atomic mixer read + write via C FFI
    let mut out_lvl = 0u8;
    let mut out_muted = true;
    assert!(unsafe { guesthouse_bus_host_audio_mixer(host, false, 0, false, &mut out_lvl, &mut out_muted) });
    assert_eq!(out_lvl, 180);
    assert!(!out_muted);

    assert!(unsafe { guesthouse_bus_host_audio_mixer(host, true, 96, true, &mut out_lvl, &mut out_muted) });
    assert_eq!(out_lvl, 96);
    assert!(out_muted);
    assert_eq!(audio_hdr.mixer_volume.load(Ordering::Acquire), 96);
    assert_eq!(audio_hdr.mixer_muted.load(Ordering::Acquire), 1);

    unsafe {
        guesthouse_bus_host_destroy(host);
    }
}

#[test]
fn agent_sock_queues_concurrent_clients_without_disconnecting() {
    let dir = TempRunDir::new("agent-queue");
    let msix = MsixRecorder::new();
    let host = Arc::new(make_host(
        dir.path(),
        GH_BUS_HOST_SVC_STREAM,
        Arc::clone(&msix),
        Arc::new(AtomicU64::new(0)),
    ));

    let stream_slice = host
        .slices()
        .iter()
        .find(|s| s.service_id == GH_BUS_SVC_STREAM && s.bar4_offset == GH_BUS_BAR4_STREAM_OFFSET)
        .expect("stream slice");
    let view = MappedView::map_fd(stream_slice.fd, stream_slice.size as usize);
    let tx_hdr = view.ring_hdr(GH_STREAM_AGENT_TX_OFFSET as usize);
    let rx_hdr = view.ring_hdr(GH_STREAM_AGENT_RX_OFFSET as usize);
    let tx_db_off = u64::from(doorbell_offset(GH_BUS_SVC_STREAM, GH_STREAM_CH_AGENT * 2).unwrap());
    let rx_db_off = u64::from(doorbell_offset(GH_BUS_SVC_STREAM, GH_STREAM_CH_AGENT * 2 + 1).unwrap());

    let sock_path = dir.path().join(GH_STREAM_AGENT_SOCK);
    let mut client1 = UnixStream::connect(&sock_path).expect("connect client1");
    client1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    client1.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    client1.write_all(b"req1\n").expect("client1 write");

    let req1 = guest_stream_read_exact(
        &view,
        GH_STREAM_AGENT_RX_OFFSET as usize,
        GH_STREAM_AGENT_RX_DATA_SIZE as usize,
        5,
        || host.mmio_write(rx_db_off, 1, 4),
    );
    assert_eq!(&req1, b"req1\n");
    assert_eq!(tx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);

    let mut client2 = UnixStream::connect(&sock_path).expect("connect client2");
    client2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    client2.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    client2.write_all(b"req2\n").expect("client2 write");

    // Give the stream service a chance to accept client2 if the listener were still armed.
    thread::sleep(Duration::from_millis(30));

    guest_stream_write_all(
        &view,
        GH_STREAM_AGENT_TX_OFFSET as usize,
        GH_STREAM_AGENT_TX_DATA_SIZE as usize,
        b"rep1\n",
        || host.mmio_write(tx_db_off, 1, 4),
    );
    let mut rep1 = [0u8; 5];
    client1.read_exact(&mut rep1).expect("client1 must stay connected and receive rep1");
    assert_eq!(&rep1, b"rep1\n");
    drop(client1);

    let req2 = guest_stream_read_exact(
        &view,
        GH_STREAM_AGENT_RX_OFFSET as usize,
        GH_STREAM_AGENT_RX_DATA_SIZE as usize,
        5,
        || host.mmio_write(rx_db_off, 1, 4),
    );
    assert_eq!(&req2, b"req2\n");

    guest_stream_write_all(
        &view,
        GH_STREAM_AGENT_TX_OFFSET as usize,
        GH_STREAM_AGENT_TX_DATA_SIZE as usize,
        b"rep2\n",
        || host.mmio_write(tx_db_off, 1, 4),
    );
    let mut rep2 = [0u8; 5];
    client2.read_exact(&mut rep2).expect("client2 should be served after client1 disconnects");
    assert_eq!(&rep2, b"rep2\n");
    drop(client2);

    let deadline = Instant::now() + Duration::from_secs(2);
    while tx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != 0 {
        assert!(Instant::now() < deadline, "host_connected did not clear after both clients disconnected");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(rx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 0);
}

#[test]
fn stream_reset_restores_corrupted_ring_headers_and_cursors() {
    let dir = TempRunDir::new("stream_reset");
    let msix = MsixRecorder::new();
    let host = Arc::new(make_host(
        dir.path(),
        GH_BUS_HOST_SVC_STREAM,
        Arc::clone(&msix),
        Arc::new(AtomicU64::new(0)),
    ));

    let stream_slice = host
        .slices()
        .iter()
        .find(|s| s.service_id == GH_BUS_SVC_STREAM && s.bar4_offset == GH_BUS_BAR4_STREAM_OFFSET)
        .expect("stream slice");
    let vdec_slice = host
        .slices()
        .iter()
        .find(|s| s.service_id == GH_BUS_SVC_STREAM && s.size == GH_BUS_BAR4_VDEC_SIZE)
        .expect("vdec slice");
    let view = MappedView::map_fd(stream_slice.fd, stream_slice.size as usize);
    let vdec_view = MappedView::map_fd(vdec_slice.fd, vdec_slice.size as usize);

    let sock_path = dir.path().join(GH_STREAM_AGENT_SOCK);
    let mut client = UnixStream::connect(&sock_path).expect("connect agent.sock");
    client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    client.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    assert!(msix.wait_at_least(u32::from(GH_BUS_MSIX_STREAM_AGENT), 1, Duration::from_secs(2)) >= 1);

    let tx_db_off = u64::from(doorbell_offset(GH_BUS_SVC_STREAM, GH_STREAM_CH_AGENT * 2).unwrap());
    let rx_db_off = u64::from(doorbell_offset(GH_BUS_SVC_STREAM, GH_STREAM_CH_AGENT * 2 + 1).unwrap());

    // Advance host-private cursors on the bridged agent channel first.
    guest_stream_write_all(
        &view,
        GH_STREAM_AGENT_TX_OFFSET as usize,
        GH_STREAM_AGENT_TX_DATA_SIZE as usize,
        b"before-reset-tx",
        || host.mmio_write(tx_db_off, 1, 4),
    );
    let mut got = [0u8; 15];
    client.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"before-reset-tx");

    client.write_all(b"before-reset-rx").unwrap();
    let rx_before = guest_stream_read_exact(
        &view,
        GH_STREAM_AGENT_RX_OFFSET as usize,
        GH_STREAM_AGENT_RX_DATA_SIZE as usize,
        15,
        || host.mmio_write(rx_db_off, 1, 4),
    );
    assert_eq!(&rx_before, b"before-reset-rx");

    // Corrupt magic, indices, and capacity across bridged, drop, and vdec rings.
    let agent_tx = view.ring_hdr(GH_STREAM_AGENT_TX_OFFSET as usize);
    let agent_rx = view.ring_hdr(GH_STREAM_AGENT_RX_OFFSET as usize);
    let drop_tx = view.ring_hdr(GH_STREAM_DROP_TX_OFFSET as usize);
    let drop_rx = view.ring_hdr(GH_STREAM_DROP_RX_OFFSET as usize);
    let vdec_tx = vdec_view.ring_hdr(GH_STREAM_VDEC_TX_OFFSET as usize);
    let vdec_rx = vdec_view.ring_hdr(GH_STREAM_VDEC_RX_OFFSET as usize);
    for hdr in [agent_tx, agent_rx, drop_tx, drop_rx, vdec_tx, vdec_rx] {
        hdr.magic.store(0xdead_beef, Ordering::Release);
        hdr.head.store(0x1111_2222, Ordering::Release);
        hdr.tail.store(0x3333_4444, Ordering::Release);
        hdr.capacity.store(0, Ordering::Release);
    }

    host.reset();

    for (hdr, cap, host_conn) in [
        (agent_tx, GH_STREAM_AGENT_TX_DATA_SIZE, 0),
        (agent_rx, GH_STREAM_AGENT_RX_DATA_SIZE, 0),
        (drop_tx, guesthouse_bus_proto::STREAM_CHANNEL_LAYOUTS[GH_STREAM_CH_DROP as usize].tx_data_size, 1),
        (drop_rx, GH_STREAM_DROP_RX_DATA_SIZE, 1),
        (vdec_tx, GH_STREAM_VDEC_TX_DATA_SIZE, 0),
        (vdec_rx, GH_STREAM_VDEC_RX_DATA_SIZE, 0),
    ] {
        assert_eq!(hdr.magic.load(Ordering::Acquire), GH_BUS_RING_MAGIC);
        assert_eq!(hdr.head.load(Ordering::Acquire), 0);
        assert_eq!(hdr.tail.load(Ordering::Acquire), 0);
        assert_eq!(hdr.capacity.load(Ordering::Acquire), cap);
        assert_eq!(hdr.irq_state.load(Ordering::Acquire), GH_IRQ_ALWAYS);
        assert_eq!(hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), host_conn);
    }

    // A new connection starts at zero and cannot read bytes from the old session.
    drop(client);
    let mut client = UnixStream::connect(&sock_path).expect("reconnect agent.sock");
    client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    client.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while agent_tx.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) == 0 {
        assert!(Instant::now() < deadline, "agent did not reconnect");
        std::thread::yield_now();
    }
    guest_stream_write_all(
        &view,
        GH_STREAM_AGENT_TX_OFFSET as usize,
        GH_STREAM_AGENT_TX_DATA_SIZE as usize,
        b"after-reset-tx!",
        || host.mmio_write(tx_db_off, 1, 4),
    );
    client.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"after-reset-tx!");

    client.write_all(b"after-reset-rx!").unwrap();
    let rx_after = guest_stream_read_exact(
        &view,
        GH_STREAM_AGENT_RX_OFFSET as usize,
        GH_STREAM_AGENT_RX_DATA_SIZE as usize,
        15,
        || host.mmio_write(rx_db_off, 1, 4),
    );
    assert_eq!(&rx_after, b"after-reset-rx!");
}
