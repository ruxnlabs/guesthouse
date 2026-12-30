// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest RAM that no other process has.
//!
//! Linux hands out huge pages for a process's own memory as it is touched, where the memory asks for
//! them. For a shared memory object most distributions leave that off
//! (`transparent_hugepage/shmem_enabled` at `never` or `advise`), and the guest then runs on 4 KiB pages:
//! more faults while it fills its RAM, and two page tables to walk on every miss of the CPU's address
//! cache. So a machine whose RAM nobody else maps has it here, and one with a graphics process has a memfd.

use super::*;
use crate::os::SUPERPAGE_ALIGN;
use std::collections::BTreeSet;
use std::sync::MutexGuard;

/// Each broken range can cut the mapping in two more places, and a process may have 65530 mappings on many
/// hosts. What is broken beyond this the kernel may fill up again, as it may with QEMU.
const MOST_BROKEN: usize = 4096;
/// So many of the noted ranges are looked at for an empty one when there is no room for another.
const LOOKS_WHEN_FULL: usize = 4;

/// The ranges of [`SUPERPAGE_ALIGN`] that the guest gave back a part of, which the kernel makes no huge pages
/// of. Locked by who gives memory back, never by a vCPU, and nothing else is locked under it.
#[derive(Default)]
pub(super) struct Broken {
    ranges: Mutex<Noted>,
    /// Advice that the kernel is to refuse.
    #[cfg(test)]
    refused: std::sync::atomic::AtomicI32,
}

#[derive(Default)]
struct Noted {
    ranges: BTreeSet<usize>,
    /// The last one looked at for being empty.
    looked_at: usize,
}

