// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Reading, writing and clearing guest memory.

use std::ops::Deref;
use std::sync::atomic::AtomicU16;

use super::*;

/// How much is discarded before the next look at whether to stop: as much as Windows gives back at a time.
#[cfg(unix)]
pub(super) const DISCARD_PIECE: usize = 32 * crate::os::SUPERPAGE_ALIGN;

/// Two bytes of guest RAM that the guest writes in one piece, for as long as somebody reads them.
pub(crate) struct GuestU16<'a> {
    word: &'a AtomicU16,
    _dma: DmaGuard<'a>,
}

impl Deref for GuestU16<'_> {
    type Target = AtomicU16;

    #[inline]
    fn deref(&self) -> &AtomicU16 {
        self.word
    }
}

/// Copy from concurrently guest-accessible RAM with relaxed atomic loads.
/// Use the same aligned word width as VMBus and SynIC. Protocol-specific
/// publication barriers belong to the caller.
///
/// # Safety
/// `src` must be valid for atomic access to `dst.len()` bytes and must not overlap `dst`.
#[inline]
pub(crate) unsafe fn volatile_copy_from_guest(mut src: *const u8, dst: &mut [u8]) {
    let mut dst_ptr = dst.as_mut_ptr();
    let mut rem = dst.len();
    while rem > 0 && !(src as usize).is_multiple_of(4) {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            *dst_ptr = AtomicU8::from_ptr(src.cast_mut()).load(Ordering::Relaxed);
            src = src.add(1);
            dst_ptr = dst_ptr.add(1);
        }
        rem -= 1;
    }
    while rem >= 32 {
        // SAFETY: `src` is 4-byte aligned and valid for 32 bytes; `dst_ptr` may be unaligned.
        unsafe {
            let a = src.cast_mut().cast::<u32>();
            let words = [
                AtomicU32::from_ptr(a).load(Ordering::Relaxed),
                AtomicU32::from_ptr(a.add(1)).load(Ordering::Relaxed),
                AtomicU32::from_ptr(a.add(2)).load(Ordering::Relaxed),
                AtomicU32::from_ptr(a.add(3)).load(Ordering::Relaxed),
                AtomicU32::from_ptr(a.add(4)).load(Ordering::Relaxed),
                AtomicU32::from_ptr(a.add(5)).load(Ordering::Relaxed),
                AtomicU32::from_ptr(a.add(6)).load(Ordering::Relaxed),
                AtomicU32::from_ptr(a.add(7)).load(Ordering::Relaxed),
            ];
            core::ptr::write_unaligned(dst_ptr.cast::<[u32; 8]>(), words);
            src = src.add(32);
            dst_ptr = dst_ptr.add(32);
        }
        rem -= 32;
    }
    while rem >= 4 {
        // SAFETY: `src` is 4-byte aligned and valid for 4 bytes; `dst_ptr` may be unaligned.
        unsafe {
            let word = AtomicU32::from_ptr(src.cast_mut().cast()).load(Ordering::Relaxed);
            core::ptr::write_unaligned(dst_ptr.cast::<u32>(), word);
            src = src.add(4);
            dst_ptr = dst_ptr.add(4);
        }
        rem -= 4;
    }
    while rem > 0 {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            *dst_ptr = AtomicU8::from_ptr(src.cast_mut()).load(Ordering::Relaxed);
            src = src.add(1);
            dst_ptr = dst_ptr.add(1);
        }
        rem -= 1;
    }
}

