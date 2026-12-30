// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Calls made of chance, near enough to real ones that many get as far as the driver. The driver here
//! looks at what it is handed as the real one would: every pointer it would follow has to lie in the
//! worker's own copy, with room for what it reads, and every file has to be one that is open.

use super::*;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const CALLS: usize = 60_000;
static STATE: AtomicU64 = AtomicU64::new(0);
static REACHED: AtomicU64 = AtomicU64::new(0);
static WORKED: AtomicU64 = AtomicU64::new(0);

fn step(state: &AtomicU64) -> u64 {
    let mut x = state.load(Relaxed);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    state.store(x, Relaxed);
    x
}

struct Chance(AtomicU64);
impl Chance {
    fn below(&self, n: usize) -> usize {
        (step(&self.0) >> 16) as usize % n
    }
    fn one_in(&self, n: usize) -> bool {
        self.below(n) == 0
    }
    fn of<T: Copy>(&self, all: &[T]) -> T {
        all[self.below(all.len())]
    }
    /// A few numbers, so that calls name what earlier ones made.
    fn handle(&self) -> u32 {
        self.below(6) as u32
    }
    fn size(&self) -> u64 {
        self.of(&[0, 1, PAGE - 1, PAGE, 5 * PAGE, 1 << 31, u64::MAX - 1, u64::MAX])
    }
}

fn pointer(area: &[u8], at: usize, bytes: u64) {
    let p = u64_at(area, at);
    let start = area.as_ptr() as u64;
    let end = start + area.len() as u64;
    assert!(p == 0 || (p >= start && p <= end && bytes <= end - p), "{p:#x} for {bytes} at {at}");
}
fn file(area: &[u8], at: usize) {
    let fd = u32_at(area, at) as i32;
    // SAFETY: F_GETFD takes any number and only answers for it.
    assert!(fd == -1 || unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0, "{fd} at {at}");
}

fn look(fd: RawFd, cmd: u32, data: *mut u8) -> i32 {
    REACHED.fetch_add(1, Relaxed);
    // SAFETY: F_GETFD as above. The engine hands over its whole buffer, which nothing else uses now.
    assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
    let area = unsafe { std::slice::from_raw_parts_mut(data, NVFWD_DATA_SIZE) };
    if let Some(&(_, _, at)) = UVM_CALLS.iter().find(|row| row.0 == cmd) {
        if at >= 0 {
            file(area, at as usize);
        }
        if cmd == UVM_INITIALIZE {
            assert_eq!(area[0] & 6, 6, "shared between processes, and no pageable memory");
        }
        // Most of them put a status of 0 where the guest had what it liked.
        if step(&STATE) >> 32 & 7 != 0 {
            let status = [(33, 9260), (34, 8), (68, 9240), (73, 16)];
            status.iter().filter(|row| row.0 == cmd).for_each(|row| put32(area, row.1, 0));
        }
        return 0;
    }
    let call = Call::parse(cmd, area).unwrap();
    let at = call.at;
    if at != 0 {
        assert_eq!(u64_at(area, RM_XFER_POINTER), data as u64 + at as u64);
    }
    match call.nr {
        ESC_RM_CONTROL => {
            let (what, n) = (u32_at(area, at + RM_CONTROL_CMD), u32_at(area, at + RM_CONTROL_PARAMS_SIZE));
            pointer(area, at + RM_CONTROL_PARAMS, n.into());
            let params = u64_at(area, at + RM_CONTROL_PARAMS);
            if params != 0 {
                let base = (params - data as u64) as usize;
                for &(_, off) in FD_CONTROLS.iter().filter(|row| row.0 == what) {
                    file(area, base + off);
                }
                for &(_, ptr, count, width, each) in EMBEDDED.iter().filter(|row| row.0 == what) {
                    let mut n = [0; 8];
                    n[..width].copy_from_slice(&area[base + count..base + count + width]);
                    pointer(area, base + ptr, u64::from_le_bytes(n) * each);
                }
            }
        }
        ESC_RM_ALLOC => {
            let class = u32_at(area, at + RM_ALLOC_CLASS);
            pointer(area, at + RM_ALLOC_PARAMS, Branch::V615.class_size(class) as u64);
            if call.size == RM_ALLOC_LONG_BYTES {
                pointer(area, at + RM_ALLOC_RIGHTS, 4);
            }
            let params = u64_at(area, at + RM_ALLOC_PARAMS);
            if params != 0 && matches!(class, CLASS_EVENT | CLASS_OS_EVENT) {
                let data = (params - data as u64) as usize + RM_EVENT_DATA;
                file(area, data);
                assert_eq!(u32_at(area, data + 4), 0, "the other half of the file's number");
            }
        }
        ESC_RM_ALLOC_MEMORY => {
            file(area, at + RM_MEMORY_FD);
            if u32_at(area, at + RM_MEMORY_CLASS) != CLASS_OS_DESCRIPTOR {
                pointer(area, at + RM_MEMORY_POINTER, 0);
            }
        }
        ESC_RM_MAP_MEMORY => file(area, at + RM_MAP_FD),
        ESC_REGISTER_FD => file(area, at),
        ESC_ALLOC_OS_EVENT | ESC_FREE_OS_EVENT => file(area, at + RM_OS_EVENT_FD),
        ESC_RM_IDLE_CHANNELS => {
            for list in [RM_IDLE_CLIENTS, RM_IDLE_DEVICES, RM_IDLE_CHANNELS] {
                pointer(area, at + list, u64::from(u32_at(area, at + RM_IDLE_COUNT)) * 4);
            }
        }
        _ => {}
    }
    let Some(status) = call.status() else { return 0 };
    match step(&STATE) >> 32 & 7 {
        0 => return -libc::EIO,
        1 => put32(area, status, STATUS_NOT_SUPPORTED),
        _ => {
            WORKED.fetch_add(1, Relaxed);
            put32(area, status, STATUS_OK);
            // The driver picks a handle where the guest left that to it, and may give more than was asked for.
            if call.nr == ESC_RM_ALLOC && u32_at(area, at + RM_ALLOC_OBJECT) == 0 {
                put32(area, at + RM_ALLOC_OBJECT, 0xc1d0_0000 | (step(&STATE) >> 32 & 7) as u32);
            }
            if call.nr == ESC_RM_VID_HEAP_CONTROL {
                put32(area, at + RM_VID_HEAP_MEMORY, (step(&STATE) >> 32 & 15) as u32);
                put64(area, at + RM_VID_HEAP_SIZE, step(&STATE) >> (step(&STATE) >> 58));
            }
        }
    }
    0
}