impl Broken {
    fn lock(&self) -> MutexGuard<'_, Noted> {
        self.ranges.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl GuestMemory {
    /// As [`Self::new_split`], for RAM that is never handed to another process.
    pub fn new_split_own(
        low_base: u64,
        low_limit: usize,
        high_base: u64,
        total_size: usize,
    ) -> io::Result<Self> {
        let (low_size, high_base) = validate_split_ram_layout(low_base, low_limit, high_base, total_size)?;
        let ptr = crate::os::map_own_guest_ram(total_size)?;
        Self::from_mapping(None, ptr, low_base, total_size, low_size, high_base)
    }

    /// Lets go of every page, which the next access finds as zeros. The caller has waited for the transfers
    /// in flight, and no other process has pages of this RAM pinned. `false` if the kernel didn't do it.
    pub(super) fn drop_all(&self) -> bool {
        if !self.advise(0, self.size, libc::MADV_DONTNEED) {
            return false;
        }
        let mut broken = self.broken.lock();
        if !broken.ranges.is_empty() && self.advise(0, self.size, libc::MADV_HUGEPAGE) {
            broken.ranges.clear();
        }
        true
    }

    /// Gives `[start, end)` of the mapping back to the host, whole pages of our own RAM. The next access finds
    /// zeros there.
    ///
    /// The kernel keeps all of a huge page while any small one of it is used, and has the process charged for
    /// it: it only notes that it could be split when it is short of memory. `MADV_COLD` for a part of it has
    /// the kernel split it now (Linux 5.4). It changes no byte, and what it says of the pages' age is of no
    /// matter, as they go right after. The kernel's own thread would make a huge page of what is left within
    /// a minute, and fill the hole again. So the range is to have none until all of it goes.
    pub(super) fn let_go(&self, start: usize, end: usize) {
        assert!(start <= end && end <= self.size);
        if !self.asks_for_huge_pages() {
            self.advise(start, end, libc::MADV_DONTNEED);
            return;
        }
        let first_whole = start.next_multiple_of(SUPERPAGE_ALIGN).min(end);
        let last_whole = (end / SUPERPAGE_ALIGN * SUPERPAGE_ALIGN).max(first_whole);
        let edges = [(start, first_whole), (last_whole, end)].into_iter().filter(|(from, to)| from < to);
        // Until the pages are gone, so that what is noted is what the kernel was told last.
        let mut broken = self.broken.lock();
        for (from, to) in edges.clone() {
            self.note_broken(&mut broken, from / SUPERPAGE_ALIGN);
            self.advise(from, to, libc::MADV_COLD);
        }
        self.advise(start, end, libc::MADV_DONTNEED);
        let whole = first_whole / SUPERPAGE_ALIGN..last_whole / SUPERPAGE_ALIGN;
        for range in broken.ranges.range(whole).copied().collect::<Vec<_>>() {
            self.forget_broken(&mut broken, range);
        }
        // A balloon gives back a range in halves, or smaller parts.
        for (from, _) in edges {
            let range = from / SUPERPAGE_ALIGN;
            if broken.ranges.contains(&range) && self.is_empty(range) {
                self.forget_broken(&mut broken, range);
            }
        }
    }

    fn note_broken(&self, broken: &mut Noted, range: usize) {
        if broken.ranges.contains(&range) {
            return;
        }
        if broken.ranges.len() >= MOST_BROKEN {
            for _ in 0..LOOKS_WHEN_FULL {
                let after = broken.ranges.range(broken.looked_at + 1..).next();
                let Some(&next) = after.or(broken.ranges.first()) else { break };
                broken.looked_at = next;
                if self.is_empty(next) {
                    self.forget_broken(broken, next);
                }
            }
        }
        if broken.ranges.len() < MOST_BROKEN && self.advise_range(range, libc::MADV_NOHUGEPAGE) {
            broken.ranges.insert(range);
        }
    }

    /// The range may have huge pages again. If the kernel can't note that now, it is asked another time.
    fn forget_broken(&self, broken: &mut Noted, range: usize) {
        if self.advise_range(range, libc::MADV_HUGEPAGE) {
            broken.ranges.remove(&range);
        }
    }

    /// Whether no page of the range is in RAM. What the host has swapped out may count as not there, and then
    /// the kernel may make a huge page of the range again. Always `false` for a shorter one at the end, as the
    /// jail lets the kernel be asked about whole ranges only.
    fn is_empty(&self, range: usize) -> bool {
        let start = range * SUPERPAGE_ALIGN;
        if start + SUPERPAGE_ALIGN > self.size {
            return false;
        }
        let mut pages = vec![1u8; SUPERPAGE_ALIGN / host_page_size()];
        // SAFETY: asks about a range of our own mapping, with a byte for each of its pages.
        let asked = unsafe {
            libc::mincore(self.ptr.as_ptr().add(start).cast(), SUPERPAGE_ALIGN, pages.as_mut_ptr().cast())
        };
        asked == 0 && pages.iter().all(|page| page & 1 == 0)
    }

    /// Whether the mapping was made to have huge pages, see `advise_guest_ram`.
    pub(super) fn asks_for_huge_pages(&self) -> bool {
        crate::os::huge_pages_fit(self.ptr.as_ptr(), self.size)
    }

    fn advise_range(&self, range: usize, advice: libc::c_int) -> bool {
        let start = range * SUPERPAGE_ALIGN;
        self.advise(start, self.size.min(start + SUPERPAGE_ALIGN), advice)
    }

    /// Only for advice that at most empties pages.
    fn advise(&self, start: usize, end: usize, advice: libc::c_int) -> bool {
        assert!(start <= end && end <= self.size);
        #[cfg(test)]
        if self.broken.refused.load(Ordering::Relaxed) == advice {
            return false;
        }
        // SAFETY: inside our own mapping, which only raw pointers access.
        unsafe { libc::madvise(self.ptr.as_ptr().add(start).cast(), end - start, advice) == 0 }
    }

    /// The next part from `pos` on that may hold anything but zeros. The kernel says so for a shared
    /// memory object only.
    pub(super) fn next_data_range(&self, pos: usize) -> Option<(usize, usize)> {
        match &self.backing {
            Some(shared) => crate::os::next_data_range(shared.as_raw_object(), pos, self.size),
            None => (pos < self.size).then_some((pos, self.size)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1 << 20;
    const HIGH: u64 = 1 << 32;

    /// How many of the mapping's bytes are in RAM.
    fn resident(mem: &GuestMemory) -> usize {
        let page = host_page_size();
        let mut pages = vec![0u8; mem.size() / page];
        // SAFETY: asks about our own mapping, with a byte for each of its pages.
        assert_eq!(unsafe { libc::mincore(mem.host_ptr().cast(), mem.size(), pages.as_mut_ptr()) }, 0);
        pages.iter().filter(|page| **page & 1 != 0).count() * page
    }

    fn own() -> GuestMemory {
        GuestMemory::new_split_own(0, 32 * MIB, HIGH, 64 * MIB).unwrap()
    }

    #[test]
    fn own_ram_is_laid_out_as_shared_ram_is_and_takes_nothing_until_it_is_used() {
        let mem = own();
        let shared = GuestMemory::new_split(0, 32 * MIB, HIGH, 64 * MIB).unwrap();
        let places = |mem: &GuestMemory| {
            mem.ram_spans().iter().map(|s| (s.gpa, s.mem_offset, s.size)).collect::<Vec<_>>()
        };
        assert_eq!(places(&mem), places(&shared));
        assert!((mem.host_ptr() as usize).is_multiple_of(SUPERPAGE_ALIGN), "or no page can be huge");
        assert_eq!(resident(&mem), 0);
        mem.write_u64_le(HIGH + 8, 7).unwrap();
        assert_eq!(mem.read_u64_le(HIGH + 8), Some(7));
        assert!(resident(&mem) <= SUPERPAGE_ALIGN);
    }

    #[test]
    fn own_ram_is_handed_to_no_other_process() {
        let mem = own();
        assert!(mem.mark_shared_with_external_worker().is_err());
        assert!(!mem.is_shared_with_external_worker());
        // So closing SMRAM isn't refused either.
        mem.set_smm_dma_exclusions(true, None);
    }

    #[test]
    fn what_the_guest_gives_back_leaves_the_host_and_is_zeros_after() {
        let mem = own();
        for gpa in [0, HIGH] {
            mem.write_bytes(gpa, &vec![0xaa; 8 * MIB]).unwrap();
        }
        assert_eq!(resident(&mem), 16 * MIB);
        assert_eq!(mem.discard_range(HIGH + 4 * MIB as u64, 4 * MIB), Some(4 * MIB));
        assert_eq!(resident(&mem), 12 * MIB);
        assert_eq!(mem.read_u64_le(HIGH + 4 * MIB as u64), Some(0));
        assert_eq!(mem.read_u64_le(HIGH + 4 * MIB as u64 - 8), Some(0xaaaa_aaaa_aaaa_aaaa));
    }

    /// What this process's cgroup is charged for. `None` where that can't be read.
    fn charged() -> Option<u64> {
        let groups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let group = groups.lines().find_map(|line| line.strip_prefix("0::/"))?;
        let now = std::fs::read_to_string(format!("/sys/fs/cgroup/{group}/memory.current")).ok()?;
        now.trim().parse().ok()
    }

    /// How many bytes of the mapping are on huge pages.
    fn on_huge_pages(mem: &GuestMemory) -> usize {
        let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let ours = format!("{:x}-", mem.host_ptr() as usize);
        let mut lines = maps.lines().skip_while(|line| !line.starts_with(&ours));
        let kib = lines.find_map(|line| line.strip_prefix("AnonHugePages:")).unwrap();
        kib.trim_end_matches("kB").trim().parse::<usize>().unwrap() << 10
    }

    #[test]
    fn a_part_of_a_huge_page_that_was_given_back_is_no_longer_charged() {
        const HUGE_PAGES: usize = 64;
        let part = SUPERPAGE_ALIGN - host_page_size();
        let mut tested = false;
        // Other tests of the process come and go in the same cgroup.
        for _ in 0..10 {
            let mem = GuestMemory::new_split_own(0, HUGE_PAGES * SUPERPAGE_ALIGN, HIGH, 128 * MIB).unwrap();
            mem.write_bytes(0, &vec![0xaa; mem.size()]).unwrap();
            let Some(before) = charged() else {
                eprintln!("skipped: the cgroup's memory can't be read");
                return;
            };
            if on_huge_pages(&mem) < mem.size() / 8 * 7 {
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
            tested = true;
            for n in 0..HUGE_PAGES as u64 {
                assert_eq!(mem.discard_range(n * SUPERPAGE_ALIGN as u64, part), Some(part));
            }
            let after = charged().unwrap();
            for n in 1..=HUGE_PAGES as u64 {
                let end = n * SUPERPAGE_ALIGN as u64;
                assert_eq!(mem.read_u64_le(end - 8), Some(0xaaaa_aaaa_aaaa_aaaa), "what is kept");
                assert_eq!(mem.read_u64_le(end - host_page_size() as u64 - 8), Some(0));
            }
            if before.saturating_sub(after) > (mem.size() / 4 * 3) as u64 {
                return;
            }
        }
        assert!(!tested, "the host still holds what the guest gave back");
        eprintln!("skipped: the host has no huge pages to give");
    }

    /// How many mappings the RAM is in, and how much of it is to have no huge pages.
    fn mappings(mem: &GuestMemory) -> (usize, usize) {
        let base = mem.host_ptr() as usize;
        let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let (mut count, mut without, mut size) = (0, 0, 0);
        for line in maps.lines() {
            let mut words = line.split_whitespace();
            let first = words.next().unwrap();
            if let Some((start, end)) = first.split_once('-') {
                let [start, end] = [start, end].map(|at| usize::from_str_radix(at, 16).unwrap());
                let ours = start >= base && end <= base + mem.size();
                size = if ours { end - start } else { 0 };
                count += usize::from(ours);
            } else if first == "VmFlags:" && words.any(|flag| flag == "nh") {
                without += size;
            }
        }
        (count, without)
    }

    #[test]
    fn a_broken_range_has_no_huge_pages_until_all_of_it_was_given_back() {
        if !own().asks_for_huge_pages() {
            return;
        }
        let mem = own();
        let page = host_page_size();
        let at = |range: usize| HIGH + (range * SUPERPAGE_ALIGN) as u64;
        // The end of one range and the start of the next but one, and a hole within another.
        let len = 2 * SUPERPAGE_ALIGN;
        mem.write_bytes(HIGH, &vec![0xaa; 32 * MIB]).unwrap();
        assert_eq!(
            mem.discard_range(at(2) - page as u64, SUPERPAGE_ALIGN + 2 * page),
            Some(len / 2 + 2 * page)
        );
        assert_eq!(mem.discard_range(at(6) + page as u64, page), Some(page));
        assert_eq!(mappings(&mem).1, 3 * SUPERPAGE_ALIGN);
        // The rest of a range but for one page is still a part.
        mem.discard_range(at(6) + 2 * page as u64, SUPERPAGE_ALIGN - 2 * page).unwrap();
        assert_eq!(mappings(&mem).1, 3 * SUPERPAGE_ALIGN);
        mem.discard_range(at(1), len).unwrap();
        assert_eq!(mappings(&mem).1, 2 * SUPERPAGE_ALIGN);
        assert_eq!(mem.zero_all(), mem.size());
        assert_eq!(mappings(&mem), (1, 0));
    }

    /// Uses a range and gives back all of it but the last page.
    fn keep_one_page(mem: &GuestMemory, range: usize) {
        let start = (range * SUPERPAGE_ALIGN) as u64;
        mem.write_u64_le(start + SUPERPAGE_ALIGN as u64 - 8, 1).unwrap();
        mem.discard_range(start, SUPERPAGE_ALIGN - host_page_size()).unwrap();
    }

    #[test]
    fn broken_ranges_dont_use_up_the_mappings_a_process_may_have() {
        if !own().asks_for_huge_pages() {
            return;
        }
        let ranges = MOST_BROKEN + 100;
        let mem = GuestMemory::new_split_own(
            0,
            2 * ranges * SUPERPAGE_ALIGN,
            HIGH << 8,
            2 * ranges * SUPERPAGE_ALIGN,
        )
        .unwrap();
        (0..ranges).for_each(|n| keep_one_page(&mem, 2 * n));
        assert_eq!(mappings(&mem), (2 * MOST_BROKEN, MOST_BROKEN * SUPERPAGE_ALIGN));
    }

    #[test]
    fn a_range_given_back_in_halves_makes_room_for_another() {
        if !own().asks_for_huge_pages() {
            return;
        }
        const HALF: usize = SUPERPAGE_ALIGN / 2;
        let ranges = MOST_BROKEN + 100;
        let mem = GuestMemory::new_split_own(0, ranges * SUPERPAGE_ALIGN, 1 << 40, ranges * SUPERPAGE_ALIGN);
        let mem = mem.unwrap();
        for half in 0..2 * MOST_BROKEN as u64 {
            mem.discard_range(half * HALF as u64, HALF).unwrap();
        }
        assert_eq!(mappings(&mem), (1, 0), "nothing is left of them");
        keep_one_page(&mem, MOST_BROKEN);
        assert_eq!(mappings(&mem).1, SUPERPAGE_ALIGN);
    }

    #[test]
    fn a_full_list_lets_go_of_ranges_that_are_empty_by_now() {
        if !own().asks_for_huge_pages() {
            return;
        }
        let ranges = 2 * MOST_BROKEN + 2;
        let mem = GuestMemory::new_split_own(0, ranges * SUPERPAGE_ALIGN, 1 << 40, ranges * SUPERPAGE_ALIGN);
        let mem = mem.unwrap();
        (0..MOST_BROKEN).for_each(|n| keep_one_page(&mem, 2 * n));
        assert_eq!(mem.broken.lock().ranges.len(), MOST_BROKEN);
        let another = 2 * MOST_BROKEN;
        keep_one_page(&mem, another);
        assert!(!mem.broken.lock().ranges.contains(&another), "none of the others is empty");
        // Past the list, as the host does it when it is short of memory.
        for range in 0..2 * LOOKS_WHEN_FULL {
            assert!(mem.advise_range(2 * range, libc::MADV_DONTNEED));
        }
        for _ in 0..MOST_BROKEN / LOOKS_WHEN_FULL {
            keep_one_page(&mem, another);
        }
        assert!(mem.broken.lock().ranges.contains(&another));
    }

    #[test]
    fn what_the_kernel_refused_is_asked_for_again() {
        if !own().asks_for_huge_pages() {
            return;
        }
        let mem = own();
        let page = host_page_size();
        let part = || mem.discard_range(0, page).unwrap();
        let whole = || mem.discard_range(0, SUPERPAGE_ALIGN).unwrap();
        let refuse = |advice| mem.broken.refused.store(advice, Ordering::Relaxed);
        mem.write_u64_le(SUPERPAGE_ALIGN as u64 - 8, 1).unwrap();
        refuse(libc::MADV_NOHUGEPAGE);
        part();
        refuse(0);
        assert_eq!(mappings(&mem).1, 0);
        part();
        assert_eq!(mappings(&mem).1, SUPERPAGE_ALIGN);
        refuse(libc::MADV_HUGEPAGE);
        whole();
        assert_eq!(mem.zero_all(), mem.size());
        refuse(0);
        assert_eq!(mappings(&mem).1, SUPERPAGE_ALIGN);
        whole();
        assert_eq!(mappings(&mem), (1, 0));
    }

    #[test]
    fn ram_that_never_asked_for_huge_pages_is_not_marked_when_parts_come_back() {
        // Too small for one, which counts as pages of the wrong size do.
        let mem = GuestMemory::new_split_own(0, MIB, HIGH, MIB).unwrap();
        assert!(!mem.asks_for_huge_pages());
        mem.write_bytes(0, &vec![0xaa; MIB]).unwrap();
        assert_eq!(mem.discard_range(0, MIB / 2), Some(MIB / 2));
        assert_eq!((mappings(&mem), resident(&mem)), ((1, 0), MIB / 2));
        assert!(own().asks_for_huge_pages() == (host_page_size() == 4096));
    }

    #[test]
    #[ignore = "waits a minute for the kernel's own thread"]
    fn the_kernel_does_not_fill_a_broken_range_again() {
        let mem = own();
        mem.write_bytes(0, &vec![0xaa; 32 * MIB]).unwrap();
        for n in 0..16 {
            mem.discard_range(n * SUPERPAGE_ALIGN as u64, SUPERPAGE_ALIGN - host_page_size()).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_secs(60));
        assert_eq!(resident(&mem), 16 * host_page_size());
    }

    #[test]
    fn a_clear_leaves_zeros_in_both_spans_and_waits_for_a_transfer_in_flight() {
        let mem = Arc::new(own());
        let ends = [0, 32 * MIB as u64 - 8, HIGH, HIGH + 32 * MIB as u64 - 8];
        for gpa in ends {
            mem.write_u64_le(gpa, u64::MAX).unwrap();
        }
        let guard = mem.begin_dma();
        let clear = std::thread::spawn({
            let mem = Arc::clone(&mem);
            move || mem.zero_all()
        });
        while !mem.dma_drain_pending() {
            std::thread::yield_now();
        }
        assert!(!clear.is_finished());
        drop(guard);
        assert_eq!(clear.join().unwrap(), 64 * MIB);
        assert_eq!(resident(&mem), 0);
        assert!(ends.iter().all(|gpa| mem.read_u64_le(*gpa) == Some(0)));
    }
}