/// Copy into concurrently guest-accessible RAM with relaxed atomic stores.
///
/// # Safety
/// `dst` must be valid for atomic access to `src.len()` bytes and must not overlap `src`.
#[inline]
pub(crate) unsafe fn volatile_copy_to_guest(src: &[u8], mut dst: *mut u8) {
    let mut src_ptr = src.as_ptr();
    let mut rem = src.len();
    while rem > 0 && !(dst as usize).is_multiple_of(4) {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            AtomicU8::from_ptr(dst).store(*src_ptr, Ordering::Relaxed);
            src_ptr = src_ptr.add(1);
            dst = dst.add(1);
        }
        rem -= 1;
    }
    while rem >= 32 {
        // SAFETY: `dst` is 4-byte aligned and valid for 32 bytes; `src_ptr` may be unaligned.
        unsafe {
            let words = core::ptr::read_unaligned(src_ptr.cast::<[u32; 8]>());
            let a = dst.cast::<u32>();
            AtomicU32::from_ptr(a).store(words[0], Ordering::Relaxed);
            AtomicU32::from_ptr(a.add(1)).store(words[1], Ordering::Relaxed);
            AtomicU32::from_ptr(a.add(2)).store(words[2], Ordering::Relaxed);
            AtomicU32::from_ptr(a.add(3)).store(words[3], Ordering::Relaxed);
            AtomicU32::from_ptr(a.add(4)).store(words[4], Ordering::Relaxed);
            AtomicU32::from_ptr(a.add(5)).store(words[5], Ordering::Relaxed);
            AtomicU32::from_ptr(a.add(6)).store(words[6], Ordering::Relaxed);
            AtomicU32::from_ptr(a.add(7)).store(words[7], Ordering::Relaxed);
            src_ptr = src_ptr.add(32);
            dst = dst.add(32);
        }
        rem -= 32;
    }
    while rem >= 4 {
        // SAFETY: `dst` is 4-byte aligned and valid for 4 bytes; `src_ptr` may be unaligned.
        unsafe {
            let word = core::ptr::read_unaligned(src_ptr.cast::<u32>());
            AtomicU32::from_ptr(dst.cast()).store(word, Ordering::Relaxed);
            src_ptr = src_ptr.add(4);
            dst = dst.add(4);
        }
        rem -= 4;
    }
    while rem > 0 {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            AtomicU8::from_ptr(dst).store(*src_ptr, Ordering::Relaxed);
            src_ptr = src_ptr.add(1);
            dst = dst.add(1);
        }
        rem -= 1;
    }
}

/// Zero `len` bytes in concurrently guest-accessible RAM at `dst` with relaxed atomic stores.
///
/// # Safety
/// `dst` must be valid for atomic access to `len` bytes.
pub(crate) unsafe fn volatile_zero_guest(mut dst: *mut u8, mut len: usize) {
    while len > 0 && !(dst as usize).is_multiple_of(4) {
        // SAFETY: `len > 0`; `dst` is valid for 1 byte.
        unsafe {
            AtomicU8::from_ptr(dst).store(0, Ordering::Relaxed);
            dst = dst.add(1);
        }
        len -= 1;
    }
    while len >= 4 {
        // SAFETY: `dst` is 4-byte aligned and valid for 4 bytes.
        unsafe {
            AtomicU32::from_ptr(dst.cast()).store(0, Ordering::Relaxed);
            dst = dst.add(4);
        }
        len -= 4;
    }
    while len > 0 {
        // SAFETY: `len > 0`; `dst` is valid for 1 byte.
        unsafe {
            AtomicU8::from_ptr(dst).store(0, Ordering::Relaxed);
            dst = dst.add(1);
        }
        len -= 1;
    }
}

impl GuestMemory {
    /// Validate that `[gpa, gpa + len)` lies completely within one DMA-accessible guest RAM
    /// span and return the byte offset into the backing shared memory mapping.
    #[inline]
    pub fn checked_offset(&self, gpa: u64, len: usize) -> Option<usize> {
        if len != 0 {
            let end = gpa.checked_add(len as u64)?;
            if gpa < X86_SMRAM_ASEG_BASE + X86_SMRAM_ASEG_SIZE
                && end > X86_SMRAM_ASEG_BASE
                && self.aseg_dma_blocked.load(Ordering::Acquire)
            {
                return None;
            }
            let pages = self.tseg_dma_pages.load(Ordering::Acquire);
            let size = (pages & u64::from(u32::MAX)) << 12;
            let base = (pages >> 32) << 12;
            if size != 0 && gpa < base + size && end > base {
                return None;
            }
            #[cfg(windows)]
            if self.give_back.is_closed(gpa, end) {
                return None;
            }
        }
        if let Some(off_u64) = gpa.checked_sub(self.base_ipa)
            && let Ok(off) = usize::try_from(off_u64)
            && let Some(end) = off.checked_add(len)
            && end <= self.low_size
        {
            return Some(off);
        }
        let high_size = self.size - self.low_size;
        if high_size > 0
            && let Some(hi_off_u64) = gpa.checked_sub(self.high_base)
            && let Ok(hi_off) = usize::try_from(hi_off_u64)
            && let Some(hi_end) = hi_off.checked_add(len)
            && hi_end <= high_size
        {
            return Some(self.low_size + hi_off);
        }
        None
    }

