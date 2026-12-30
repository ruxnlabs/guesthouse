// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VFIO PCI BAR region discovery, sparse mmap capability parsing, MSI-X table/PBA page splitting,
//! Stage-2 (`KVM_SET_USER_MEMORY_REGION`) direct mapping, and `pread`/`pwrite` fallback.

#![deny(unsafe_op_in_unsafe_fn)]

use std::io;
use std::os::fd::RawFd;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use super::ioctl::{
    VFIO_DEVICE_GET_REGION_INFO, VFIO_REGION_INFO_CAP_MSIX_MAPPABLE, VFIO_REGION_INFO_CAP_SPARSE_MMAP,
    VFIO_REGION_INFO_FLAG_CAPS, VFIO_REGION_INFO_FLAG_MMAP, VFIO_REGION_INFO_FLAG_READ,
    VFIO_REGION_INFO_FLAG_WRITE, VfioInfoCapHeader, VfioRegionInfo, VfioRegionInfoCapSparseMmap,
    VfioRegionSparseMmapArea, ioctl_mut, ioctl_ptr, pread_exact, pwrite_all,
};
use crate::error::VmmError;
use crate::pci::bus::BarDef;
use crate::traits::Stage2Mapper;

const MAX_REGION_INFO_BYTES: usize = 64 * 1024;
const MAX_REGION_CAPS: usize = 64;

/// Parsed kernel metadata for one VFIO region (`VFIO_DEVICE_GET_REGION_INFO`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfioRegionMeta {
    pub index: u32,
    pub flags: u32,
    pub size: u64,
    pub offset: u64,
    pub sparse_areas: Vec<(u64, u64)>,
    pub msix_mappable: bool,
}

impl VfioRegionMeta {
    pub const fn is_mappable(&self) -> bool {
        (self.flags & VFIO_REGION_INFO_FLAG_MMAP) != 0
    }

    pub const fn is_readable(&self) -> bool {
        (self.flags & VFIO_REGION_INFO_FLAG_READ) != 0
    }

    pub const fn is_writable(&self) -> bool {
        (self.flags & VFIO_REGION_INFO_FLAG_WRITE) != 0
    }
}

/// One page-aligned sub-range inside a BAR that can be `mmap`'d and mapped into KVM Stage-2.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BarMmapSlice {
    pub offset: u64,
    pub size: u64,
}

impl BarMmapSlice {
    #[inline]
    pub const fn end(&self) -> u64 {
        self.offset + self.size
    }
}

/// Query one VFIO region's size, offset, flags, and optional capability chain.
pub fn query_region_info(dev_fd: RawFd, index: u32) -> io::Result<VfioRegionMeta> {
    let base_size = size_of::<VfioRegionInfo>() as u32;
    let mut info = VfioRegionInfo { argsz: base_size, index, ..Default::default() };
    // SAFETY: `dev_fd` is a live VFIO device cdev and `info` is properly initialized.
    unsafe { ioctl_mut(dev_fd, VFIO_DEVICE_GET_REGION_INFO, &mut info)? };

    let mut sparse_areas = Vec::new();
    let mut msix_mappable = false;
    if (info.flags & VFIO_REGION_INFO_FLAG_CAPS) != 0 && info.argsz > base_size {
        let total = usize::try_from(info.argsz)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "region info argsz overflow"))?;
        if total > MAX_REGION_INFO_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "region info capability chain too large"));
        }
        // Align to u64 so capability struct reads are naturally aligned.
        let words = total.div_ceil(size_of::<u64>());
        let mut storage = vec![0u64; words];
        let bytes = storage.as_mut_ptr().cast::<u8>();
        let header = VfioRegionInfo { argsz: info.argsz, index, ..Default::default() };
        // SAFETY: `storage` is at least `size_of::<VfioRegionInfo>()` bytes and 8-byte aligned.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&raw const header).cast::<u8>(),
                bytes,
                size_of::<VfioRegionInfo>(),
            );
            ioctl_ptr(dev_fd, VFIO_DEVICE_GET_REGION_INFO, bytes)?;
            std::ptr::copy_nonoverlapping(bytes, (&raw mut info).cast::<u8>(), size_of::<VfioRegionInfo>());
        }
        // SAFETY: `storage` holds `total` initialized bytes returned by the kernel ioctl.
        let slice = unsafe { std::slice::from_raw_parts(bytes, total) };
        (sparse_areas, msix_mappable) = parse_region_caps(slice, info.cap_offset);
    }

    Ok(VfioRegionMeta {
        index,
        flags: info.flags,
        size: info.size,
        offset: info.offset,
        sparse_areas,
        msix_mappable,
    })
}

