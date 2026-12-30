// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Huge pages for guest RAM that a graphics process maps as well.
//!
//! Such RAM is a shared memory object, which most distributions give small pages only (see `own`). But the
//! kernel gathers a range into one huge page when it is told to, whatever that setting says, since Linux 6.1.
//! So a thread looks for ranges that the guest has begun to use and has each gathered, which also fills up
//! the rest of it. The guest's other accesses there find the page made, and every process that has the memory
//! gets the huge one.
//!
//! The kernel would also move other memory about to make a huge page, or write it out first, for tens of
//! milliseconds and in vain as often as not. So it is only asked while it has enough of them ready.
//!
//! RAM the guest never touched stays with the host. So does what it gives back: a range that comes back in
//! part stays in small pages from then on, as gathering it would take the rest again.

use super::*;
use crate::os::{FreeMemory, Gathered, SUPERPAGE_ALIGN, gather_huge_page};
use std::sync::atomic::AtomicU8;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const RANGE: usize = SUPERPAGE_ALIGN;
/// Between two looks while the guest takes new memory. The more often, the less there is to copy.
const SHORTEST_WAIT: Duration = Duration::from_millis(2);
/// Between two looks at a guest that takes none, which are a few system calls each. What it takes next is in
/// small pages for that long.
const LONGEST_WAIT: Duration = Duration::from_secs(1);
/// So many are left to the rest of the host, and to what one look can take.
const LEFT_TO_OTHERS: u64 = 64;
/// When there was none after all, at first and in the end.
const NO_ROOM_WAITS: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));
/// One look works no longer than this, and as long as it did it rests.
const MOST_AT_ONCE: Duration = Duration::from_millis(5);
/// How often a range is tried whose pages somebody holds on to, as a graphics card does.
const TRIES: u8 = 4;
/// Not to be gathered: it is, or it can't be, or the guest gave back a part of it.
const LEFT_ALONE: u8 = u8::MAX;

/// What is known of a range.
#[derive(Default)]
struct Range {
    /// How often it was tried in vain, or [`LEFT_ALONE`]. Only written with `turn`.
    tried: AtomicU8,
    /// Held while the range is gathered or a part of it given back, and until `tried` says so: otherwise the
    /// one would fill what the other just emptied. It is held for one range at a time, about a millisecond.
    ///
    /// Who gives memory back, a balloon's thread, already has a `DmaGuard` then. So nothing that holds a turn
    /// may wait for transfers to end, and nothing else is locked under it. No vCPU takes one.
    turn: Mutex<()>,
}

impl Range {
    fn is_left_alone(&self) -> bool {
        self.tried.load(Ordering::Relaxed) == LEFT_ALONE
    }

    fn turn(&self) -> std::sync::MutexGuard<'_, ()> {
        self.turn.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// All ranges. None while nothing is gathered.
#[derive(Default)]
pub(super) struct Ranges(std::sync::OnceLock<Box<[Range]>>);

impl Ranges {
    fn get(&self) -> &[Range] {
        self.0.get().map_or(&[], |ranges| ranges)
    }

    fn begin(&self, count: usize) -> bool {
        self.0.set((0..count).map(|_| Range::default()).collect()).is_ok()
    }