    /// Resolve `[gpa, gpa + len)` into a host pointer and length for zero-copy `preadv`/`pwritev`
    /// or DMA scatter/gather operations. Hold a [`DmaGuard`] across resolution and I/O.
    #[inline]
    pub fn resolve_slices(&self, gpa: u64, len: usize) -> Option<(*mut u8, usize)> {
        let off = self.checked_offset(gpa, len)?;
        // SAFETY: `off + len <= self.size` was verified above.
        let host = unsafe { self.ptr.as_ptr().add(off) };
        Some((host, len))
    }

    /// Copy `dst.len()` bytes out of guest RAM starting at `gpa`.
    pub fn read_bytes(&self, gpa: u64, dst: &mut [u8]) -> Option<()> {
        let _dma_guard = self.begin_dma();
        let (src, len) = self.resolve_slices(gpa, dst.len())?;
        if len == 0 {
            return Some(());
        }
        // SAFETY: `src` is valid for `len` bytes within the mmap, `dst` is non-overlapping
        // caller memory of length `len`.
        unsafe {
            volatile_copy_from_guest(src.cast_const(), dst);
        }
        Some(())
    }

    /// Copy `src.len()` bytes into guest RAM starting at `gpa`.
    pub fn write_bytes(&self, gpa: u64, src: &[u8]) -> Option<()> {
        let _dma_guard = self.begin_dma();
        let (dst, len) = self.resolve_slices(gpa, src.len())?;
        if len == 0 {
            return Some(());
        }
        // SAFETY: `dst` is valid for `len` bytes within the mmap, `src` is non-overlapping
        // caller memory of length `len`.
        unsafe {
            volatile_copy_to_guest(src, dst);
        }
        Some(())
    }

