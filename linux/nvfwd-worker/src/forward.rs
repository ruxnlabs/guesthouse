// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Dispatch a single private call. Driver calls run without the policy,
//! object, or descriptor-table locks, so a blocking ioctl on one slot
//! need not prevent completion on another.
use crate::{
    Config,
    accounting::{Account, UvmCall},
    allow::{Kind, Policy},
    bounce::Bounce,
    callrate::CallRate,
    clients,
    fds::{Card, Fds, Held},
    maps::Map,
    objects::{Charge, Info, Memory, Objects},
    proto::*,
    rmargs::{self, Call, Fields},
    runs::{Pinned, Ram},
    server::Proxy,
    show::Show,
    tables::*,
    window::Window,
};
use std::io::Write;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Mutex, atomic::Ordering};
use std::time::Instant;

pub struct Engine {
    pub cfg: Config,
    pub card: Card,
    pub policy: Mutex<Policy>,
    pub fds: Fds,
    pub window: Mutex<Window>,
    pub ram: Ram,
    pub rate: CallRate,
    pub show: Option<Show>,
    /// Makes a call that has passed every check. A test has one of its own here.
    pub driver: fn(RawFd, u32, *mut u8) -> i32,
}

impl Engine {
    pub fn reset(&self, proxy: &Proxy) -> Result<(), i32> {
        // The files first: with its client gone, work the guest left on the card has ended before the
        // memory it writes to is unmapped. The other way round is a fault on the card.
        self.fds.reset();
        self.window.lock().unwrap().reset(proxy)?;
        *self.fds.objects.lock().unwrap() =
            Objects::new(self.cfg.max_objects, self.cfg.max_vram, self.cfg.max_sysmem);
        if let Some(show) = &self.show {
            show.reset()
        }
        Ok(())
    }
    fn open(&self, r: &NvfwdReq) -> Result<i32, i32> {
        self.rate.throttle();
        let id = self.fds.open(&self.cfg, r.a0, r.a1 != 0)?;
        let stats = if self.cfg.trace
            && let Ok(window) = self.window.try_lock()
        {
            let maps = window.maps.count();
            let o = self.fds.objects.lock().unwrap();
            Some((o.count(), maps, o.bytes(Memory::Video), o.bytes(Memory::System)))
        } else {
            None
        };
        let mut policy = self.policy.lock().unwrap();
        // Keep the last complete policy if a replacement is not yet readable.
        let _ = policy.reload();
        if let Some((count, maps, vram, sysmem)) = stats {
            let _ = writeln!(
                policy.log,
                "S objects={count} maps={maps} vram={vram} sysmem={sysmem} throttled={}",
                self.rate.throttled.load(Ordering::Relaxed)
            );
        }
        Ok(id)
    }
    fn mmap(&self, proxy: &Proxy, r: &mut NvfwdReq) -> Result<i32, i32> {
        let file = self.fds.hold(r.fdid).map_err(|_| -libc::EINVAL)?;
        let uvm = file.kind == NVFWD_DEV_UVM;
        // Before the lock, as every other mapping would wait for this one's turn.
        self.rate.throttle();
        let mut window = self.window.lock().unwrap();
        window.validate(r, uvm)?;
        let mut fd = file.fd;
        let mut cache = NVFWD_MAP_CACHED;
        let mut sensor = false;
        if !uvm {
            {
                let s = self.fds.sensors.lock().unwrap();
                sensor = s.has_mapping(file.id);
                if sensor {
                    fd = s.page.as_raw_fd()
                }
            }
            if !sensor {
                cache = file.mapping(r)?
            }
        }
        let pgoff = r.a2;
        let result = window.map(proxy, r, fd, cache, sensor);
        if result.is_ok() && !uvm {
            // A shadow map does not consume a pending driver mapping.
            if sensor {
                self.fds.sensors.lock().unwrap().take_mapping(file.id);
            } else {
                file.consume_mapping();
            }
        }
        drop(window);
        if self.cfg.trace {
            let _ = writeln!(
                self.policy.lock().unwrap().log,
                "M fd={} len={:#x} prot={} pgoff={pgoff:#x} win={:#x} ret={}",
                file.id,
                r.a0,
                r.a1,
                r.a3,
                result.err().unwrap_or(0)
            );
        }
        result?;
        Ok(0)
    }
    pub fn handle(&self, proxy: &Proxy, r: &mut NvfwdReq, b: &mut Bounce) -> Result<i32, i32> {
        match r.op {
            NVFWD_OP_OPEN => self.open(r),
            NVFWD_OP_CLOSE => {
                self.fds.close(r.fdid);
                Ok(0)
            }
            NVFWD_OP_IOCTL => {
                let file = self.fds.hold(r.fdid)?;
                self.ioctl(r, b, &file)
            }
            NVFWD_OP_MMAP => self.mmap(proxy, r),
            NVFWD_OP_MUNMAP => {
                let m = Map { offset: r.a0, len: r.a1, address: (r.a2 != 0).then_some(r.a3) };
                self.window.lock().unwrap().unmap(proxy, m)?;
                Ok(0)
            }
            NVFWD_OP_POLL | NVFWD_OP_POLL_ARM => {
                let arm = r.op == NVFWD_OP_POLL_ARM;
                let file = match self.fds.hold(r.fdid) {
                    Ok(f) => f,
                    Err(_) if !arm => return Ok(0),
                    Err(e) => return Err(e),
                };
                Ok(self.fds.wake.poll(file.id, file.fd, r.a0, arm))
            }
            NVFWD_OP_REFUSED => Ok(self.policy.lock().unwrap().refused(b.data_mut())),
            NVFWD_OP_PIN_HELD => {
                let o = self.fds.objects.lock().unwrap();
                r.a3 = o.released;
                Ok(i32::from(o.held(r.a0)))
            }
            NVFWD_OP_SHOW_BUFFER..=NVFWD_OP_SHOW_RATE => {
                if let Some(show) = &self.show {
                    let file = self.fds.hold(r.fdid).ok();
                    show.handle(r, file.as_ref(), &self.fds.objects)
                } else if matches!(r.op, NVFWD_OP_SHOW_READING | NVFWD_OP_SHOW_RATE) {
                    r.a3 = 0;
                    Ok(0)
                } else {
                    Err(-libc::EINVAL)
                }
            }
            _ => Err(-libc::ENOSYS),
        }
    }