/// Parse `VFIO_REGION_INFO_CAP_SPARSE_MMAP` and `VFIO_REGION_INFO_CAP_MSIX_MAPPABLE` entries
/// from a raw `vfio_region_info` capability buffer.
pub fn parse_region_caps(buf: &[u8], cap_offset: u32) -> (Vec<(u64, u64)>, bool) {
    let mut sparse = Vec::new();
    let mut msix_mappable = false;
    let mut cursor = cap_offset as usize;
    let mut steps = 0usize;

    while cursor != 0 && steps < MAX_REGION_CAPS {
        steps += 1;
        let Some(hdr_end) = cursor.checked_add(size_of::<VfioInfoCapHeader>()) else { break };
        if hdr_end > buf.len() {
            break;
        }
        // SAFETY: bounds checked above; `read_unaligned` tolerates any alignment.
        let hdr = unsafe { buf.as_ptr().add(cursor).cast::<VfioInfoCapHeader>().read_unaligned() };
        match hdr.id {
            VFIO_REGION_INFO_CAP_SPARSE_MMAP => {
                let Some(cap_end) = cursor.checked_add(size_of::<VfioRegionInfoCapSparseMmap>()) else {
                    break;
                };
                if cap_end <= buf.len() {
                    // SAFETY: bounds checked above.
                    let cap = unsafe {
                        buf.as_ptr().add(cursor).cast::<VfioRegionInfoCapSparseMmap>().read_unaligned()
                    };
                    let nr = cap.nr_areas as usize;
                    let area_size = size_of::<VfioRegionSparseMmapArea>();
                    let max_nr = (buf.len() - cap_end) / area_size;
                    for i in 0..nr.min(max_nr) {
                        let off = cap_end + i * area_size;
                        // SAFETY: `off + area_size <= buf.len()`.
                        let area = unsafe {
                            buf.as_ptr().add(off).cast::<VfioRegionSparseMmapArea>().read_unaligned()
                        };
                        if area.size > 0 {
                            sparse.push((area.offset, area.size));
                        }
                    }
                }
            }
            VFIO_REGION_INFO_CAP_MSIX_MAPPABLE => {
                msix_mappable = true;
            }
            _ => {}
        }
        let next = hdr.next as usize;
        if next <= cursor {
            break;
        }
        cursor = next;
    }

    (sparse, msix_mappable)
}

/// Compute the page-aligned sub-ranges of a BAR that should be `mmap`'d and exposed as KVM
/// memslots, splitting around any MSI-X table/PBA `msix_holes` so those pages stay trapped
/// and emulated in `shared/vmm`.
pub fn compute_bar_mmap_slices(
    bar_size: u64,
    mappable: bool,
    sparse_areas: &[(u64, u64)],
    msix_holes: &[(u64, u64)],
    page_size: u64,
) -> Vec<BarMmapSlice> {
    if !mappable || bar_size == 0 || page_size == 0 || !page_size.is_power_of_two() {
        return Vec::new();
    }

    let page_mask = page_size - 1;
    let align_up = |v: u64| v.checked_add(page_mask).map(|x| x & !page_mask);
    let align_down = |v: u64| v & !page_mask;

    // Start from kernel sparse areas if present, otherwise the whole BAR.
    let mut base_ranges: Vec<(u64, u64)> = if sparse_areas.is_empty() {
        vec![(0, bar_size)]
    } else {
        sparse_areas
            .iter()
            .filter_map(|&(off, len)| {
                let end = off.checked_add(len)?.min(bar_size);
                (off < end).then_some((off, end))
            })
            .collect()
    };

    // Align base ranges inward to whole host pages.
    base_ranges = base_ranges
        .into_iter()
        .filter_map(|(start, end)| {
            let s = align_up(start)?;
            let e = align_down(end);
            (s < e).then_some((s, e))
        })
        .collect();
    base_ranges.sort_unstable();

    // Expand every MSI-X table/PBA hole outward to full host pages so no guest access to
    // the MSI-X table or PBA can bypass VMM trapping.
    let mut holes: Vec<(u64, u64)> = msix_holes
        .iter()
        .filter_map(|&(off, len)| {
            if len == 0 {
                return None;
            }
            let s = align_down(off);
            let raw_end = off.checked_add(len)?.min(bar_size);
            let e = align_up(raw_end).unwrap_or(align_down(bar_size));
            (s < e).then_some((s, e))
        })
        .collect();
    holes.sort_unstable();

    let mut result = Vec::new();
    for (r_start, r_end) in base_ranges {
        let mut cursor = r_start;
        for &(h_start, h_end) in &holes {
            if h_end <= cursor {
                continue;
            }
            if h_start >= r_end {
                break;
            }
            if h_start > cursor {
                result.push(BarMmapSlice { offset: cursor, size: h_start - cursor });
            }
            cursor = h_end.min(r_end);
        }
        if cursor < r_end {
            result.push(BarMmapSlice { offset: cursor, size: r_end - cursor });
        }
    }

    result
}

