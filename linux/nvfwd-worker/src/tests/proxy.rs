// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The worker as its proxy sees it, over the real socket and the shared BAR.

use super::*;

// A small stand-in for NvfwdProxyPci. Nothing below calls the forwarding
// engine directly. Requests and results cross the real shared BAR.
struct Peer {
    dir: TempDir,
    stream: UnixStream,
    slots: File,
    worker: thread::JoinHandle<io::Result<()>>,
}
fn hello() -> NvfwdHello {
    NvfwdHello {
        magic: NVFWD_PROXY_MAGIC,
        version: NVFWD_PROXY_VERSION,
        win_size: 8 << 20,
        ram_spans: spans(),
    }
}

impl Peer {
    fn connect(configure: impl FnOnce(&mut Config)) -> Self {
        let dir = tempdir().unwrap();
        let mut c = cfg(dir.path());
        configure(&mut c);
        let prepared = Prepared::new(c).unwrap();
        let (stream, server) = UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let worker = thread::spawn(move || prepared.serve(server));
        let slots = File::from(buffer(NVFWD_SLOTS_BAR_SIZE));
        let ram = buffer(2 * PAGE);
        let bits = buffer(PAGE);
        let event = eventfd().unwrap();
        let fds = [ram.as_raw_fd(), slots.as_raw_fd(), bits.as_raw_fd(), event.as_raw_fd()];
        send_frame(&stream, PROXY_OP_HELLO, &hello().encode(), &fds).unwrap();
        let peer = Self { dir, stream, slots, worker };
        let ready = peer.expect(PROXY_OP_READY);
        let info = NvfwdReady::decode(&ready.data).unwrap();
        assert_eq!((info.features, info.win_size), (NVFWD_FEATURE_WAKE, hello().win_size));
        peer
    }
    fn expect(&self, op: u16) -> Frame {
        let f = recv_frame(&self.stream).unwrap().unwrap();
        assert_eq!(f.op, op);
        f
    }
    fn send(&self, op: u16, payload: &[u8]) {
        send_frame(&self.stream, op, payload, &[]).unwrap()
    }
    fn begin(&self, slot: u32, r: NvfwdReq, data: &[u8]) {
        let base = slot as u64 * NVFWD_SLOT_SIZE as u64;
        self.slots.write_all_at(&r.encode(), base).unwrap();
        self.slots.write_all_at(data, base + NVFWD_HDR_SIZE as u64).unwrap();
        self.send(PROXY_OP_KICK, &slot.to_le_bytes());
    }
    fn done(&self, slot: u32) -> NvfwdReq {
        let complete = self.expect(PROXY_OP_KICK_DONE);
        assert_eq!(complete.data.len(), 8);
        assert_eq!(u32_at(&complete.data, 0), slot);
        assert_eq!(u32_at(&complete.data, 4), 0);
        let b = read(&self.slots, slot as u64 * NVFWD_SLOT_SIZE as u64, size_of::<NvfwdReq>());
        NvfwdReq::decode(b.as_slice().try_into().unwrap())
    }
    fn kick(&self, r: NvfwdReq) -> NvfwdReq {
        self.begin(0, r, &[]);
        self.done(0)
    }
    fn open(&self, kind: u32) -> u32 {
        let r = self.kick(NvfwdReq { a0: kind as u64, ..request(NVFWD_OP_OPEN, 0) });
        assert!(r.ret > 0);
        r.ret as u32
    }
    fn ioctl(&self, fd: u32, cmd: u32, fixes: &[NvfwdFix], data: &mut [u8]) -> i32 {
        let mut r =
            NvfwdReq { cmd, len: data.len() as u32, nfix: fixes.len() as u32, ..request(NVFWD_OP_IOCTL, fd) };
        r.fix[..fixes.len()].copy_from_slice(fixes);
        self.begin(0, r, data);
        let done = self.done(0);
        self.slots.read_exact_at(data, NVFWD_HDR_SIZE as u64).unwrap();
        done.ret
    }
    fn map_reply(&self, status: i32) -> NvfwdReq {
        self.send(PROXY_OP_MAP_REPLY, &status.to_le_bytes());
        self.done(0)
    }
    fn reset(&self) {
        self.send(PROXY_OP_RESET, &[]);
        assert!(self.expect(PROXY_OP_RESET_DONE).data.is_empty());
    }
    fn shutdown(self) {
        self.send(PROXY_OP_SHUTDOWN, &[]);
        self.worker.join().unwrap().unwrap();
    }
}