    fn note(&self, outcome: &'static str, k: Kind, v: u32) {
        self.policy.lock().unwrap().note(outcome, k, v)
    }

    // With no RM, create a synthetic root solely for local emulation.
    fn local_root(&self, client: u32, file: u32) {
        if !self.cfg.nogpu {
            return;
        }
        let mut o = self.fds.objects.lock().unwrap();
        if !o.has_client(client) && o.claim(Charge::default()) {
            o.add(
                Charge::default(),
                0,
                Info { client, parent: client, object: client, file, local: true, ..Info::default() },
            );
        }
    }
    fn display(&self, file: u32, c: Call, data: &mut [u8]) -> bool {
        let a = &mut data[c.args()];
        match c.nr {
            ESC_SYS_PARAMS => {
                self.note("LOCAL", Kind::Ioctl, c.nr);
                return true;
            }
            ESC_RM_FREE if a.len() >= RM_FREE_BYTES => {
                let (client, obj) = (u32_at(a, 0), u32_at(a, RM_FREE_OBJECT));
                let mut o = self.fds.objects.lock().unwrap();
                if !o.local(client, obj) {
                    return false;
                }
                o.remove(client, obj);
                put32(a, RM_FREE_STATUS, 0);
                return true;
            }
            ESC_RM_ALLOC
                if matches!(a.len(), 32 | 48)
                    && matches!(u32_at(a, 12), CLASS_DISPLAY_COMMON | CLASS_DISP_SW) =>
            {
                self.note("LOCAL", Kind::Class, u32_at(a, 12));
            }
            ESC_RM_ALLOC_MEMORY if a.len() == RM_MEMORY_BYTES && u32_at(a, 12) == CLASS_MEMORY_REGISTERS => {
                self.note("LOCAL", Kind::Memclass, CLASS_MEMORY_REGISTERS);
                put64(a, RM_MEMORY_LIMIT, u32::MAX.into());
            }
            _ => return false,
        }
        let info = Info {
            client: u32_at(a, 0),
            parent: u32_at(a, 4),
            object: u32_at(a, 8),
            file,
            ..Info::default()
        };
        self.local_root(info.client, file);
        let status = self.fds.objects.lock().unwrap().add_local(info);
        put32(data, c.status().unwrap(), status);
        true
    }

