// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Only this module accesses a live BAR 2 slot. A kick holds a lease
//! through publication of ret. Neither the filter nor the driver gets a
//! pointer into the BAR.
use crate::{
    proto::*,
    runs::{Mapping, PAGE},
};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering, compiler_fence};

pub struct Slots {
    area: Mapping,
    busy: [AtomicBool; NVFWD_SLOTS as usize],
}
pub struct Lease<'a> {
    slots: &'a Slots,
    pub id: u32,
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.slots.busy[self.id as usize].store(false, Ordering::Release)
    }
}

impl Slots {
    pub fn new(fd: &impl std::os::fd::AsRawFd) -> io::Result<Self> {
        Ok(Self {
            area: Mapping::shared(fd, NVFWD_SLOTS_BAR_SIZE as usize)?,
            busy: std::array::from_fn(|_| AtomicBool::new(false)),
        })
    }
    pub fn enter(&self, id: u32) -> Result<Lease<'_>, i32> {
        let busy = self.busy.get(id as usize).ok_or(-libc::EINVAL)?;
        if busy.swap(true, Ordering::Acquire) {
            return Err(-libc::EBUSY);
        }
        Ok(Lease { slots: self, id })
    }
}

impl Lease<'_> {
    fn ptr(&self) -> *mut u8 {
        self.slots.area.ptr().wrapping_add(self.id as usize * NVFWD_SLOT_SIZE)
    }
    pub fn take(&self, b: &mut Bounce) -> Result<NvfwdReq, NvfwdReqError> {
        let mut header = [0; size_of::<NvfwdReq>()];
        // SAFETY: the slot is in the sealed BAR. Copy to private memory
        // exactly once and keep the compiler from reloading shared bytes.
        unsafe { std::ptr::copy_nonoverlapping(self.ptr(), header.as_mut_ptr(), header.len()) }
        compiler_fence(Ordering::SeqCst);
        let r = NvfwdReq::decode(&header);
        b.patches.clear();
        b.len = 0;
        if r.op == NVFWD_OP_IOCTL {
            if r.nfix as usize > NVFWD_MAX_FIX || r.len as usize > NVFWD_DATA_SIZE {
                return Err(NvfwdReqError { a2: r.a2, a3: r.a3 });
            }
            b.len = r.len as usize;
            // SAFETY: both ranges hold len bytes and are disjoint.
            unsafe { std::ptr::copy_nonoverlapping(self.ptr().add(NVFWD_HDR_SIZE), b.ptr(), b.len) }
            compiler_fence(Ordering::SeqCst);
        } else if r.op == NVFWD_OP_REFUSED {
            b.len = NVFWD_REFUSED_MAX * NVFWD_REFUSED_LINE;
        }
        Ok(r)
    }
    pub fn finish(&self, r: &NvfwdReq, b: &mut Bounce) {
        b.undo();
        let size = match r.op {
            NVFWD_OP_IOCTL if r.ret >= 0 => b.len,
            NVFWD_OP_REFUSED if r.ret >= 0 => (r.ret as usize + 1).min(b.len),
            _ => 0,
        };
        let p = self.ptr();
        // SAFETY: size and all result offsets are bounded by the slot.
        // Release publishes the payload and register results before ret.
        unsafe {
            std::ptr::copy_nonoverlapping(b.ptr(), p.add(NVFWD_HDR_SIZE), size);
            p.add(40).cast::<u64>().write_volatile(r.a2.to_le());
            p.add(48).cast::<u64>().write_volatile(r.a3.to_le());
            AtomicI32::from_ptr(p.add(20).cast()).store(r.ret.to_le(), Ordering::Release);
        }
    }
}
pub struct NvfwdReqError {
    pub a2: u64,
    pub a3: u64,
}

pub struct Bounce {
    area: Mapping,
    len: usize,
    patches: Vec<(usize, usize, [u8; 8])>,
}
impl Bounce {
    pub fn new() -> io::Result<Self> {
        let area = Mapping::reserve(NVFWD_DATA_SIZE + 2 * PAGE as usize)?;
        // SAFETY: make only the aligned interior accessible to the ioctl.
        if unsafe {
            libc::mprotect(
                area.ptr().add(PAGE as usize).cast(),
                NVFWD_DATA_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { area, len: 0, patches: Vec::new() })
    }
    pub fn ptr(&self) -> *mut u8 {
        self.area.ptr().wrapping_add(PAGE as usize)
    }
    pub fn data(&self) -> &[u8] {
        // SAFETY: len is limited to the accessible interior by take.
        unsafe { std::slice::from_raw_parts(self.ptr(), self.len) }
    }
    pub fn data_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, with exclusive ownership of this buffer.
        unsafe { std::slice::from_raw_parts_mut(self.ptr(), self.len) }
    }
    pub fn patch(&mut self, at: usize, bytes: &[u8]) {
        let mut old = [0; 8];
        let field = &mut self.data_mut()[at..at + bytes.len()];
        old[..bytes.len()].copy_from_slice(field);
        field.copy_from_slice(bytes);
        self.patches.push((at, bytes.len(), old));
    }
    fn undo(&mut self) {
        while let Some((at, n, old)) = self.patches.pop() {
            self.data_mut()[at..at + n].copy_from_slice(&old[..n]);
        }
    }
}
