// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Resolve every permitted host pointer and descriptor from the driver
//! layout before accepting any guest fixups. Keep offsets, never read
//! pointers back from a driver response.
use crate::{proto::*, tables::*};
use std::ops::Range;

pub(crate) const VID_HEAP_FREE: u32 = 3;
const VID_HEAP_INFO_COMPAT: u32 = 4;
const VID_HEAP_INFO: u32 = 5; // NVOS32_FUNCTION_INFO in NVIDIA's nvos.h

pub fn control_size_ok(cmd: u32, size: usize) -> bool {
    PINNED_CONTROLS.iter().all(|&(key, n)| key != cmd || n == size)
}
pub fn own_request(cmd: u32, params: Option<&mut [u8]>) -> bool {
    // Private controls are issued only with a known, reconstructed query.
    let fields: &[(usize, u32)] = match cmd {
        0x20809001 => &[],
        0x2080a026 => &[(0, 0x400), (16, 2), (20, 1), (36, 0x10)],
        0x2080a028 => &[(0, 1), (8, 1), (12, 0x100000), (524, 0x100000)],
        _ => return true,
    };
    let Some(p) = params else { return false };
    if !control_size_ok(cmd, p.len()) || fields.iter().any(|&(at, v)| u32_at(p, at) != v) {
        return false;
    }
    p.fill(0);
    for &(at, v) in fields {
        put32(p, at, v)
    }
    true
}

#[derive(Clone, Copy, Debug)]
pub struct Call {
    pub nr: u32,
    pub at: usize,
    pub size: usize,
}
impl Call {
    pub fn parse(cmd: u32, data: &[u8]) -> Result<Self, i32> {
        let nr = cmd & 255;
        let size = ((cmd >> 16) & 0x3fff) as usize;
        if (cmd >> 8) & 255 != u32::from(b'F') || size > data.len() {
            return Err(-libc::EINVAL);
        }
        if nr != ESC_XFER {
            return Ok(Self { nr, size, at: 0 });
        }
        if size != RM_XFER_BYTES {
            return Err(-libc::EINVAL);
        }
        let nr = u32_at(data, RM_XFER_CMD);
        let size = u32_at(data, RM_XFER_SIZE) as usize;
        if nr > 255 || size > data.len() - RM_XFER_BYTES {
            return Err(-libc::EINVAL);
        }
        Ok(Self { nr, size, at: RM_XFER_BYTES })
    }
    pub fn args(self) -> Range<usize> {
        self.at..self.at + self.size
    }
    pub fn status(self) -> Option<usize> {
        let at = match self.nr {
            ESC_RM_ALLOC if self.size == RM_ALLOC_SHORT_BYTES => RM_ALLOC_SHORT_STATUS,
            ESC_RM_ALLOC => RM_ALLOC_LONG_STATUS,
            ESC_RM_ALLOC_MEMORY => RM_MEMORY_STATUS,
            ESC_RM_CONTROL => RM_CONTROL_STATUS,
            ESC_RM_FREE => RM_FREE_STATUS,
            ESC_RM_DUP_OBJECT => RM_DUP_STATUS,
            ESC_RM_VID_HEAP_CONTROL => RM_VID_HEAP_STATUS,
            ESC_RM_ALLOC_CONTEXT_DMA2 => RM_DMA_STATUS,
            _ => return None,
        };
        (at + 4 <= self.size).then_some(self.at + at)
    }
    pub fn fields(self, data: &[u8], fix: &[NvfwdFix], branch: Branch) -> Result<Fields, i32> {
        let arg = &data[self.args()];
        let at = self.at;
        let mut w = Walk::new(fix, data.len(), self.args().end);
        if at != 0 && w.field(RM_XFER_POINTER, NVFWD_FIX_PTR, self.size as u64)? != Some(RM_XFER_BYTES) {
            return Err(-libc::EINVAL);
        }
        let mut params = None;
        match self.nr {
            ESC_RM_CONTROL => {
                require(self.size >= RM_CONTROL_BYTES)?;
                let cmd = u32_at(arg, RM_CONTROL_CMD);
                let n = u32_at(arg, RM_CONTROL_PARAMS_SIZE) as usize;
                require(control_size_ok(cmd, n))?;
                if let Some(base) = w.field(at + RM_CONTROL_PARAMS, NVFWD_FIX_PTR, n as u64)? {
                    params = Some(base..base + n);
                    for &(key, off) in FD_CONTROLS {
                        if cmd == key {
                            require(off + 4 <= n)?;
                            w.field(base + off, NVFWD_FIX_FD, 0)?;
                        }
                    }
                    for &(key, ptr, count, width, elem) in EMBEDDED {
                        if cmd == key {
                            require(ptr + 8 <= n && count + width <= n)?;
                            let mut value = [0; 8];
                            value[..width].copy_from_slice(&data[base + count..base + count + width]);
                            w.field(base + ptr, NVFWD_FIX_PTR, u64::from_le_bytes(value) * elem)?;
                        }
                    }
                }
            }
            ESC_RM_ALLOC => {
                require(matches!(self.size, RM_ALLOC_SHORT_BYTES | RM_ALLOC_LONG_BYTES))?;
                let class = u32_at(arg, RM_ALLOC_CLASS);
                let n = branch.class_size(class);
                if self.size == RM_ALLOC_LONG_BYTES {
                    w.field(at + RM_ALLOC_RIGHTS, NVFWD_FIX_PTR, 4)?;
                }
                if let Some(base) = w.field(at + RM_ALLOC_PARAMS, NVFWD_FIX_PTR, n as u64)? {
                    params = Some(base..base + n);
                    if matches!(class, CLASS_EVENT | CLASS_OS_EVENT) {
                        require(n >= RM_EVENT_DATA + 8)?;
                        if u32_at(data, base + RM_EVENT_KIND) != CLASS_OS_EVENT {
                            return Err(-libc::EPERM);
                        }
                        w.field(base + RM_EVENT_DATA, NVFWD_FIX_FD, 8)?;
                    }
                }
            }
            ESC_RM_ALLOC_MEMORY => {
                require(self.size == RM_MEMORY_BYTES)?;
                let kind = if u32_at(arg, RM_MEMORY_CLASS) == CLASS_OS_DESCRIPTOR {
                    NVFWD_FIX_PAGES
                } else {
                    NVFWD_FIX_PTR
                };
                w.field(at + RM_MEMORY_POINTER, kind, 0)?;
                w.field(at + RM_MEMORY_FD, NVFWD_FIX_FD, 0)?;
            }
            ESC_RM_MAP_MEMORY => {
                require(self.size >= RM_MAP_BYTES)?;
                w.field(at + RM_MAP_FD, NVFWD_FIX_FD, 0)?;
            }
            ESC_REGISTER_FD | ESC_ALLOC_OS_EVENT | ESC_FREE_OS_EVENT => {
                let off = if self.nr == ESC_REGISTER_FD { 0 } else { RM_OS_EVENT_FD };
                require(self.size >= off + 4)?;
                w.field(at + off, NVFWD_FIX_FD, 0)?;
            }
            ESC_RM_IDLE_CHANNELS => {
                require(self.size >= 40)?;
                let bytes = u64::from(u32_at(arg, RM_IDLE_COUNT)) * 4;
                for off in [RM_IDLE_CLIENTS, RM_IDLE_DEVICES, RM_IDLE_CHANNELS] {
                    w.field(at + off, NVFWD_FIX_PTR, bytes)?;
                }
            }
            ESC_RM_VID_HEAP_CONTROL => {
                require(self.size == RM_VID_HEAP_BYTES)?;
                // Other union members may allocate without a matching charge
                // or carry host pointers for which we have no fixup layout.
                if !matches!(
                    u32_at(arg, RM_VID_HEAP_FUNCTION),
                    VID_HEAP_ALLOC_SIZE | VID_HEAP_FREE | VID_HEAP_INFO_COMPAT | VID_HEAP_INFO
                ) {
                    return Err(-libc::EPERM);
                }
            }
            _ => {}
        }
        w.finish(params)
    }
}