    // True means the call has been answered with an RM status.
    fn filter(&self, c: Call, data: &mut [u8]) -> Result<bool, i32> {
        let a = &data[c.args()];
        let mut p = self.policy.lock().unwrap();
        let status = match c.nr {
            ESC_RM_CONTROL if a.len() >= RM_CONTROL_BYTES => {
                let cmd = u32_at(a, RM_CONTROL_CMD);
                // Multi-object export and import need per-handle quota
                // reservations and pin tracking before we can support them.
                if matches!(cmd, 0x3d0a..=0x3d0c) {
                    p.note("REFUSED", Kind::Ctrl, cmd);
                    STATUS_NOT_SUPPORTED
                } else if p.allow.has(Kind::Emuctrl, cmd) {
                    p.note("LOCAL", Kind::Emuctrl, cmd);
                    STATUS_OK
                } else if cmd == CTRL_SENSOR_POLL {
                    p.note("LOCAL", Kind::Ctrl, cmd);
                    return Ok(false);
                } else if !p.allowed(Kind::Ctrl, cmd) {
                    STATUS_NOT_SUPPORTED
                } else if !rmargs::control_size_ok(cmd, u32_at(a, RM_CONTROL_PARAMS_SIZE) as usize) {
                    p.note("REFUSED", Kind::Size, cmd);
                    STATUS_INVALID_PARAM_STRUCT
                } else {
                    return Ok(false);
                }
            }
            ESC_RM_ALLOC if matches!(a.len(), 32 | 48) => {
                let class = u32_at(a, RM_ALLOC_CLASS);
                if class == CLASS_SENSOR_PAGE {
                    p.note("LOCAL", Kind::Class, class);
                    return Ok(false);
                }
                if p.allowed(Kind::Class, class) {
                    return Ok(false);
                }
                STATUS_NOT_SUPPORTED
            }
            ESC_RM_ALLOC_MEMORY if a.len() == RM_MEMORY_BYTES => {
                if p.allowed(Kind::Memclass, u32_at(a, RM_MEMORY_CLASS)) {
                    return Ok(false);
                }
                STATUS_NOT_SUPPORTED
            }
            ESC_RM_ALLOC_MEMORY | ESC_RM_ALLOC | ESC_RM_CONTROL => return Err(-libc::EINVAL),
            nr => return if p.allowed(Kind::Ioctl, nr) { Ok(false) } else { Err(-libc::EPERM) },
        };
        put32(data, c.status().ok_or(-libc::EINVAL)?, status);
        Ok(true)
    }
    fn apply<'a>(
        &'a self,
        b: &mut Bounce,
        c: Call,
        fields: &Fields,
        held: &mut Vec<Held<'a>>,
    ) -> Result<Option<Pinned>, i32> {
        let mut pages = None;
        for f in &fields.list {
            let Some(t) = f.target else {
                // Unspecified fields may contain driver output on return.
                if f.kind == NVFWD_FIX_FD && f.wide {
                    put64(b.data_mut(), f.at, u32::MAX.into())
                } else if f.kind == NVFWD_FIX_FD {
                    put32(b.data_mut(), f.at, u32::MAX)
                } else {
                    put64(b.data_mut(), f.at, 0)
                }
                continue;
            };
            match f.kind {
                NVFWD_FIX_PTR => b.patch(f.at, &(b.ptr().wrapping_add(t) as u64).to_le_bytes()),
                NVFWD_FIX_FD => {
                    let file = self.fds.hold(t as u32)?;
                    if f.wide {
                        b.patch(f.at, &(file.fd as u64).to_le_bytes());
                    } else {
                        b.patch(f.at, &file.fd.to_le_bytes());
                    }
                    held.push(file);
                }
                NVFWD_FIX_PAGES => {
                    let needed =
                        u64_at(b.data(), c.at + RM_MEMORY_LIMIT).checked_add(1).ok_or(-libc::EFAULT)?;
                    let pin =
                        self.ram.map(b.data().get(t..).ok_or(-libc::EFAULT)?, needed).ok_or(-libc::EFAULT)?;
                    b.patch(f.at, &pin.address().to_le_bytes());
                    pages = Some(pin);
                }
                _ => return Err(-libc::EINVAL),
            }
        }
        Ok(pages)
    }
    fn ioctl(&self, r: &mut NvfwdReq, b: &mut Bounce, file: &Held<'_>) -> Result<i32, i32> {
        let uvm = file.kind == NVFWD_DEV_UVM;
        let (c, fields) = if uvm {
            if !self.policy.lock().unwrap().allowed(Kind::Uvm, r.cmd) {
                return Err(-libc::EPERM);
            }
            let fields = rmargs::uvm_fields(r.cmd, b.data().len(), r.fixes())?;
            if r.cmd == UVM_INITIALIZE {
                // A file belongs to the process that sets it up, and only that one may map its memory. Here
                // the VMM maps it, so the file must belong to none. Pageable access is about the memory
                // of that one process, which holds nothing of the guest's.
                let flags =
                    u64_at(b.data(), 0) | UVM_INIT_DISABLE_PAGEABLE_ACCESS | UVM_INIT_MULTI_PROCESS_SHARING;
                b.patch(0, &flags.to_le_bytes());
            }
            (Call { nr: 0, at: 0, size: b.data().len() }, fields)
        } else {
            if self.cfg.nogpu && (r.cmd >> 8) & 255 != u32::from(b'F') {
                return Err(-libc::ENOTTY);
            }
            let c = Call::parse(r.cmd, b.data())?;
            if self.display(file.id, c, b.data_mut()) || self.filter(c, b.data_mut())? {
                return Ok(0);
            }
            let fields = c.fields(b.data(), r.fixes(), self.card.branch)?;
            if c.nr == ESC_RM_ALLOC && u32_at(b.data(), c.at + RM_ALLOC_CLASS) == CLASS_SENSOR_PAGE {
                self.local_root(u32_at(b.data(), c.at), file.id)
            }
            (c, fields)
        };
        let known = {
            let o = self.fds.objects.lock().unwrap();
            if uvm {
                clients::uvm_known(&o, r.cmd, b.data())
            } else {
                clients::known(&o, c, &fields, b.data())
            }
        };
        if !known {
            self.note("REFUSED", Kind::Client, c.nr);
            return Err(-libc::EPERM);
        }
        let mut held = Vec::new();
        let pages = self.apply(b, c, &fields, &mut held)?;
        if c.nr == ESC_RM_MAP_MEMORY_DMA && c.size == 64 {
            let flags = u32_at(b.data(), c.at + 32) | 0x10;
            b.patch(c.at + 32, &flags.to_le_bytes());
        }
        self.rate.throttle();
        // Serialize both kinds of RM map setup with mmap through MAP_REPLY.
        // A successful reply must never consume a newer slot's setup.
        let _window = (c.nr == ESC_RM_MAP_MEMORY).then(|| self.window.lock().unwrap());
        if !uvm && self.answer_local(r, c, &fields, b.data_mut())? {
            return Ok(0);
        }
        let account = Account::new(c, &fields, file.id);
        let mut ranges = None;
        let claim = if uvm {
            let before = UvmCall::before(&mut self.fds.objects.lock().unwrap(), r.cmd, r.fdid, b.data());
            ranges = before.inspect_err(|_| self.note("OVER", Kind::Limit, r.cmd))?;
            None
        } else {
            let before = account.before(&mut self.fds.objects.lock().unwrap(), b.data());
            match before {
                Ok(claim) => claim,
                Err(st) => {
                    self.card.fix_answer(c, &fields, b.data_mut());
                    put32(b.data_mut(), c.status().unwrap(), st);
                    self.note("OVER", Kind::Limit, c.nr);
                    return Ok(0);
                }
            }
        };
        let start = Instant::now();
        let rc = (self.driver)(file.fd, r.cmd, b.ptr());
        if let Some(call) = ranges {
            call.after(&mut self.fds.objects.lock().unwrap(), b.data(), rc)
        }
        if uvm {
            if rc == 0 && r.cmd == 33 && u32_at(b.data(), 9260) == 0 {
                let mut o = self.fds.objects.lock().unwrap();
                let pin = o.pin_of(u32_at(b.data(), 9252), u32_at(b.data(), 9256));
                o.hold_file(pin, r.fdid);
            }
        } else {
            self.card.fix_answer(c, &fields, b.data_mut());
            let a = &b.data()[c.args()];
            if c.nr == ESC_RM_MAP_MEMORY && rc == 0 && u32_at(a, RM_MAP_STATUS) == 0 {
                let target = held.last().unwrap_or(file);
                target.note_mapping(u32_at(a, RM_MAP_FLAGS), self.card.caching(u64_at(a, RM_MAP_LINEAR)));
            }
            let mut o = self.fds.objects.lock().unwrap();
            if rc == 0 {
                account.note_holds(&mut o, b.data(), r.named_file())
            }
            let committed = account.after(&mut o, b.data(), claim, rc, pages);
            drop(o);
            r.a3 = committed.pin.into();
            if committed.over_limit {
                self.note("OVER", Kind::Limit, c.nr);
            }
        }
        if self.cfg.trace {
            let a = &b.data()[c.args()];
            let what = match c.nr {
                ESC_RM_CONTROL => u32_at(a, RM_CONTROL_CMD),
                ESC_RM_ALLOC => u32_at(a, RM_ALLOC_CLASS),
                _ => r.cmd,
            };
            let status = c.status().map_or(0, |at| u32_at(b.data(), at));
            let _ = writeln!(
                self.policy.lock().unwrap().log,
                "T nr={:#x} what={what:#x} ret={rc} status={status:#x} us={}",
                c.nr,
                start.elapsed().as_micros()
            );
        }
        Ok(rc)
    }
    fn answer_local(&self, r: &NvfwdReq, c: Call, fields: &Fields, data: &mut [u8]) -> Result<bool, i32> {
        let taken = c.nr == ESC_RM_ALLOC
            && self.fds.objects.lock().unwrap().has(u32_at(data, c.at), u32_at(data, c.at + 8));
        if self.fds.sensors.lock().unwrap().answer(r, c, fields, data, taken) {
            return Ok(true);
        }
        if c.nr == ESC_RM_CONTROL {
            let cmd = u32_at(data, c.at + RM_CONTROL_CMD);
            let client = u32_at(data, c.at);
            let params = fields.params.clone().map(|range| &mut data[range]);
            if !rmargs::own_request(cmd, params) {
                self.note("REFUSED", Kind::Question, cmd);
                put32(data, c.at + RM_CONTROL_STATUS, STATUS_NOT_SUPPORTED);
                return Ok(true);
            }
            if cmd == 0x906f0101
                && let Some(p) = &fields.params
                && p.len() >= 4
                && self.fds.objects.lock().unwrap().local(client, u32_at(data, p.start))
            {
                put32(data, c.at + RM_CONTROL_STATUS, 0x57);
                return Ok(true);
            }
        }
        if !self.card.allows(c, fields, data) {
            self.note("REFUSED", Kind::Card, c.nr);
            let status = if c.nr == ESC_RM_ALLOC { STATUS_INVALID_CLASS } else { STATUS_INVALID_ARGUMENT };
            put32(data, c.status().ok_or(-libc::EINVAL)?, status);
            return Ok(true);
        }
        Ok(false)
    }
}