    /// A place that is written while the other side reads it, as a ring's index is. Copied by bytes, the step from
    /// 255 to 256 can be read as 0 or 511. `None` for one that isn't aligned, and one outside memory.
    ///
    /// Who reads it again and again keeps it, as each new transfer writes to a count that all devices share. But
    /// not for long: closing SMRAM and clearing the memory wait for it.
    #[inline]
    pub(crate) fn u16_at(&self, gpa: u64) -> Option<GuestU16<'_>> {
        let dma = self.begin_dma();
        let (at, _) = self.resolve_slices(gpa, size_of::<u16>())?;
        let word = at.cast::<u16>();
        if !word.is_aligned() {
            return None;
        }
        // SAFETY: `word` is aligned and its two bytes are guest RAM, mapped for as long as `self` is borrowed,
        // which every side of the VMM accesses by atomics or through raw copies.
        Some(GuestU16 { word: unsafe { AtomicU16::from_ptr(word) }, _dma: dma })
    }

    /// Read a little-endian `u32` at `gpa`.
    pub fn read_u32_le(&self, gpa: u64) -> Option<u32> {
        let mut buf = [0u8; 4];
        self.read_bytes(gpa, &mut buf)?;
        Some(u32::from_le_bytes(buf))
    }

    /// Read a little-endian `u64` at `gpa`.
    pub fn read_u64_le(&self, gpa: u64) -> Option<u64> {
        let mut buf = [0u8; 8];
        self.read_bytes(gpa, &mut buf)?;
        Some(u64::from_le_bytes(buf))
    }

    /// Write a little-endian `u32` at `gpa`.
    pub fn write_u32_le(&self, gpa: u64, val: u32) -> Option<()> {
        self.write_bytes(gpa, &val.to_le_bytes())
    }

    /// Write a little-endian `u64` at `gpa`.
    pub fn write_u64_le(&self, gpa: u64, val: u64) -> Option<()> {
        self.write_bytes(gpa, &val.to_le_bytes())
    }

    /// Discard only full host pages contained in `[gpa, gpa + len)`.
    ///
    /// Returns `Some(discarded_bytes)` on valid bounds, or `None` if `[gpa, gpa + len)` lies
    /// outside guest RAM or overlaps closed SMRAM. For Windows see `give_back`.
    #[cfg(unix)]
    pub fn discard_range(&self, gpa: u64, len: usize) -> Option<usize> {
        self.discard_range_until(gpa, len, || false)
    }

    /// As [`Self::discard_range`], and leaves the rest alone once `stopped` says so. It is asked before each
    /// piece, as a guest can report all of its memory at once.
    #[cfg(unix)]
    pub(crate) fn discard_range_until(
        &self,
        gpa: u64,
        len: usize,
        stopped: impl Fn() -> bool,
    ) -> Option<usize> {
        let off = self.checked_offset(gpa, len)?;
        let page = host_page_size();
        let start = off.checked_next_multiple_of(page)?;
        let end = (off + len) / page * page;

        let mut at = start;
        while at < end && !stopped() {
            // Up to a multiple of the piece, so that no large page is split between two.
            let next = end.min((at / DISCARD_PIECE + 1) * DISCARD_PIECE);
            // Held for one piece only, as closing SMRAM waits for it. What was closed since is left alone.
            let _dma_guard = self.begin_dma();
            if self.checked_offset(gpa + (at - off) as u64, next - at) != Some(at) {
                break;
            }
            self.discard_pages(at, next);
            at = next;
        }
        Some(at - start)
    }

    /// Whole pages of the mapping, `[start, end)` from its beginning.
    #[cfg(unix)]
    fn discard_pages(&self, start: usize, end: usize) {
        assert!(start <= end && end <= self.size);
        #[cfg(target_os = "linux")]
        if self.backing.is_none() {
            return self.let_go(start, end);
        }
        let shared = self.as_raw_object();
        let punch = |from: usize, to: usize| {
            // SAFETY: whole pages of this shared mapping, at offset `from`, as the ends were checked above.
            unsafe {
                let host = self.ptr.as_ptr().add(from);
                crate::os::discard_guest_ram(host, to - from, shared, from as u64);
            }
        };
        #[cfg(target_os = "linux")]
        self.gathered.give_back(start, end, punch);
        #[cfg(not(target_os = "linux"))]
        punch(start, end);
    }

    /// Overwrite all guest RAM with zeros and return how many bytes that took. Waits for the
    /// transfers in flight. The caller keeps vCPUs and devices from starting new ones.
    ///
    /// Writes in place rather than punching a hole: a GPU may have pages of this memory pinned
    /// and would go on using the old ones. Pages that were never touched or that the balloon gave
    /// back read as zero already and stay unallocated. RAM that no other process has goes back to the
    /// host instead.
    #[cfg(target_os = "linux")]
    pub fn zero_all(&self) -> usize {
        self.drain_inflight_dma();
        if self.backing.is_none() && self.drop_all() {
            return self.size;
        }
        let mut zeroed = 0;
        let mut pos = 0;
        while let Some((start, end)) = self.next_data_range(pos) {
            // SAFETY: `start <= end <= self.size` inside the mapping, which only raw pointers access.
            unsafe { self.ptr.as_ptr().add(start).write_bytes(0, end - start) };
            zeroed += end - start;
            pos = end;
        }
        zeroed
    }

    /// Overwrite resident or paged-out pages of guest memory with zeros without faulting
    /// untouched pages, returning how many bytes were zeroed.
    ///
    /// On macOS, `MADV_FREE_REUSABLE` does not guarantee zeroed pages on reuse, so BAR 2
    /// hostmem reset zeroes resident/paged-out pages before calling [`Self::discard_range`]
    /// to prevent cross-boot leaks without allocating untouched host pages.
    #[cfg(target_os = "macos")]
    pub fn zero_resident(&self) -> usize {
        self.drain_inflight_dma();
        // SAFETY: `self.ptr..self.ptr + self.size` is a valid shared mapping owned by `self`,
        // and only raw pointers access it.
        unsafe { crate::os::zero_resident_guest_ram(self.ptr.as_ptr(), self.size) }
    }

    /// Overwrite only allocated data ranges with zeros without allocating holes.
    #[cfg(target_os = "linux")]
    pub fn zero_resident(&self) -> usize {
        self.zero_all()
    }

    /// The same on Windows, which doesn't say what was never touched. So all of it is written.
    #[cfg(windows)]
    pub fn zero_all(&self) -> usize {
        self.drain_inflight_dma();
        // SAFETY: all of the mapping and no more, which only raw pointers access.
        unsafe { self.ptr.as_ptr().write_bytes(0, self.size) };
        self.size
    }
}