fn call(c: &Chance, controls: &[u32], uvm: bool) -> (NvfwdReq, Vec<u8>) {
    let mut data = vec![0u8; 8000 + c.below(9000)];
    for _ in 0..c.below(40) {
        let at = c.below(data.len() / 4) * 4;
        put32(&mut data, at, c.handle());
    }
    let mut r = NvfwdReq { op: NVFWD_OP_IOCTL, len: data.len() as u32, ..NvfwdReq::default() };
    let mut fixes: Vec<(u32, usize, usize)> = Vec::new();
    if uvm {
        let (cmd, _, at) = c.of(UVM_CALLS);
        r.cmd = if c.one_in(2) { c.of(&[33, 34, 68, 73, 73]) } else { cmd };
        let at = UVM_CALLS.iter().find(|row| row.0 == r.cmd).map_or(at, |row| row.2);
        put64(&mut data, 0, PAGE * c.below(6) as u64);
        put64(&mut data, 8, PAGE * c.below(4) as u64);
        if data.len() > 9264 {
            put32(&mut data, 9252, c.handle());
            put32(&mut data, 9256, c.handle());
        }
        if at >= 0 && !c.one_in(4) {
            fixes.push((NVFWD_FIX_FD, at as usize, 1 + c.below(5)));
        }
    } else {
        let (nr, size) = c.of(&[
            (ESC_RM_ALLOC, RM_ALLOC_SHORT_BYTES),
            (ESC_RM_ALLOC, RM_ALLOC_LONG_BYTES),
            (ESC_RM_CONTROL, RM_CONTROL_BYTES),
            (ESC_RM_CONTROL, RM_CONTROL_BYTES),
            (ESC_RM_ALLOC_MEMORY, RM_MEMORY_BYTES),
            (ESC_RM_FREE, RM_FREE_BYTES),
            (ESC_RM_DUP_OBJECT, RM_DUP_BYTES),
            (ESC_RM_VID_HEAP_CONTROL, RM_VID_HEAP_BYTES),
            (ESC_RM_MAP_MEMORY, RM_MAP_BYTES),
            (ESC_RM_MAP_MEMORY_DMA, 64),
            (ESC_RM_ALLOC_CONTEXT_DMA2, RM_DMA_BYTES),
            (ESC_RM_IDLE_CHANNELS, 56),
            (ESC_ALLOC_OS_EVENT, 16),
            (ESC_REGISTER_FD, 4),
            (0xc8, 72 * 32),
            (0xd4, 4 * c.below(9)),
        ]);
        let at = if c.one_in(5) { RM_XFER_BYTES } else { 0 };
        r.cmd = cmd(nr, size);
        if at != 0 {
            r.cmd = cmd(ESC_XFER, RM_XFER_BYTES);
            put32(&mut data, RM_XFER_CMD, nr);
            put32(&mut data, RM_XFER_SIZE, size as u32);
            fixes.push((NVFWD_FIX_PTR, RM_XFER_POINTER, RM_XFER_BYTES));
        }
        for word in 0..3.min(size / 4) {
            put32(&mut data, at + 4 * word, c.handle());
        }
        let params = 4096;
        match nr {
            ESC_RM_ALLOC => {
                let class = if c.one_in(3) { 0 } else { c.of(CLASS_SIZES_615).0 };
                put32(&mut data, at + RM_ALLOC_CLASS, class);
                put64(&mut data, params + RM_MEMORY_PARAMS_SIZE, c.size());
                if matches!(class, CLASS_EVENT | CLASS_OS_EVENT) {
                    put32(&mut data, params + RM_EVENT_KIND, CLASS_OS_EVENT);
                    put64(&mut data, params + RM_EVENT_DATA, u64::MAX);
                    fixes.push((NVFWD_FIX_FD, params + RM_EVENT_DATA, 1 + c.below(5)));
                }
                fixes.push((NVFWD_FIX_PTR, at + RM_ALLOC_PARAMS, params));
            }
            ESC_RM_CONTROL => {
                let what = if c.one_in(3) { c.of(EMBEDDED).0 } else { c.of(controls) };
                let n = c.of(&[4, 24, 72, 128, 384, 1100, 3076]);
                put32(&mut data, at + RM_CONTROL_CMD, what);
                put32(&mut data, at + RM_CONTROL_PARAMS_SIZE, n);
                fixes.push((NVFWD_FIX_PTR, at + RM_CONTROL_PARAMS, params));
                for &(_, off) in FD_CONTROLS.iter().filter(|row| row.0 == what) {
                    fixes.push((NVFWD_FIX_FD, params + off, 1 + c.below(5)));
                }
                for &(_, ptr, ..) in EMBEDDED.iter().filter(|row| row.0 == what) {
                    fixes.push((NVFWD_FIX_PTR, params + ptr, c.below(data.len() + 9)));
                }
            }
            ESC_RM_ALLOC_MEMORY => {
                let class = c.of(&[CLASS_MEMORY_SYSTEM, CLASS_MEMORY_LOCAL, CLASS_OS_DESCRIPTOR]);
                put32(&mut data, at + RM_MEMORY_CLASS, class);
                put64(&mut data, at + RM_MEMORY_LIMIT, c.of(&[0, PAGE - 1, PAGE, u64::MAX, c.size()]));
                let kind = if class == CLASS_OS_DESCRIPTOR { NVFWD_FIX_PAGES } else { NVFWD_FIX_PTR };
                put32(&mut data, params, c.below(4) as u32);
                put64(&mut data, params + 8, c.of(&[0, 8, PAGE]));
                for run in 0..3 {
                    put64(&mut data, params + 16 + 16 * run, c.of(&[0, PAGE, 1 << 32, 7 * PAGE, u64::MAX]));
                    put64(&mut data, params + 24 + 16 * run, c.of(&[PAGE, PAGE, 2 * PAGE, 0, u64::MAX]));
                }
                fixes.push((kind, at + RM_MEMORY_POINTER, params));
            }
            ESC_RM_VID_HEAP_CONTROL => {
                put32(&mut data, at + RM_VID_HEAP_FUNCTION, c.of(&[2, 2, 3, 4, 5, 6]));
                put64(&mut data, at + RM_VID_HEAP_SIZE, c.size());
            }
            ESC_RM_MAP_MEMORY => fixes.push((NVFWD_FIX_FD, at + RM_MAP_FD, 1 + c.below(5))),
            ESC_RM_IDLE_CHANNELS => {
                put32(&mut data, at + RM_IDLE_COUNT, c.of(&[0, 1, 5, 4000, u32::MAX]));
                for list in [RM_IDLE_CLIENTS, RM_IDLE_DEVICES, RM_IDLE_CHANNELS] {
                    fixes.push((NVFWD_FIX_PTR, at + list, params));
                }
            }
            _ => {}
        }
    }
    // Some of it wrong in a way no guest of ours makes it.
    if c.one_in(6) && !fixes.is_empty() {
        let i = c.below(fixes.len());
        match c.below(4) {
            0 => fixes[i].2 = c.of(&[0, 40, data.len() - 1, data.len(), u32::MAX as usize]),
            1 => fixes[i].1 = c.below(data.len()),
            2 => fixes[i].0 = c.below(4) as u32,
            _ => _ = fixes.remove(i),
        }
    }
    if c.one_in(20) {
        r.len = c.below(data.len()) as u32;
    }
    r.nfix = fixes.len() as u32;
    for (to, (kind, at, target)) in r.fix.iter_mut().zip(fixes) {
        *to = fix(kind, at as u32, target as u32);
    }
    (r, data)
}