// Translate between the guest's single device (instance/minor zero) and
// the selected card. A GPU id itself is never renumbered.
impl Card {
    pub fn allows(&self, c: Call, fields: &Fields, data: &mut [u8]) -> bool {
        let a = &data[c.args()];
        if c.nr == 0xd4 {
            return a.len() >= 4
                && a.as_chunks::<4>().0.iter().map(|p| u32_at(p, 0)).all(|v| v == 0 || v == self.gpu);
        }
        if c.nr == ESC_RM_ALLOC && u32_at(a, RM_ALLOC_CLASS) == CLASS_DEVICE {
            let Some(p) = fields.params.clone() else { return false };
            if p.len() < 4 || u32_at(data, p.start) != 0 {
                return false;
            }
            put32(data, p.start, self.instance);
            return true;
        }
        if c.nr != ESC_RM_CONTROL {
            return true;
        }
        let cmd = u32_at(a, RM_CONTROL_CMD);
        let p = &mut data[fields.params.clone().unwrap_or_default()];
        match cmd {
            0x202 | 0x205 | 0x21b | 0x275 | 0x279 | 0x289 | 0x28a => p.len() >= 4 && u32_at(p, 0) == self.gpu,
            0x215 | 0x216 => {
                if p.len() < 128 {
                    return false;
                }
                if u32_at(p, 0) == 0xffff {
                    put32(p, 0, self.gpu);
                    put32(p, 4, u32::MAX);
                    return true;
                }
                p[..128]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| u32_at(b, 0))
                    .take_while(|id| *id != u32::MAX)
                    .all(|id| id == self.gpu)
            }
            0x13a => {
                p.len() >= 72
                    && [(0, 8), (4, 40)].into_iter().all(|(at, start)| {
                        let n = u32_at(p, at) as usize;
                        n <= 8 && (0..n).all(|i| u32_at(p, start + i * 4) == self.gpu)
                    })
            }
            _ => true,
        }
    }

    pub fn fix_answer(&self, c: Call, fields: &Fields, data: &mut [u8]) {
        let a = &mut data[c.args()];
        if c.nr == 0xc8 {
            let pos = a.as_chunks::<72>().0.iter().position(|row| row[0] != 0 && u32_at(row, 16) == self.gpu);
            let end = a.len() / 72 * 72;
            if let Some(i) = pos {
                a.copy_within(i * 72..i * 72 + 72, 0);
                put32(a, 56, 0);
                a[72..end].fill(0);
            } else {
                a[..end].fill(0)
            }
            return;
        }
        let Some(range) = fields.params.clone() else { return };
        if c.nr == ESC_RM_ALLOC && u32_at(a, RM_ALLOC_CLASS) == CLASS_DEVICE && range.len() >= 4 {
            put32(data, range.start, 0);
            return;
        }
        if c.nr != ESC_RM_CONTROL {
            return;
        }
        let cmd = u32_at(a, RM_CONTROL_CMD);
        let p = &mut data[range];
        match cmd {
            0x201 | 0x214 if p.len() >= if cmd == 0x201 { 128 } else { 384 } => {
                let pos = p[..128]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| u32_at(b, 0))
                    .take_while(|id| *id != u32::MAX)
                    .position(|id| id == self.gpu);
                p[..128].fill(255);
                if let Some(i) = pos {
                    put32(p, 0, self.gpu);
                    if cmd == 0x214 {
                        let flags = u32_at(p, 256 + i * 4);
                        put32(p, 256, flags);
                    }
                }
                if cmd == 0x214 {
                    p[128..256].fill(255);
                    p[if pos.is_some() { 260 } else { 256 }..384].fill(0);
                }
            }
            0x204 if p.len() >= 4 => {
                let mask = u32_at(p, 0).checked_shr(self.instance).unwrap_or(0) & 1;
                put32(p, 0, mask);
            }
            0x202 | 0x205 if p.len() >= 12 => put32(p, 8, 0),
            0x288 if p.len() >= 4 => {
                let count = (u32_at(p, 0) as usize).min((p.len() - 4) / 12).min(256);
                let mut kept = 0;
                for i in 0..count {
                    let off = 4 + i * 12;
                    if u32_at(p, off) == self.gpu {
                        p.copy_within(off..off + 12, 4 + kept * 12);
                        kept += 1
                    }
                }
                p[4 + kept * 12..4 + count * 12].fill(0);
                put32(p, 0, kept as u32);
            }
            _ => {}
        }
    }
}