/// Owns one `mmap(MAP_SHARED)` host mapping of a VFIO BAR sub-range and `munmap`s on drop.
///
/// Passed as the `owner` to [`Stage2Mapper::map_shared_slice`] so KVM retains the mapping
/// until the memslot is deleted.
pub struct VfioMmapOwner {
    ptr: NonNull<u8>,
    size: usize,
}

// SAFETY: The VFIO BAR mmap is process-wide device memory; concurrent guest/host access is
// hardware MMIO without forming Rust `&mut` references.
unsafe impl Send for VfioMmapOwner {}
unsafe impl Sync for VfioMmapOwner {}

impl VfioMmapOwner {
    pub fn map(dev_fd: RawFd, file_offset: u64, size: usize, writable: bool) -> io::Result<Self> {
        let prot = if writable { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
        let off = libc::off_t::try_from(file_offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "vfio mmap offset overflow"))?;
        // SAFETY: `dev_fd` is an open VFIO device cdev and `file_offset`/`size` are page-aligned
        // within a kernel-advertised mappable region.
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), size, prot, libc::MAP_SHARED, dev_fd, off) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(nn) = NonNull::new(ptr.cast::<u8>()) else {
            // SAFETY: non-MAP_FAILED mapping returned null; release it immediately.
            unsafe { libc::munmap(ptr, size) };
            return Err(io::Error::other("vfio mmap returned null pointer"));
        };
        Ok(Self { ptr: nn, size })
    }

    #[inline]
    pub const fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    #[inline]
    pub const fn size(&self) -> usize {
        self.size
    }
}