#[test]
fn no_call_reaches_the_driver_with_a_pointer_or_a_file_of_the_guests() {
    let seed = 0x9e37_79b9_7f4a_7c15;
    let c = Chance(AtomicU64::new(seed));
    STATE.store(seed.rotate_left(17), Relaxed);
    let dir = tempdir().unwrap();
    let config = cfg(dir.path());
    let list = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guest/linux/allow.txt");
    let list = fs::read_to_string(list).unwrap();
    fs::write(&config.allow, &list).unwrap();
    let controls: Vec<u32> = list
        .lines()
        .filter_map(|l| l.strip_prefix("ctrl 0x")?.split(' ').next())
        .map(|n| u32::from_str_radix(n, 16).unwrap())
        .collect();
    let mut engine = test_engine(Config { max_objects: 40, max_vram: 1 << 32, ..config });
    engine.driver = look;
    let (stream, _peer) = UnixStream::pair().unwrap();
    let proxy = Proxy::new(stream);
    let bar = File::from(buffer(NVFWD_SLOTS_BAR_SIZE));
    let slots = Slots::new(&bar).unwrap();
    let mut b = Bounce::new().unwrap();
    let own = b.ptr() as u64..b.ptr() as u64 + NVFWD_DATA_SIZE as u64;
    let mut kinds = [None; 8];
    for n in 0..CALLS {
        let uvm = c.one_in(6);
        let (mut r, data) = match c.below(50) {
            0 => (NvfwdReq { op: NVFWD_OP_OPEN, a0: c.below(4) as u64, ..Default::default() }, vec![]),
            1 => (NvfwdReq { op: NVFWD_OP_CLOSE, ..Default::default() }, vec![]),
            2 => (
                NvfwdReq { op: c.below(20) as u32, a0: c.size(), a1: c.size(), ..Default::default() },
                vec![],
            ),
            _ => call(&c, &controls, uvm),
        };
        if r.op == NVFWD_OP_MMAP || r.op == NVFWD_OP_MUNMAP {
            continue; // these ask the VMM, see proxy.rs
        }
        r.fdid = c.of(&[1, 2, 3, 4, 5, 0, 4095, 4096, u32::MAX]);
        let fit =
            |id: &u32| kinds[*id as usize].is_some_and(|kind| (kind == u64::from(NVFWD_DEV_UVM)) == uvm);
        if r.op == NVFWD_OP_IOCTL && !c.one_in(8) {
            r.fdid = (1..8).find(fit).unwrap_or(r.fdid);
        }
        if r.op == NVFWD_OP_OPEN && engine.fds.hold(6).is_ok() {
            r = NvfwdReq { op: NVFWD_OP_CLOSE, fdid: 1 + c.below(6) as u32, ..Default::default() };
        }
        bar.write_all_at(&r.encode(), 0).unwrap();
        bar.write_all_at(&data, NVFWD_HDR_SIZE as u64).unwrap();
        let lease = slots.enter(0).unwrap();
        let Ok(mut taken) = lease.take(&mut b) else { continue };
        taken.ret = engine.handle(&proxy, &mut taken, &mut b).unwrap_or_else(|e| e);
        lease.finish(&taken, &mut b);
        match taken.op {
            NVFWD_OP_OPEN if taken.ret > 0 => kinds[taken.ret as usize] = Some(taken.a0),
            NVFWD_OP_CLOSE if taken.fdid < 8 => kinds[taken.fdid as usize] = None,
            _ => {}
        }
        if taken.op == NVFWD_OP_IOCTL && taken.ret >= 0 {
            let back = read(&bar, NVFWD_HDR_SIZE as u64, r.len as usize);
            for at in 0..back.len().saturating_sub(7) {
                assert!(
                    !own.contains(&u64_at(&back, at)),
                    "call {n} told the guest an address of the worker's"
                );
            }
        }
    }
    let (reached, worked) = (REACHED.load(Relaxed), WORKED.load(Relaxed));
    assert!(
        reached > 10_000 && worked > 3_000,
        "only {reached} calls got to the driver, {worked} worked there"
    );
    engine.fds.reset();
    let o = engine.fds.objects.lock().unwrap();
    assert_eq!((o.count(), o.bytes(Memory::Video), o.bytes(Memory::System)), (0, 0, 0));
    drop(o);
    let mut whole = [0; 32];
    put32(&mut whole, 0, 1);
    put64(&mut whole, 24, PAGE);
    assert!(engine.ram.map(&whole, PAGE).is_some(), "the pages given to the driver came back");
}