fn prepare_sensor(p: &Peer, ctl: u32, target: u32) {
    let mut a = allocation(CLASS_SENSOR_PAGE, 77);
    put32(&mut a, 32, 8);
    put64(&mut a, 48, 1);
    put64(&mut a, 16, 0xbeef);
    assert_eq!(p.ioctl(ctl, cmd(ESC_RM_ALLOC, 48), &[fix(0, 16, 48)], &mut a), 0);
    assert_eq!(u32_at(&a, 40), 0);
    assert_eq!(u64_at(&a, 16), 0xbeef);
    // Duplicate handle.
    assert_eq!(p.ioctl(ctl, cmd(ESC_RM_ALLOC, 48), &[fix(0, 16, 48)], &mut a), 0);
    assert_eq!(u32_at(&a, 40), STATUS_DUPLICATE_HANDLE);
    let mut ctrl = [0; 48];
    put32(&mut ctrl, 0, 42);
    put32(&mut ctrl, 4, 77);
    put32(&mut ctrl, 8, CTRL_SENSOR_POLL);
    put32(&mut ctrl, 24, 8);
    for (mask, st) in [(0x80, STATUS_NOT_SUPPORTED), (0x20, STATUS_NOT_SUPPORTED), (0x5f, STATUS_OK)] {
        put64(&mut ctrl, 32, mask);
        assert_eq!(p.ioctl(ctl, cmd(ESC_RM_CONTROL, 32), &[fix(0, 16, 32)], &mut ctrl), 0);
        assert_eq!(u32_at(&ctrl, 28), st);
    }
    put32(&mut ctrl, 8, 0xd01);
    put32(&mut ctrl, 24, 12);
    put32(&mut ctrl, 32, 77);
    assert_eq!(p.ioctl(ctl, cmd(ESC_RM_CONTROL, 32), &[fix(0, 16, 32)], &mut ctrl), 0);
    assert_eq!(u32_at(&ctrl, 40), 1);
    sensor_map_call(p, ctl, target);
}
fn sensor_map_call(p: &Peer, ctl: u32, target: u32) {
    let mut a = allocation(0, 77);
    put64(&mut a, 24, 0xc70);
    put32(&mut a, 48, 998);
    assert_eq!(p.ioctl(ctl, cmd(ESC_RM_MAP_MEMORY, 56), &[fix(1, 48, target)], &mut a), 0);
    assert_eq!((u32_at(&a, 40), u64_at(&a, 32), u32_at(&a, 48)), (0, 0x1000, 998));
}
#[test]
fn proxy_nogpu_sensor_map_refused_reset_shutdown() {
    let p = Peer::connect(|c| c.trace = true);
    p.send(PROXY_OP_MSI_STATE, &1u32.to_le_bytes());
    let ctl = p.open(NVFWD_DEV_CTL);
    let target = p.open(NVFWD_DEV_GPU);
    assert_eq!(p.ioctl(ctl, cmd(ESC_SYS_PARAMS, 8), &[], &mut [0; 8]), 0);
    assert_eq!(p.ioctl(ctl, cmd(0xc8, 72), &[], &mut [0; 72]), -libc::ENOTTY);
    assert_eq!(p.ioctl(ctl, cmd(0xff, 0), &[], &mut []), -libc::EPERM);
    let mut ctrl = [0; 32];
    put32(&mut ctrl, 8, 0x101);
    put32(&mut ctrl, 28, 999);
    assert_eq!(p.ioctl(ctl, cmd(ESC_RM_CONTROL, 32), &[], &mut ctrl), 0);
    assert_eq!(u32_at(&ctrl, 28), 0);
    put32(&mut ctrl, 8, 0x5555);
    assert_eq!(p.ioctl(ctl, cmd(ESC_RM_CONTROL, 32), &[], &mut ctrl), 0);
    assert_eq!(u32_at(&ctrl, 28), STATUS_NOT_SUPPORTED);
    prepare_sensor(&p, ctl, target);
    let map = NvfwdReq { a0: PAGE, a1: 1, ..request(NVFWD_OP_MMAP, target) };
    for a1 in [0, 4, (1 << 32) | 1] {
        assert_eq!(p.kick(NvfwdReq { a1, ..map }).ret, -libc::EINVAL);
    }
    assert_eq!(p.kick(NvfwdReq { a0: 2 * PAGE, ..map }).ret, -libc::EPERM);
    assert_eq!(p.kick(NvfwdReq { a1: 3, ..map }).ret, -libc::EPERM);
    p.begin(0, map, &[]);
    p.expect(PROXY_OP_WINDOW_MAP);
    assert_eq!(p.map_reply(-libc::ENOMEM).ret, -libc::ENOMEM);
    assert_eq!(p.kick(NvfwdReq { a1: 3, ..map }).ret, -libc::EPERM);
    p.begin(0, map, &[]);
    let req = p.expect(PROXY_OP_WINDOW_MAP);
    assert_eq!(
        NvfwdWindowMapReq::decode(&req.data).unwrap(),
        NvfwdWindowMapReq { offset: 0, len: PAGE, prot: 3, pgoff: 0 }
    );
    assert_eq!(req.fds.len(), 1);
    let page = File::from(req.fds.into_iter().next().unwrap());
    assert_eq!(page.metadata().unwrap().len(), PAGE);
    assert_eq!(read(&page, 0, PAGE as usize), vec![0; PAGE as usize]);
    assert!(page.set_len(0).is_err());
    // SAFETY: F_GETFD queries a received descriptor.
    assert_ne!(unsafe { libc::fcntl(page.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC, 0);
    let mapped = p.map_reply(0);
    assert_eq!((mapped.ret, mapped.a2, mapped.a3), (0, NVFWD_MAP_KNOWN | NVFWD_MAP_CACHED, 0));
    let unmap = NvfwdReq { a0: mapped.a3, a1: PAGE, ..request(NVFWD_OP_MUNMAP, 0) };
    assert_eq!(p.kick(NvfwdReq { a1: 2 * PAGE, ..unmap }).ret, -libc::EINVAL);
    p.begin(0, unmap, &[]);
    let restore = p.expect(PROXY_OP_WINDOW_RESTORE);
    assert!(restore.fds.is_empty());
    assert_eq!(
        NvfwdWindowRestoreReq::decode(&restore.data).unwrap(),
        NvfwdWindowRestoreReq { offset: 0, len: PAGE }
    );
    assert_eq!(p.map_reply(0).ret, 0);
    assert_eq!(p.kick(unmap).ret, -libc::EINVAL);
    // Success consumed the shadow setup. A retry now targets the device.
    p.begin(0, NvfwdReq { a1: 3, ..map }, &[]);
    p.expect(PROXY_OP_WINDOW_MAP);
    assert_eq!(p.map_reply(-libc::ENOMEM).ret, -libc::ENOMEM);
    let mut rm_unmap = allocation(0, 77);
    put32(&mut rm_unmap, 24, 999);
    assert_eq!(p.ioctl(ctl, cmd(ESC_RM_UNMAP_MEMORY, 32), &[], &mut rm_unmap), 0);
    assert_eq!(u32_at(&rm_unmap, 24), 0);
    let refused = p.kick(request(NVFWD_OP_REFUSED, 0));
    assert!(refused.ret > 0);
    let lines = String::from_utf8(read(&p.slots, NVFWD_HDR_SIZE as u64, refused.ret as usize)).unwrap();
    assert_eq!(lines, "REFUSED ioctl 0xff\nREFUSED ctrl 0x5555\n");
    assert_eq!(p.kick(request(NVFWD_OP_CLOSE, ctl)).ret, 0);
    p.reset();
    assert_eq!(p.kick(request(NVFWD_OP_POLL_ARM, target)).ret, -libc::EBADF);
    p.shutdown()
}
#[test]
fn proxy_refuses_multi_object_fd_controls_even_when_allowed() {
    let p = Peer::connect(|c| {
        fs::write(&c.allow, "ctrl 3d0a\nctrl 3d0b\nctrl 3d0c\nemuctrl 3d0c\n").unwrap();
    });
    let ctl = p.open(NVFWD_DEV_CTL);
    for (control, offset) in [(0x3d0a, 72), (0x3d0b, 0), (0x3d0c, 0)] {
        assert!(!FD_CONTROLS.iter().any(|&(key, _)| key == control));
        let mut data = [0; RM_CONTROL_BYTES + 80];
        put32(&mut data, RM_CONTROL_CMD, control);
        put32(&mut data, RM_CONTROL_PARAMS_SIZE, 80);
        let ptr = fix(NVFWD_FIX_PTR, RM_CONTROL_PARAMS as u32, RM_CONTROL_BYTES as u32);
        let fd = fix(NVFWD_FIX_FD, RM_CONTROL_BYTES as u32 + offset, ctl);
        for fixes in [&[ptr, fd][..], &[ptr][..]] {
            put32(&mut data, RM_CONTROL_STATUS, u32::MAX);
            assert_eq!(p.ioctl(ctl, cmd(ESC_RM_CONTROL, RM_CONTROL_BYTES), fixes, &mut data), 0);
            assert_eq!(u32_at(&data, RM_CONTROL_STATUS), STATUS_NOT_SUPPORTED);
        }
    }
    p.shutdown()
}
#[test]
fn proxy_display_register_emulation_and_free() {
    let p = Peer::connect(|_| {});
    let ctl = p.open(0);
    for (class, object) in [(CLASS_DISPLAY_COMMON, 101), (CLASS_DISP_SW, 102), (CLASS_MEMORY_REGISTERS, 103)]
    {
        let mut a = allocation(class, object);
        let mem = class == CLASS_MEMORY_REGISTERS;
        let command = if mem { cmd(ESC_RM_ALLOC_MEMORY, 56) } else { cmd(ESC_RM_ALLOC, 32) };
        let st = if mem { 40 } else { 28 };
        put32(&mut a, st, u32::MAX);
        assert_eq!(p.ioctl(ctl, command, &[], &mut a), 0);
        assert_eq!(u32_at(&a, st), 0);
        if mem {
            assert_eq!(u64_at(&a, 32), u64::from(u32::MAX))
        }
        assert_eq!(p.ioctl(ctl, command, &[], &mut a), 0);
        assert_eq!(u32_at(&a, st), STATUS_DUPLICATE_HANDLE);
        assert_eq!(p.ioctl(ctl, cmd(ESC_RM_FREE, 16), &[], &mut a), 0);
        assert_eq!(u32_at(&a, 12), 0);
    }
    let pin = p.kick(request(NVFWD_OP_PIN_HELD, 0));
    assert_eq!((pin.ret, pin.a3), (1, 0));
    assert_eq!(p.kick(request(NVFWD_OP_SHOW_RATE, 0)).a3, 0);
    assert_eq!(p.kick(request(NVFWD_OP_SHOW_READING, 0)).a3, 0);
    p.shutdown()
}
#[test]
fn live_map_blocks_duplicate_slot_but_allows_other_kicks() {
    let p = Peer::connect(|c| c.trace = true);
    let id = p.open(1);
    let map = NvfwdReq { a0: PAGE, a1: 3, ..request(NVFWD_OP_MMAP, id) };
    p.begin(0, map, &[]);
    let _ = p.expect(PROXY_OP_WINDOW_MAP);
    p.send(PROXY_OP_KICK, &0u32.to_le_bytes());
    let busy = p.expect(PROXY_OP_KICK_DONE);
    assert_eq!(u32_at(&busy.data, 4) as i32, -libc::EBUSY);
    p.begin(1, request(NVFWD_OP_OPEN, 0), &[]);
    assert_eq!(p.done(1).ret, 2);
    assert_eq!(p.map_reply(-libc::ENOMEM).ret, -libc::ENOMEM);
    p.begin(0, map, &[]);
    let retry = p.expect(PROXY_OP_WINDOW_MAP);
    assert_eq!(NvfwdWindowMapReq::decode(&retry.data).unwrap().offset, 0);
    assert_eq!(p.map_reply(0).a2, NVFWD_MAP_KNOWN | NVFWD_MAP_UNCACHED);
    p.send(PROXY_OP_RESET, &[]);
    let _ = p.expect(PROXY_OP_WINDOW_RESTORE);
    p.send(PROXY_OP_MAP_REPLY, &0i32.to_le_bytes());
    p.expect(PROXY_OP_RESET_DONE);
    p.shutdown()
}
#[test]
fn proxy_uvm_map_limits_exact_unmap_and_rollback() {
    let p = Peer::connect(|c| c.max_uvm = PAGE);
    let id = p.open(2);
    let mut init = [0u8; 16];
    assert_eq!(p.ioctl(id, UVM_INITIALIZE, &[], &mut init), -libc::ENOTTY);
    assert_eq!(init, [0; 16]);
    let map = NvfwdReq { a0: PAGE, a1: 3, a2: 1 << 20, a3: 1, ..request(NVFWD_OP_MMAP, id) };
    for a1 in [0, 4, (1 << 32) | 1] {
        assert_eq!(p.kick(NvfwdReq { a1, ..map }).ret, -libc::EINVAL);
    }
    for invalid in [0, 1, u64::MAX, 0x7ffffffff] {
        assert_eq!(p.kick(NvfwdReq { a2: invalid, ..map }).ret, -libc::EINVAL)
    }
    p.begin(0, map, &[]);
    let m = p.expect(PROXY_OP_UVM_MAP);
    let expected = NvfwdUvmMapReq { offset: 4 << 20, len: PAGE, address: 1 << 32 };
    assert_eq!(NvfwdUvmMapReq::decode(&m.data).unwrap(), expected);
    assert_eq!(m.fds.len(), 1);
    let r = p.map_reply(0);
    assert_eq!((r.ret, r.a2, r.a3), (0, 1 << 20, 4 << 20));
    assert_eq!(p.kick(map).ret, -libc::ENOMEM);
    let unmap = NvfwdReq { a0: 4 << 20, a1: PAGE, a2: 1, a3: 1 << 32, ..request(NVFWD_OP_MUNMAP, 0) };
    assert_eq!(p.kick(NvfwdReq { a3: 1 << 33, ..unmap }).ret, -libc::EINVAL);
    for status in [-libc::EBUSY, 0] {
        p.begin(0, unmap, &[]);
        let m = p.expect(PROXY_OP_UVM_UNMAP);
        assert_eq!(NvfwdUvmMapReq::decode(&m.data).unwrap(), expected);
        assert!(m.fds.is_empty());
        assert_eq!(p.map_reply(status).ret, status);
    }
    p.shutdown()
}

#[test]
fn a_doorbell_mapped_for_writing_alone_can_be_read_by_the_vmm() {
    let p = Peer::connect(|_| {});
    let id = p.open(1);
    p.begin(0, NvfwdReq { a0: PAGE, a1: libc::PROT_WRITE as u64, ..request(NVFWD_OP_MMAP, id) }, &[]);
    let map = p.expect(PROXY_OP_WINDOW_MAP);
    assert_eq!(NvfwdWindowMapReq::decode(&map.data).unwrap().prot, 3);
    assert_eq!(p.map_reply(0).ret, 0);
    p.shutdown()
}
#[test]
fn a_reset_closes_the_files_before_it_unmaps_anything() {
    let dir = tempdir().unwrap();
    let engine = test_engine(cfg(dir.path()));
    let (ours, theirs) = UnixStream::pair().unwrap();
    let proxy = Proxy::new(ours);
    let bar = buffer(NVFWD_SLOTS_BAR_SIZE);
    let slots = Slots::new(&bar).unwrap();
    let mut b = Bounce::new().unwrap();
    let mut ask = |r: NvfwdReq| engine.handle(&proxy, &mut { r }, &mut b).unwrap() as u32;
    let ids = [NVFWD_DEV_GPU, NVFWD_DEV_UVM]
        .map(|kind| ask(NvfwdReq { a0: kind.into(), ..request(NVFWD_OP_OPEN, 0) }));
    thread::scope(|scope| {
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        scope.spawn(|| proxy.read_commands(&slots, &engine, tx));
        // What was asked, and how many files were open by then. It answers whatever comes, as the engine waits.
        let vmm = scope.spawn(|| {
            [(); 4].map(|()| {
                let op = recv_frame(&theirs).unwrap().unwrap().op;
                let open = ids.iter().filter(|id| engine.fds.hold(**id).is_ok()).count();
                send_frame(&theirs, PROXY_OP_MAP_REPLY, &0i32.to_le_bytes(), &[]).unwrap();
                (op, open)
            })
        });
        ask(NvfwdReq { a0: PAGE, a1: 3, ..request(NVFWD_OP_MMAP, ids[0]) });
        ask(NvfwdReq { a0: PAGE, a1: 3, a2: 1 << 20, a3: 1, ..request(NVFWD_OP_MMAP, ids[1]) });
        engine.reset(&proxy).unwrap();
        let maps = [(PROXY_OP_WINDOW_MAP, 2), (PROXY_OP_UVM_MAP, 2)];
        let unmaps = [(PROXY_OP_WINDOW_RESTORE, 0), (PROXY_OP_UVM_UNMAP, 0)];
        let asked = vmm.join().unwrap();
        theirs.shutdown(std::net::Shutdown::Both).unwrap();
        assert_eq!(asked[..], [maps, unmaps].concat());
    });
}

#[test]
fn show_buffer_surface_frame_and_viewer_feedback() {
    let p = Peer::connect(|c| c.show = Some(c.sock.with_file_name("show.sock")));
    let dir = p.dir.path();
    let viewer = UnixStream::connect(dir.join("show.sock")).unwrap();
    viewer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let id = p.open(1);
    p.begin(0, NvfwdReq { a0: PAGE, a1: 3, ..request(NVFWD_OP_MMAP, id) }, &[]);
    let mut window = p.expect(PROXY_OP_WINDOW_MAP);
    let pixels = File::from(window.fds.pop().unwrap());
    assert_eq!(p.map_reply(0).ret, 0);
    pixels.write_all_at(b"PIXEL", 0).unwrap();
    let r = NvfwdReq { a1: 16 | (16 << 32), a2: 64, a3: PAGE, ..request(NVFWD_OP_SHOW_BUFFER, id) };
    assert_eq!(p.kick(NvfwdReq { a2: 60, ..r }).ret, -libc::EINVAL);
    for a0 in 0..5 {
        assert_eq!(p.kick(NvfwdReq { a0, ..r }).ret, 0)
    }
    let mut ring = [0; 16];
    let mut fds = Vec::new();
    assert!(server::receive(&viewer, &mut ring, &mut fds).unwrap());
    assert_eq!((u32_at(&ring, 0), u32_at(&ring, 4), u32_at(&ring, 8), u32_at(&ring, 12)), (16, 16, 64, 5));
    assert_eq!(fds.len(), 5);
    assert_eq!(read(&File::from(fds.pop().unwrap()), 0, 5), b"PIXEL");
    fds.clear();
    let format = u32::from_le_bytes(*b"XR24");
    assert_eq!(
        p.kick(NvfwdReq {
            op: NVFWD_OP_SHOW_SURFACE,
            a0: surface_id(9, 0, false, 3, 0),
            a2: 64 | ((format as u64) << 32),
            ..r
        })
        .ret,
        0
    );
    let mut surface = [0; 32];
    assert!(server::receive(&viewer, &mut surface, &mut fds).unwrap());
    assert_eq!(fds.len(), 1);
    assert_eq!((u32_at(&surface, 12), u32_at(&surface, 16)), (0x109, format));
    assert_eq!(u64_at(&surface, 20), 0x0300000000606013);
    let display = fs::OpenOptions::new().read(true).write(true).open(dir.join("show.display")).unwrap();
    display.write_all_at(&2u32.to_le_bytes(), 0x48).unwrap();
    let next = request(NVFWD_OP_SHOW_NEXT, 0);
    assert_eq!(p.kick(next).ret, 2);
    assert_eq!(u32_at(&read(&display, 0x50, 4), 0), 4);
    let frame = NvfwdReq { a0: 2 | (108 << 8), ..request(NVFWD_OP_SHOW_FRAME, 0) };
    assert_eq!(p.kick(frame).ret, 0);
    assert_eq!(u64_at(&read(&display, 0x40, 8), 0), 0x102);
    assert_eq!(u64_at(&read(&display, 0x90, 8), 0), 108);
    assert_eq!(u32_at(&read(&display, 0x50, 4), 0), 0);
    display.write_all_at(&31u32.to_le_bytes(), 0x48).unwrap();
    assert_eq!(p.kick(next).ret, -libc::EAGAIN);
    for (op, at, value) in [(NVFWD_OP_SHOW_READING, 0x58, 108u64), (NVFWD_OP_SHOW_RATE, 0x60, 16666667)] {
        display.write_all_at(&value.to_le_bytes(), at).unwrap();
        assert_eq!(p.kick(request(op, 0)).a3, value)
    }
    assert_eq!(p.kick(NvfwdReq { a0: 32, ..frame }).ret, -libc::EINVAL);
    p.shutdown()
}
#[test]
fn proxy_rejects_bad_hello_descriptors_and_span() {
    let dir = tempdir().unwrap();
    for bad in 0..9 {
        let prepared = Prepared::new(cfg(dir.path())).unwrap();
        let (stream, server) = UnixStream::pair().unwrap();
        let mut fds = [buffer(2 * PAGE), buffer(NVFWD_SLOTS_BAR_SIZE), buffer(PAGE), eventfd().unwrap()];
        let mut hello = hello();
        match bad {
            0..=2 => fds[bad] = tempfile::tempfile().unwrap().into(),
            3 => fds[2] = buffer(2 * PAGE),
            4 => hello.ram_spans[0].mem_offset = PAGE * 3,
            5 => hello.version = 9,
            7 => fds[3] = buffer(PAGE),
            8 => fds[0] = fds[1].try_clone().unwrap(),
            _ => {}
        }
        let n = if bad == 6 { 3 } else { 4 };
        send_frame(&stream, PROXY_OP_HELLO, &hello.encode(), &fds.each_ref().map(AsRawFd::as_raw_fd)[..n])
            .unwrap();
        drop(stream);
        assert!(prepared.serve(server).is_err());
    }
}
#[test]
fn proxy_fragmented_stream_and_truncated_frames() {
    let (mut client, server) = UnixStream::pair().unwrap();
    let header = guesthouse_gpu_worker_proto::WorkerFrameHeader::new(PROXY_OP_MSI_STATE, 0, 4).to_bytes();
    client.write_all(&header[..3]).unwrap();
    let fd = buffer(PAGE);
    server::send_rights(&client, &header[3..], &[fd.as_raw_fd()]).unwrap();
    client.write_all(&1u32.to_le_bytes()).unwrap();
    let f = recv_frame(&server).unwrap().unwrap();
    assert_eq!(f.fds.len(), 1);
    assert_eq!(f.op, PROXY_OP_MSI_STATE);
    client.write_all(&header[..4]).unwrap();
    drop(client);
    assert!(recv_frame(&server).is_err());
}
#[test]
fn proxy_eof_cancels_pending_map() {
    let peer = Peer::connect(|_| {});
    let fd = peer.open(1);
    peer.begin(0, NvfwdReq { a0: PAGE, a1: 3, ..request(NVFWD_OP_MMAP, fd) }, &[]);
    peer.expect(PROXY_OP_WINDOW_MAP);
    drop(peer.stream);
    peer.worker.join().unwrap().unwrap();
}
#[test]
fn proxy_invalid_slot_unknown_operation_and_invalid_fix_count() {
    let peer = Peer::connect(|_| {});
    peer.send(PROXY_OP_KICK, &16u32.to_le_bytes());
    assert_eq!(u32_at(&peer.expect(PROXY_OP_KICK_DONE).data, 4) as i32, -libc::EINVAL);
    assert_eq!(peer.kick(request(1000, 0)).ret, -libc::ENOSYS);
    let req = NvfwdReq { nfix: 129, ..request(NVFWD_OP_IOCTL, 0) };
    assert_eq!(peer.kick(req).ret, -libc::EINVAL);
    peer.shutdown()
}
#[test]
fn proxy_allow_reload_and_over_limit_status() {
    let p = Peer::connect(|c| c.max_objects = 1);
    let fd = p.open(0);
    let mut data = allocation(CLASS_DISPLAY_COMMON, 101);
    assert_eq!(p.ioctl(fd, cmd(ESC_RM_ALLOC, 32), &[], &mut data), 0);
    assert_eq!(u32_at(&data, 28), STATUS_INSUFFICIENT_RESOURCES);
    let mut file = File::create(p.dir.path().join("allow")).unwrap();
    writeln!(file, "ioctl 0x54").unwrap();
    file.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(100)).unwrap();
    p.open(1);
    assert_eq!(p.ioctl(fd, cmd(ESC_RM_ALLOC_CONTEXT_DMA2, 56), &[], &mut data), 0);
    assert_eq!(u32_at(&data, 48), STATUS_INSUFFICIENT_RESOURCES);
    let r = p.kick(request(NVFWD_OP_REFUSED, 0));
    assert_eq!(read(&p.slots, NVFWD_HDR_SIZE as u64, r.ret as usize), b"OVER limit 0x54\n");
    p.shutdown()
}

#[test]
fn a_viewer_that_comes_while_no_file_can_be_opened_is_taken_later() {
    const ALONE: &str = "NVFWD_TEST_ALONE";
    if std::env::var_os(ALONE).is_none() {
        // The limit is the whole process's, so not in one with other tests.
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::proxy::a_viewer_that_comes_while_no_file_can_be_opened_is_taken_later"])
            .env(ALONE, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("show.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let _viewers = [UnixStream::connect(&path).unwrap(), UnixStream::connect(&path).unwrap()];
    let limit = |soft| {
        let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: both calls take one live rlimit.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut l), 0);
            let old = std::mem::replace(&mut l.rlim_cur, soft);
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &l), 0);
            old
        }
    };
    let old = limit(0);
    thread::scope(|scope| {
        let (tell, taken) = std::sync::mpsc::channel();
        let accepting = scope.spawn(|| show::for_each_viewer(&listener, move |v| tell.send(v).unwrap()));
        assert!(taken.recv_timeout(Duration::from_millis(250)).is_err());
        assert!(!accepting.is_finished(), "no more viewers after this one");
        limit(old);
        for _ in 0..2 {
            taken.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        // SAFETY: a live socket of this test's own.
        unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
        accepting.join().unwrap();
    });
}