impl Drop for VfioMmapOwner {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.size` came directly from `mmap` in `Self::map`.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.size);
        }
    }
}

/// One pre-mapped BAR sub-range ready to register as a KVM memslot when the BAR is placed.
pub struct PreparedBarMmap {
    pub slice: BarMmapSlice,
    pub writable: bool,
    pub owner: Arc<VfioMmapOwner>,
}

/// Runtime state of one VFIO PCI BAR (mappable sub-slices plus `pread`/`pwrite` fallback).
pub struct VfioBar {
    pub def: BarDef,
    pub region_size: u64,
    pub region_offset: u64,
    pub readable: bool,
    pub writable: bool,
    pub mmaps: Vec<PreparedBarMmap>,
    mapped_ipa: Mutex<Option<u64>>,
}

impl VfioBar {
    /// Prepare a BAR from kernel metadata and pre-`mmap` all mappable sub-ranges (excluding
    /// `msix_holes`) before entering the strict seccomp/Landlock jail.
    pub fn prepare(
        dev_fd: RawFd,
        def: BarDef,
        meta: &VfioRegionMeta,
        msix_holes: &[(u64, u64)],
        page_size: u64,
    ) -> Result<Self, VmmError> {
        let slices =
            compute_bar_mmap_slices(meta.size, meta.is_mappable(), &meta.sparse_areas, msix_holes, page_size);
        let mut mmaps = Vec::with_capacity(slices.len());
        for slice in slices {
            let Ok(size) = usize::try_from(slice.size) else { continue };
            let Some(file_off) = meta.offset.checked_add(slice.offset) else { continue };
            match VfioMmapOwner::map(dev_fd, file_off, size, meta.is_writable()) {
                Ok(owner) => mmaps.push(PreparedBarMmap {
                    slice,
                    writable: meta.is_writable(),
                    owner: Arc::new(owner),
                }),
                Err(err) => {
                    eprintln!(
                        "guesthouse-vmm: vfio BAR {} mmap failed at offset 0x{:x} size 0x{:x} ({err}); using trapped MMIO",
                        def.index, slice.offset, slice.size
                    );
                }
            }
        }
        Ok(Self {
            def,
            region_size: meta.size,
            region_offset: meta.offset,
            readable: meta.is_readable(),
            writable: meta.is_writable(),
            mmaps,
            mapped_ipa: Mutex::new(None),
        })
    }

    /// Return whether this BAR is currently mapped into Stage-2 at `ipa`.
    pub fn is_mapped_at(&self, ipa: u64) -> bool {
        *self.mapped_ipa.lock().unwrap_or_else(|e| e.into_inner()) == Some(ipa)
    }

    /// Map all mappable sub-slices into Stage-2 at `ipa + slice.offset`. Rolls back on error.
    pub fn map_into_stage2(&self, ipa: u64, stage2: &dyn Stage2Mapper) -> Result<usize, VmmError> {
        let mut guard = self.mapped_ipa.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == Some(ipa) {
            return Ok(self.mmaps.len());
        }
        let mut installed: Vec<(u64, usize)> = Vec::with_capacity(self.mmaps.len());
        for entry in &self.mmaps {
            let Some(slot_ipa) = ipa.checked_add(entry.slice.offset) else {
                for (old_ipa, size) in installed.into_iter().rev() {
                    let _ = stage2.unmap(old_ipa, size);
                }
                return Err(VmmError::bad_argument(format!(
                    "VFIO BAR {} Stage-2 IPA overflow at 0x{ipa:x} + 0x{:x}",
                    self.def.index, entry.slice.offset
                )));
            };
            // SAFETY: `entry.owner` keeps the page-aligned VFIO BAR mmap alive until unmap.
            let res = unsafe {
                stage2.map_shared_slice(
                    entry.owner.as_ptr(),
                    slot_ipa,
                    entry.owner.size(),
                    entry.writable,
                    Arc::clone(&entry.owner) as Arc<dyn std::any::Any + Send + Sync>,
                )
            };
            if let Err(err) = res {
                for (old_ipa, size) in installed.into_iter().rev() {
                    let _ = stage2.unmap(old_ipa, size);
                }
                return Err(err);
            }
            installed.push((slot_ipa, entry.owner.size()));
        }
        *guard = Some(ipa);
        Ok(installed.len())
    }

    /// Unmap all mapped Stage-2 sub-slices for this BAR from `old_ipa`.
    pub fn unmap_from_stage2(&self, old_ipa: u64, stage2: &dyn Stage2Mapper) -> bool {
        let mut guard = self.mapped_ipa.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != Some(old_ipa) {
            return true;
        }
        let mut all_ok = true;
        for entry in &self.mmaps {
            if let Some(slot_ipa) = old_ipa.checked_add(entry.slice.offset)
                && stage2.unmap(slot_ipa, entry.owner.size()).is_err()
            {
                all_ok = false;
            }
        }
        if all_ok {
            *guard = None;
        }
        all_ok
    }

    /// Unmap any currently installed Stage-2 slices during device teardown.
    pub fn unmap_if_mapped(&self, stage2: &dyn Stage2Mapper) {
        let ipa = *self.mapped_ipa.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ipa) = ipa {
            let _ = self.unmap_from_stage2(ipa, stage2);
        }
    }

    /// Trapped `pread64` fallback for non-mappable BARs or non-MSI-X offsets sharing a trapped page.
    pub fn read_trapped(&self, dev_fd: RawFd, offset: u64, size: usize) -> u64 {
        let n = size.clamp(1, 8);
        if !self.readable {
            return u64::MAX >> (64 - n * 8);
        }
        let Some(end) = offset.checked_add(n as u64) else {
            return 0;
        };
        if end > self.region_size {
            return 0;
        }
        let Some(file_off) = self.region_offset.checked_add(offset) else {
            return 0;
        };
        let mut buf = [0u8; 8];
        if pread_exact(dev_fd, file_off, &mut buf[..n]).is_err() {
            return u64::MAX >> (64 - n * 8);
        }
        u64::from_le_bytes(buf)
    }

    /// Trapped `pwrite64` fallback for non-mappable BARs or non-MSI-X offsets sharing a trapped page.
    pub fn write_trapped(&self, dev_fd: RawFd, offset: u64, size: usize, value: u64) {
        let n = size.clamp(1, 8);
        if !self.writable {
            return;
        }
        let Some(end) = offset.checked_add(n as u64) else {
            return;
        };
        if end > self.region_size {
            return;
        }
        let Some(file_off) = self.region_offset.checked_add(offset) else {
            return;
        };
        let bytes = value.to_le_bytes();
        let _ = pwrite_all(dev_fd, file_off, &bytes[..n]);
    }
}