fn require(condition: bool) -> Result<(), i32> {
    if condition { Ok(()) } else { Err(-libc::EINVAL) }
}

#[derive(Debug)]
pub struct Field {
    pub at: usize,
    pub kind: u32,
    /// A file's number in a field as wide as a pointer.
    pub wide: bool,
    pub target: Option<usize>,
}
#[derive(Debug)]
pub struct Fields {
    pub list: Vec<Field>,
    pub params: Option<Range<usize>>,
}

struct Walk<'a> {
    fix: &'a [NvfwdFix],
    len: usize,
    top_end: usize,
    list: Vec<Field>,
    matched: usize,
}
impl<'a> Walk<'a> {
    fn new(fix: &'a [NvfwdFix], len: usize, top_end: usize) -> Self {
        Self { fix, len, top_end, list: Vec::new(), matched: 0 }
    }
    fn field(&mut self, at: usize, kind: u32, size: u64) -> Result<Option<usize>, i32> {
        let wide = kind == NVFWD_FIX_FD && size == 8;
        let width = if kind == NVFWD_FIX_FD && !wide { 4 } else { 8 };
        require(at + width <= self.len && self.list.len() < NVFWD_MAX_FIX + 16)?;
        require(!self.list.iter().any(|e| e.at == at))?;
        let mut target = None;
        if let Some(f) = self.fix.iter().find(|f| f.at as usize == at) {
            require(f.kind == kind)?;
            let t = f.target as usize;
            if kind == NVFWD_FIX_PTR {
                // Guest call.c appends pointees after the top-level
                // arguments. Only the transfer header points to them.
                require(
                    (at == RM_XFER_POINTER || t >= self.top_end)
                        && t <= self.len
                        && size <= (self.len - t) as u64,
                )?;
            }
            target = Some(t);
            self.matched += 1;
        }
        self.list.push(Field { at, kind, wide, target });
        Ok(target)
    }
    fn finish(self, params: Option<Range<usize>>) -> Result<Fields, i32> {
        require(self.matched == self.fix.len())?;
        Ok(Fields { list: self.list, params })
    }
}

pub fn uvm_fields(cmd: u32, len: usize, fix: &[NvfwdFix]) -> Result<Fields, i32> {
    let &(_, size, off) = UVM_CALLS.iter().find(|row| row.0 == cmd).ok_or(-libc::EPERM)?;
    require(len >= size)?;
    let mut w = Walk::new(fix, len, 0);
    if off >= 0 {
        w.field(off as usize, NVFWD_FIX_FD, 0)?;
    }
    w.finish(None)
}
