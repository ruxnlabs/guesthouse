// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! BAR 2 ABI. The shared crate owns constants and proxy framing. All guest
//! integers are little endian, including those at unaligned ioctl offsets.
pub use guesthouse_gpu_worker_proto::nvfwd::*;

pub const NVFWD_REFUSED_FULL: &str = "FULL more were turned down";
pub const NVFWD_WAKE_BAR: u8 = NVFWD_BAR_WAKE;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvfwdShowBuffer {
    pub fd: i32,
    pub slot: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
    pub size: u64,
}

pub const NVFWD_SHOW_IOC_BUFFER: u32 = libc::_IOW::<NvfwdShowBuffer>(b'S' as u32, 1) as u32;
pub const NVFWD_SHOW_IOC_NEXT: u32 = libc::_IOR::<u32>(b'S' as u32, 2) as u32;
pub const NVFWD_SHOW_IOC_FRAME: u32 = libc::_IOW::<u64>(b'S' as u32, 3) as u32;

pub const fn surface_id(id: u8, layout: u8, generic: bool, gobs_y: u8, pitch_blocks: u32) -> u64 {
    id as u64
        | (layout as u64) << 8
        | (generic as u64) << 9
        | (gobs_y as u64) << 12
        | (pitch_blocks as u64) << 32
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvfwdFix {
    pub kind: u32,
    pub at: u32,
    pub target: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvfwdRun {
    pub gpa: u64,
    pub len: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvfwdRuns {
    pub count: u32,
    pub pad: u32,
    pub first_offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvfwdReq {
    pub op: u32,
    pub fdid: u32,
    pub cmd: u32,
    pub nfix: u32,
    pub len: u32,
    pub ret: i32,
    pub a0: u64,
    pub a1: u64,
    pub a2: u64,
    pub a3: u64,
    pub fix: [NvfwdFix; NVFWD_MAX_FIX],
}

const _: () = {
    assert!(size_of::<NvfwdReq>() == 2104);
    assert!(size_of::<NvfwdFix>() == 16);
    assert!(size_of::<NvfwdRun>() == 16);
    assert!(size_of::<NvfwdRuns>() == 16);
    assert!(size_of::<NvfwdShowBuffer>() == 32);
    assert!(std::mem::offset_of!(NvfwdReq, fix) == 56);
};

impl Default for NvfwdReq {
    fn default() -> Self {
        Self {
            op: 0,
            fdid: 0,
            cmd: 0,
            nfix: 0,
            len: 0,
            ret: 0,
            a0: 0,
            a1: 0,
            a2: 0,
            a3: 0,
            fix: [NvfwdFix::default(); NVFWD_MAX_FIX],
        }
    }
}

pub(crate) fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
pub(crate) fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
pub(crate) fn put32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
pub(crate) fn put64(data: &mut [u8], at: usize, value: u64) {
    data[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

impl NvfwdReq {
    pub fn decode(b: &[u8; size_of::<Self>()]) -> Self {
        let mut req = Self {
            op: u32_at(b, 0),
            fdid: u32_at(b, 4),
            cmd: u32_at(b, 8),
            nfix: u32_at(b, 12),
            len: u32_at(b, 16),
            ret: u32_at(b, 20) as i32,
            a0: u64_at(b, 24),
            a1: u64_at(b, 32),
            a2: u64_at(b, 40),
            a3: u64_at(b, 48),
            ..Self::default()
        };
        for (f, s) in req.fix.iter_mut().zip(b[56..].as_chunks::<16>().0.iter()) {
            *f = NvfwdFix { kind: u32_at(s, 0), at: u32_at(s, 4), target: u32_at(s, 8), pad: u32_at(s, 12) };
        }
        req
    }

    pub fn encode(&self) -> [u8; size_of::<Self>()] {
        let mut b = [0; size_of::<Self>()];
        for (i, v) in
            [self.op, self.fdid, self.cmd, self.nfix, self.len, self.ret as u32].into_iter().enumerate()
        {
            put32(&mut b, i * 4, v);
        }
        for (i, v) in [self.a0, self.a1, self.a2, self.a3].into_iter().enumerate() {
            put64(&mut b, 24 + i * 8, v);
        }
        for (s, f) in b[56..].as_chunks_mut::<16>().0.iter_mut().zip(&self.fix) {
            for (i, v) in [f.kind, f.at, f.target, f.pad].into_iter().enumerate() {
                put32(s, i * 4, v);
            }
        }
        b
    }

    pub(crate) fn fixes(&self) -> &[NvfwdFix] {
        &self.fix[..self.nfix as usize]
    }
    pub(crate) fn named_file(&self) -> u32 {
        self.fixes().iter().rev().find(|f| f.kind == NVFWD_FIX_FD).map_or(self.fdid, |f| f.target)
    }
}