    /// Has `punch` give `[start, end)` of the memory object back to the host, range by range.
    pub(super) fn give_back(&self, start: usize, end: usize, punch: impl Fn(usize, usize)) {
        let ranges = self.get();
        let mut at = start;
        while at < end {
            let Some(range) = ranges.get(at / RANGE) else {
                // Past the last whole range, or nothing is gathered.
                return punch(at, end);
            };
            let next = end.min((at / RANGE + 1) * RANGE);
            let _turn = range.turn();
            punch(at, next);
            // All of it is as new. A part leaves a hole that must stay.
            range.tried.store(if next - at == RANGE { 0 } else { LEFT_ALONE }, Ordering::Relaxed);
            at = next;
        }
    }
}

enum Look {
    Nothing,
    Some,
    NoRoom,
}

/// What the thread needs that can't be had in the jail.
pub(crate) struct Prepared {
    mem: Arc<GuestMemory>,
    free: FreeMemory,
}

/// What the thread is to do, and whether it is at it.
#[derive(Default)]
struct Orders {
    stop: bool,
    /// The machine is paused.
    paused: bool,
    /// The machine is being reset, paused or not.
    in_reset: bool,
    working: bool,
}

impl Orders {
    fn is_parked(&self) -> bool {
        self.paused || self.in_reset
    }
}

#[derive(Default)]
struct Desk {
    orders: Mutex<Orders>,
    changed: Condvar,
    /// The same as [`Orders::is_parked`] or `stop`, for a look at it between two ranges.
    hold: AtomicBool,
}

impl Desk {
    fn lock(&self) -> std::sync::MutexGuard<'_, Orders> {
        self.orders.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn order(&self, change: impl FnOnce(&mut Orders)) {
        let mut orders = self.lock();
        change(&mut orders);
        self.hold.store(orders.stop || orders.is_parked(), Ordering::Relaxed);
        self.changed.notify_all();
        // It ends with the range it is at.
        while orders.is_parked() && orders.working {
            orders = self.changed.wait(orders).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Parks the thread while the guest doesn't run, so that a paused machine takes no more memory. Once a call
/// returns that parks it, it is no longer at work.
#[derive(Clone, Default)]
pub(crate) struct Parking(Arc<Desk>);

impl Parking {
    #[cfg(test)]
    pub(crate) fn is_parked(&self) -> bool {
        self.0.lock().is_parked()
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.0.order(|orders| orders.paused = paused);
    }

    /// Until this is dropped, whatever pauses and resumes the machine meanwhile. An ARM64 machine ends with a
    /// reset instead.
    #[cfg(any(target_arch = "x86_64", test))]
    pub(crate) fn for_reset(&self) -> InReset<'_> {
        self.0.order(|orders| orders.in_reset = true);
        InReset(&self.0)
    }
}

#[cfg(any(target_arch = "x86_64", test))]
pub(crate) struct InReset<'a>(&'a Desk);

#[cfg(any(target_arch = "x86_64", test))]
impl Drop for InReset<'_> {
    fn drop(&mut self) {
        self.0.order(|orders| orders.in_reset = false);
    }
}

/// The thread, which ends with this.
pub(crate) struct Gatherer {
    desk: Arc<Desk>,
    thread: Option<JoinHandle<()>>,
}

impl Gatherer {
    /// `None` where it would do nothing: the RAM is this process's own, or the pages have another size, or
    /// the kernel can't. A machine works without it as well, only slower.
    pub(crate) fn prepare(mem: &Arc<GuestMemory>) -> Option<Prepared> {
        if mem.backing.is_none() || !mem.asks_for_huge_pages() || !crate::os::can_gather_huge_pages() {
            return None;
        }
        Some(Prepared { mem: Arc::clone(mem), free: FreeMemory::open().ok()? })
    }
}

impl Prepared {
    pub(crate) fn start(self) -> Option<Gatherer> {
        if !self.mem.gathered.begin(self.mem.size / RANGE) {
            return None;
        }
        let desk = Arc::new(Desk::default());
        let seen = Arc::clone(&desk);
        match std::thread::Builder::new().name("huge-pages".into()).spawn(move || run(&self, &seen)) {
            Ok(thread) => Some(Gatherer { desk, thread: Some(thread) }),
            Err(e) => {
                eprintln!("guesthouse-vmm: no huge pages for the RAM a graphics process has too: {e}");
                None
            }
        }
    }
}

impl Gatherer {
    pub(crate) fn parking(&self) -> Parking {
        Parking(Arc::clone(&self.desk))
    }
}

impl Drop for Gatherer {
    fn drop(&mut self) {
        self.desk.order(|orders| orders.stop = true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(Prepared { mem, free }: &Prepared, desk: &Desk) {
    let mut wait = SHORTEST_WAIT;
    let mut orders = desk.lock();
    while !orders.stop {
        if orders.is_parked() {
            orders = desk.changed.wait(orders).unwrap_or_else(|e| e.into_inner());
            wait = SHORTEST_WAIT;
            continue;
        }
        orders.working = true;
        drop(orders);
        let started = Instant::now();
        let enough = free.huge_pages() >= LEFT_TO_OTHERS;
        let end = || started.elapsed() >= MOST_AT_ONCE || desk.hold.load(Ordering::Relaxed);
        let look = if enough { mem.gather(end) } else { Look::Nothing };
        wait = next_wait(look, wait, started.elapsed());
        orders = desk.lock();
        orders.working = false;
        desk.changed.notify_all();
        if !orders.stop && !orders.is_parked() {
            orders = desk.changed.wait_timeout(orders, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

fn next_wait(look: Look, last: Duration, worked: Duration) -> Duration {
    match look {
        Look::Some => SHORTEST_WAIT.max(worked),
        Look::Nothing => (last * 2).min(LONGEST_WAIT),
        Look::NoRoom => (last * 2).clamp(NO_ROOM_WAITS.0, NO_ROOM_WAITS.1),
    }
}

impl GuestMemory {
    /// Has every range gathered that has a page and isn't left alone, until `end` says so.
    fn gather(&self, end: impl Fn() -> bool) -> Look {
        let mut look = Look::Nothing;
        let mut next = 0;
        while let Some(n) = self.next_begun(next) {
            match self.gather_range(n) {
                Some(Gathered::Yes) => look = Look::Some,
                Some(Gathered::NoRoom) => return Look::NoRoom,
                Some(Gathered::Busy) | None => {}
            }
            if end() {
                return Look::Some;
            }
            next = n + 1;
        }
        look
    }

    /// `None` if there is nothing to gather in range `n` any more.
    fn gather_range(&self, n: usize) -> Option<Gathered> {
        let range = &self.gathered.get()[n];
        let _turn = range.turn();
        // It may have been given back since it was found.
        if self.next_begun(n) != Some(n) {
            return None;
        }
        // SAFETY: there is an entry for every whole range of our own mapping, which is aligned to one.
        let gathered = unsafe { gather_huge_page(self.ptr.as_ptr().add(n * RANGE)) };
        let tried = range.tried.load(Ordering::Relaxed);
        match gathered {
            Gathered::Yes => range.tried.store(LEFT_ALONE, Ordering::Relaxed),
            Gathered::Busy if tried + 1 < TRIES => range.tried.store(tried + 1, Ordering::Relaxed),
            Gathered::Busy => range.tried.store(LEFT_ALONE, Ordering::Relaxed),
            Gathered::NoRoom => {}
        }
        Some(gathered)
    }

    /// The next range from `n` on that has a page and isn't left alone.
    fn next_begun(&self, mut n: usize) -> Option<usize> {
        loop {
            n += self.gathered.get().get(n..)?.iter().position(|range| !range.is_left_alone())?;
            // Over all that nobody touched in one step.
            let data = self.next_data_range(n * RANGE)?.0 / RANGE;
            if data == n {
                return Some(n);
            }
            n = data;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    const RANGES: usize = 8;

    fn shared() -> Option<Arc<GuestMemory>> {
        if !crate::os::can_gather_huge_pages() {
            eprintln!("skipped: this kernel doesn't gather huge pages of shared memory");
            return None;
        }
        let mem = GuestMemory::new_split(0, 4 * RANGE, 1 << 32, RANGES * RANGE).unwrap();
        assert!(mem.gathered.begin(RANGES));
        Some(Arc::new(mem))
    }

    /// Whether something was gathered. `None` on a host that has no huge page to give now.
    fn look(mem: &GuestMemory) -> Option<bool> {
        for _ in 0..50 {
            match mem.gather(|| false) {
                Look::Some => return Some(true),
                Look::Nothing => return Some(false),
                Look::NoRoom => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        eprintln!("skipped: the host has no huge page left");
        None
    }

    /// `false` if the host has none, and this can't be tested.
    fn gathers(mem: &GuestMemory) -> bool {
        look(mem).inspect(|done| assert!(done, "what the guest began to use is gathered")).is_some()
    }

    /// How many bytes of the memory object the host holds in RAM.
    fn held(mem: &GuestMemory) -> usize {
        // SAFETY: `stat` is plain data that the call fills for our own descriptor.
        let mut found: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(mem.as_raw_fd(), &raw mut found) }, 0);
        found.st_blocks as usize * 512
    }

    /// The thread, for a host that says it has huge pages to spare.
    fn started(mem: &Arc<GuestMemory>) -> Gatherer {
        let prepared = Gatherer::prepare(mem).unwrap();
        let free = FreeMemory::stand_in(2 * LEFT_TO_OTHERS as u32);
        Prepared { free, ..prepared }.start().unwrap()
    }

    /// Waits until the thread has gathered the one range that is used. `false` if the host had no huge page.
    fn gathered(mem: &GuestMemory) -> bool {
        // Longer than the first waits when the host is short of them for a moment.
        let end = Instant::now() + Duration::from_secs(20);
        while held(mem) < RANGE && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Asked of other memory: here it would do the thread's work.
        if held(mem) < RANGE
            && let Some(other) = shared()
        {
            other.write_u64_le(0, 1).unwrap();
            if other.gather_range(0) == Some(Gathered::NoRoom) {
                eprintln!("skipped: the host has no huge page left");
                return false;
            }
        }
        assert_eq!(held(mem), RANGE);
        true
    }

    #[test]
    fn only_what_the_guest_touched_is_gathered_and_nothing_in_it_changes() {
        let Some(mem) = shared() else { return };
        // The second mapping is what a graphics process has.
        let peer = unsafe { crate::os::map_guest_ram(mem.as_raw_object(), mem.size()) }.unwrap();
        mem.write_u64_le(5 * 4096, 0x1234).unwrap();
        mem.write_u64_le((1 << 32) + 2 * RANGE as u64, 0x5678).unwrap();
        if !gathers(&mem) {
            return;
        }
        assert_eq!(held(&mem), 2 * RANGE);
        assert_eq!(mem.read_u64_le(5 * 4096), Some(0x1234));
        assert_eq!(mem.read_u64_le(4 * 4096), Some(0));
        // SAFETY: inside the peer's mapping of the same object.
        assert_eq!(unsafe { peer.as_ptr().add(6 * RANGE).cast::<u64>().read_volatile() }, 0x5678);
        assert_eq!(look(&mem), Some(false), "there is nothing left to do");
        // SAFETY: nothing uses the peer's mapping any more.
        unsafe { crate::os::unmap_guest_ram(peer, mem.size()) };
    }

    #[test]
    fn what_the_guest_gives_back_is_not_taken_again() {
        let Some(mem) = shared() else { return };
        mem.write_u64_le(0, 1).unwrap();
        mem.write_u64_le(RANGE as u64, 1).unwrap();
        if !gathers(&mem) {
            return;
        }
        // A part of the first range, as a balloon takes it, and all of the second.
        assert_eq!(mem.discard_range(4096, RANGE - 4096), Some(RANGE - 4096));
        assert_eq!(mem.discard_range(RANGE as u64, RANGE), Some(RANGE));
        assert_eq!(held(&mem), 4096);
        assert_eq!(look(&mem), Some(false));
        assert_eq!(held(&mem), 4096);
        // The whole range is as new, and is gathered when it is used again.
        mem.write_u64_le(RANGE as u64, 2).unwrap();
        if !gathers(&mem) {
            return;
        }
        assert_eq!(held(&mem), 4096 + RANGE);
        assert_eq!((mem.read_u64_le(0), mem.read_u64_le(RANGE as u64)), (Some(1), Some(2)));
    }

    #[test]
    fn it_looks_less_and_less_often_while_there_is_nothing_to_do_or_no_room() {
        let after = |looks: fn() -> Look, times: u32| {
            (0..times).fold(SHORTEST_WAIT, |last, _| next_wait(looks(), last, Duration::ZERO))
        };
        assert_eq!(after(|| Look::Nothing, 40), LONGEST_WAIT);
        assert_eq!([1, 2, 40].map(|n| after(|| Look::NoRoom, n).as_secs()), [1, 2, 60]);
        assert_eq!(next_wait(Look::Some, NO_ROOM_WAITS.1, Duration::ZERO), SHORTEST_WAIT);
        assert_eq!(next_wait(Look::Some, SHORTEST_WAIT, MOST_AT_ONCE), MOST_AT_ONCE, "it rests as long");
    }

    #[test]
    fn a_range_given_back_after_it_was_found_is_not_filled_again() {
        let Some(mem) = shared() else { return };
        // Above 4 GiB, where a place in RAM isn't its place in the memory object.
        let gpa = (1 << 32) + RANGE as u64;
        let n = 5;
        mem.write_u64_le(gpa, 1).unwrap();
        assert_eq!(mem.next_begun(0), Some(n));
        assert_eq!(mem.discard_range(gpa + 4096, RANGE - 4096), Some(RANGE - 4096));
        assert_eq!((mem.gather_range(n), held(&mem)), (None, 4096), "a part is a hole that stays");

        assert_eq!(mem.discard_range(gpa, RANGE), Some(RANGE));
        assert_eq!((mem.gather_range(n), held(&mem)), (None, 0), "and all of it is gone");
        mem.write_u64_le(gpa, 2).unwrap();
        assert_eq!(mem.next_begun(0), Some(n), "but as new when it is used again");
    }

    #[test]
    fn a_range_is_given_back_and_gathered_by_turns() {
        let Some(mem) = shared() else { return };
        mem.write_u64_le(0, 1).unwrap();
        // As the thread has it while it gathers.
        let turn = mem.gathered.get()[0].turn();
        let balloon = std::thread::spawn({
            let mem = Arc::clone(&mem);
            move || mem.discard_range(0, RANGE)
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!((held(&mem), balloon.is_finished()), (4096, false));
        mem.gathered.get()[0].tried.store(LEFT_ALONE, Ordering::Relaxed);
        drop(turn);
        assert_eq!(balloon.join().unwrap(), Some(RANGE));
        mem.write_u64_le(0, 2).unwrap();
        assert_eq!(mem.next_begun(0), Some(0), "what was given back last has the last word");

        let turn = mem.gathered.get()[0].turn();
        let gatherer = std::thread::spawn({
            let mem = Arc::clone(&mem);
            move || mem.gather_range(0)
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!((held(&mem), gatherer.is_finished()), (4096, false));
        drop(turn);
        gatherer.join().unwrap();
    }

    #[test]
    fn a_balloons_holes_stay_while_the_thread_is_at_work() {
        let Some(mem) = shared() else { return };
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    mem.gather(|| false);
                }
            });
            for round in 0..500 {
                mem.write_u64_le(0, round).unwrap();
                mem.discard_range(4096, RANGE - 4096).unwrap();
                let found = (held(&mem), mem.read_u64_le(0));
                mem.discard_range(0, RANGE).unwrap();
                if found != (4096, Some(round)) || held(&mem) != 0 {
                    done.store(true, Ordering::Relaxed);
                    panic!("round {round}: {found:?}, then {}", held(&mem));
                }
            }
            done.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn a_page_that_is_held_is_given_up_after_a_few_tries() {
        let Some(mem) = shared() else { return };
        mem.write_u64_le(0, 1).unwrap();
        let (_read, write) = std::io::pipe().unwrap();
        let page = libc::iovec { iov_base: mem.host_ptr().cast(), iov_len: 4096 };
        // SAFETY: one page of our own mapping, which outlives the pipe that keeps the page.
        assert_eq!(unsafe { libc::vmsplice(write.as_raw_fd(), &raw const page, 1, 0) }, 4096);
        for _ in 0..TRIES {
            assert_eq!(mem.gather_range(0), Some(Gathered::Busy));
        }
        assert_eq!((mem.gather_range(0), held(&mem)), (None, 4096));
    }

    #[test]
    #[ignore = "needs a cgroup of its own with memory.max at 64 MiB and no swap"]
    fn a_full_cgroup_uses_up_no_tries() {
        let mem = shared().unwrap();
        mem.write_u64_le(0, 1).unwrap();
        let groups = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        let folder = format!("/sys/fs/cgroup{}", groups.trim().strip_prefix("0::").unwrap());
        let read = |name: &str| std::fs::read_to_string(format!("{folder}/{name}")).unwrap();
        let limit: usize = read("memory.max").trim().parse().unwrap();
        let mut full = Vec::new();
        let mut refused = 0;
        // The kernel finds room in its cache of files at first, so that it takes a few rounds to be full.
        for _ in 0..100 {
            while read("memory.current").trim().parse::<usize>().unwrap() + (1 << 20) < limit {
                full.push(vec![1u8; 64 << 10]);
            }
            match mem.gather_range(0) {
                Some(Gathered::NoRoom) => refused += 1,
                Some(Gathered::Yes) => {
                    mem.discard_range(0, RANGE).unwrap();
                    mem.write_u64_le(0, 1).unwrap();
                }
                other => panic!("{other:?} after {refused} times without room"),
            }
            if refused > TRIES {
                break;
            }
        }
        assert!(refused > TRIES, "the cgroup is never full");
        drop(full);
        assert_eq!(mem.gather_range(0), Some(Gathered::Yes));
    }

    #[test]
    fn a_parked_thread_takes_no_memory_until_the_machine_runs_again() {
        if !crate::os::can_gather_huge_pages() {
            return;
        }
        let mem = Arc::new(GuestMemory::new_shm(0, 4 * RANGE).unwrap());
        let gatherer = started(&mem);
        let parking = gatherer.parking();
        let stays = || {
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(held(&mem), 4096);
        };
        parking.set_paused(true);
        assert!(parking.is_parked());
        mem.write_u64_le(0, 1).unwrap();
        stays();
        let in_reset = parking.for_reset();
        parking.set_paused(false);
        stays();
        parking.set_paused(true);
        drop(in_reset);
        stays();
        parking.set_paused(false);
        // A parked thread waits without an end, so it must have been woken.
        if !gathered(&mem) {
            return;
        }
        parking.set_paused(true);
        drop(gatherer);
    }

    #[test]
    fn the_thread_gathers_ends_when_told_and_leaves_ram_of_ones_own_to_the_kernel() {
        let own = Arc::new(GuestMemory::new_split_own(0, RANGE, 1 << 32, RANGE).unwrap());
        assert!(Gatherer::prepare(&own).is_none());
        if !crate::os::can_gather_huge_pages() {
            return;
        }
        let mem = Arc::new(GuestMemory::new_shm(0, 2 * RANGE).unwrap());
        let gatherer = started(&mem);
        mem.write_u64_le(8, 3).unwrap();
        if !gathered(&mem) {
            return;
        }
        assert_eq!(mem.read_u64_le(8), Some(3));
        drop(gatherer);
        assert_eq!(Arc::strong_count(&mem), 1, "the thread has gone");
    }
}
