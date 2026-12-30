// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! macOS Mach page residency queries, selective zeroing, and `MADV_FREE_REUSABLE` discard.

use std::os::fd::RawFd;

const VM_PAGE_QUERY_PAGE_PRESENT: i32 = 0x0001;
const VM_PAGE_QUERY_PAGE_PAGED_OUT: i32 = 0x0010;

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_vm_page_range_query(
        target_map: libc::mach_port_t,
        address: u64,
        size: u64,
        dispositions: u64,
        dispositions_count: *mut u64,
    ) -> libc::kern_return_t;
}

/// Overwrites only pages reported present or paged out in `[ptr, ptr + len)` with zeros,
/// leaving untouched pages unallocated. Falls back to zeroing a query span if
/// `mach_vm_page_range_query` fails or returns no dispositions.
///
/// # Safety
/// `[ptr, ptr + len)` must be a valid writable mapping owned by the caller, with no
/// concurrent conflicting references.
pub(crate) unsafe fn zero_resident_guest_ram(ptr: *mut u8, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    const QUERY_PAGES: usize = 1024;
    const TOUCHED_MASK: i32 = VM_PAGE_QUERY_PAGE_PRESENT | VM_PAGE_QUERY_PAGE_PAGED_OUT;
    let page = crate::os::host_page_size();
    let mut disposition = [0i32; QUERY_PAGES];
    let mut done = 0usize;
    let mut zeroed = 0usize;

    // SAFETY: `mach_task_self_` holds the current task's Mach send right (initialized by libSystem).
    let task = unsafe { mach_task_self_ };

    while done < len {
        let span = (len - done).min(QUERY_PAGES * page);
        let max_pages = span / page;
        let mut count = max_pages as u64;
        // SAFETY: `done + span <= len`.
        let chunk_ptr = unsafe { ptr.add(done) };

        if max_pages == 0 {
            // SAFETY: `chunk_ptr..chunk_ptr + span` is within the valid mapping.
            unsafe { chunk_ptr.write_bytes(0, span) };
            zeroed += span;
            done += span;
            continue;
        }
        // SAFETY: `disposition` holds at least `count` `i32` entries; `count` is valid writable.
        let kr = unsafe {
            mach_vm_page_range_query(
                task,
                chunk_ptr as usize as u64,
                span as u64,
                disposition.as_mut_ptr() as usize as u64,
                &mut count,
            )
        };
        let n = (count as usize).min(max_pages).min(QUERY_PAGES);
        if kr != libc::KERN_SUCCESS || n == 0 {
            // SAFETY: `chunk_ptr..chunk_ptr + span` is within the valid mapping.
            unsafe { chunk_ptr.write_bytes(0, span) };
            zeroed += span;
            done += span;
            continue;
        }
        let mut i = 0usize;
        while i < n {
            if (disposition[i] & TOUCHED_MASK) == 0 {
                i += 1;
                continue;
            }
            let run_start = i;
            while i < n && (disposition[i] & TOUCHED_MASK) != 0 {
                i += 1;
            }
            let run_bytes = (i - run_start) * page;
            // SAFETY: `(run_start + (i - run_start)) * page <= n * page <= span`.
            unsafe { chunk_ptr.add(run_start * page).write_bytes(0, run_bytes) };
            zeroed += run_bytes;
        }
        done += n * page;
    }
    zeroed
}

/// Releases residency hints for a page-aligned shared mapping via `MADV_FREE_REUSABLE`
/// (falling back to `MADV_FREE`), pulling Stage-2-dirtied pages into the calling task's
/// page table first so XNU can clean them.
///
/// NOTE: On macOS, `MADV_FREE_REUSABLE` and `MADV_FREE` succeed on `shm_open` `MAP_SHARED`
/// mappings (used by both guest RAM and BAR 2 Kosmodrom hostmem), but they do NOT guarantee
/// zeroed pages on reuse: if XNU has not reclaimed a page, its prior bytes remain intact.
/// Zero-fill-on-discard is intentionally NOT performed because writing zeros would fault
/// and dirty every page immediately, defeating residency release. Callers that share BAR 2
/// hostmem across guest contexts must track per-chunk dirty/owner state and zero explicitly
/// on cross-owner reuse.
pub(crate) unsafe fn discard_guest_ram(ptr: *mut u8, len: usize, _fd: RawFd, _file_offset: u64) {
    if len == 0 {
        return;
    }
    const QUERY_PAGES: usize = 1024;
    let page = crate::os::host_page_size();
    let mut disposition = [0i32; QUERY_PAGES];
    let mut done = 0usize;

    // SAFETY: `mach_task_self_` holds the current task's Mach send right (initialized by libSystem).
    let task = unsafe { mach_task_self_ };

    while done < len {
        let span = (len - done).min(QUERY_PAGES * page);
        let mut count = (span / page) as u64;
        // SAFETY: `done + span <= len`.
        let chunk_ptr = unsafe { ptr.add(done) };

        // SAFETY: `disposition` holds at least `count` `i32` entries; `count` is valid writable.
        let kr = unsafe {
            mach_vm_page_range_query(
                task,
                chunk_ptr as usize as u64,
                span as u64,
                disposition.as_mut_ptr() as usize as u64,
                &mut count,
            )
        };
        if kr == libc::KERN_SUCCESS {
            let n = (count as usize).min(QUERY_PAGES);
            for (i, &disp) in disposition[..n].iter().enumerate() {
                if (disp & VM_PAGE_QUERY_PAGE_PRESENT) != 0 {
                    // SAFETY: `i * page < span`, pulling the Stage-2 dirty page into this
                    // process's page table so `MADV_FREE_REUSABLE` cleans it.
                    let _ = unsafe { core::ptr::read_volatile(chunk_ptr.add(i * page)) };
                }
            }
        }
        done += span;
    }

    // SAFETY: `ptr..ptr+len` is a valid shared mmap range owned by the caller.
    unsafe {
        if libc::madvise(ptr.cast(), len, libc::MADV_FREE_REUSABLE) != 0 {
            libc::madvise(ptr.cast(), len, libc::MADV_FREE);
        }
    }
}
