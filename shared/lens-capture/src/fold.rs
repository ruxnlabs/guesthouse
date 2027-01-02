//! Works a run's events into its frames as they come, so that a long run costs no more memory than a short one.
//!
//! Nothing is kept of an event once it is counted. What takes its place is, for each address, how long
//! threads ran and stood still there, once for the slow frames and once for the others. Only the last
//! moment's events are held, as Windows hands over each processor's events in one piece and so out of order.
//!
//! Where a thread spent its time is known from the switches alone, without a processor that can sample:
//!
//! - From its switch in to its next switch out a thread ran (`on`).
//! - From its switch out to its next switch in it did not (`off`). If it could have run on, because Windows
//!   took the processor away from it, that part is also counted as `ready`.
//! - Both go to the place where the thread stopped. That is in its callstack at the switch out, and still is
//!   at the next switch in, which is the one Windows walks. For a thread that was made to stop it is a sample
//!   of what it ran. For one that waits it is the wait its work led to. What a thread ran last, after which it
//!   never came back, is at no known place.

use crate::correlator::{CorrelatedHotspot, FrameProfileReport, rank};
use crate::frames::{FrameName, UNKNOWN_FRAME};
use guesthouse_guest_exec::{DigestFrames, LensOpen};
use std::collections::{BTreeMap, HashMap};

/// The address that stands for a place nothing is known of.
pub const UNKNOWN_ADDR: u64 = 0;

/// How long events are held to bring them into order, in milliseconds. Windows hands over a processor's
/// events when a buffer is full or after a second, the shortest time there is, so an idle processor's come
/// up to that much later than a busy one's.
const HOLD_MS: u64 = 1_500;
/// How much more comes in before the next of them are counted.
const STEP_MS: u64 = 250;
/// The most events that are held. Beyond it the older half is counted early.
const MAX_HELD: usize = 524_288;
/// The most frames a run has. At 1000 a second that is a quarter of an hour.
const MAX_FRAMES: usize = 1 << 20;
const MAX_PRESENTERS: usize = 64;
/// The most places that are told apart. What is spent at any more counts as spent at an unknown one.
const MAX_ADDRS: usize = 65_536;
/// How many of a thread's stops wait for their stacks at a time. Windows walks a stack only when the thread gets
/// back to its program, and it may stop again in the kernel before that.
const MAX_RESTS: usize = 4;
/// The most threads that are followed at a time.
const MAX_THREADS: usize = 16_384;
/// A processor that can sample does so once in this many milliseconds.
const SAMPLE_MS: u64 = 1;

/// Why a thread gave up its processor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leaves {
    /// It waits for something.
    Waits,
    /// It could have run on.
    Ready,
    /// It is over.
    Ends,
    /// It was over at some time before, which was missed, as another thread has its number now.
    Gone,
}

/// One event of a run. Threads that are not the run's own are `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoldEvent {
    /// A frame is done.
    Present,
    /// A processor goes from one thread to another.
    Switch { old: Option<(u32, Leaves)>, new: Option<u32> },
    /// A thread was seen running, with its callstack or at least the innermost address of it.
    Sample { tid: u32, addrs: Vec<u64>, is_whole: bool },
    /// The callstack that belongs to this thread's event at the time `of`.
    Stack { tid: u32, of: u64, addrs: Vec<u64> },
}

impl FoldEvent {
    /// What comes first of two events of the same time.
    fn order(&self) -> u8 {
        match self {
            Self::Present => 0,
            // A thread that goes from one processor to another stops first.
            Self::Switch { old: Some(_), .. } => 1,
            Self::Switch { .. } => 2,
            Self::Sample { .. } => 3,
            Self::Stack { .. } => 4,
        }
    }
}

type ThreadId = (u32, u32); // process and thread
type Span = (u64, u64);

/// A thread's last time on a processor and its time without one after that, which both go to one place.
#[derive(Debug)]
struct Rest {
    on: Option<Span>,
    off: Span,
    is_ready: bool,
}

#[derive(Debug)]
enum Now {
    Runs { since: u64, switched_in: bool },
    Stands { on: Option<Span>, since: u64, is_ready: bool, addr: Option<u64> },
}

#[derive(Debug)]
struct Thread {
    /// Index and sum of this thread's slices in the last frame in which it ran.
    busy: (usize, u64),
    now: Now,
    /// What only lacks the stack, the last one at the end.
    rests: Vec<Rest>,
    /// The same for a sample: when it was and the innermost address.
    sample: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    On,
    Off,
    Ready,
}

/// Time at one place, in ticks.
#[derive(Debug, Clone, Copy, Default)]
struct Spent {
    on: u64,
    /// All the time without a processor, `ready` among it.
    off: u64,
    ready: u64,
}

impl Spent {
    fn add(&mut self, kind: Kind, ticks: u64) {
        match kind {
            Kind::On => self.on += ticks,
            Kind::Off => self.off += ticks,
            Kind::Ready => {
                self.off += ticks;
                self.ready += ticks;
            }
        }
    }

    fn join(&mut self, other: Self) {
        self.on += other.on;
        self.off += other.off;
        self.ready += other.ready;
    }

    fn total(self) -> u64 {
        self.on + self.off
    }
}

#[derive(Debug, Default)]
struct Places(HashMap<u64, Spent>);

impl Places {
    fn at(&mut self, addr: u64) -> &mut Spent {
        let addr = if self.0.len() < MAX_ADDRS || self.0.contains_key(&addr) { addr } else { UNKNOWN_ADDR };
        self.0.entry(addr).or_default()
    }
}

/// The frames so far, and what was spent where in them.
#[derive(Debug, Default)]
struct Timeline {
    /// When each frame was done, in order. A frame goes from one to the next.
    done: Vec<u64>,
    /// How much of the time up to each of them was in slow frames.
    slow_until: Vec<u64>,
    /// Longest time on one thread so far, per interval. The last is still open.
    busiest: Vec<u64>,
    /// For the frame that is not done yet, so that nobody knows which of the two it is.
    open: Places,
}

#[derive(Debug, Default)]
struct Frames {
    // All processes share the same caps for frame history and completed work.
    timelines: BTreeMap<u32, Timeline>,
    // Counts and last QPC need no timeline. Keep counting even after a
    // timeline fills or the event arrives too late to fold.
    activity: HashMap<u32, (u64, u64)>,
    untracked_presents: u64,
    count: usize,
    presents_dropped: u64,
    open_places: usize,
    slow_from: u64,
    slow: Places,
    normal: Places,
    before: Places,
}

impl Timeline {
    /// Switches are counted in time order. A span known only at switch out can
    /// cover several completed frames. No wait for the stack is needed here.
    fn ran(&mut self, thread: &mut Thread, from: u64, to: u64) {
        let start = self.done.partition_point(|&at| at <= from).saturating_sub(1);
        for i in start..self.done.len() {
            let begin = self.done[i].max(from);
            if begin >= to {
                break;
            }
            let end = self.done.get(i + 1).copied().unwrap_or(to).min(to);
            if thread.busy.0 != i {
                thread.busy = (i, 0);
            }
            thread.busy.1 += end - begin;
            self.busiest[i] = self.busiest[i].max(thread.busy.1);
        }
    }

    fn present(&mut self, at: u64, slow_from: u64, slow: &mut Places, normal: &mut Places) {
        let mut slow_until = 0;
        if let (Some(&last), Some(&until)) = (self.done.last(), self.slow_until.last()) {
            let took = at - last;
            let is_slow = took > slow_from;
            slow_until = until + if is_slow { took } else { 0 };
            let places = if is_slow { slow } else { normal };
            for (addr, spent) in self.open.0.drain() {
                places.at(addr).join(spent);
            }
        }
        self.done.push(at);
        self.slow_until.push(slow_until);
        self.busiest.push(0);
    }

    /// How much of the time up to `at` was in slow frames that are done.
    fn slow_before(&self, at: u64) -> u64 {
        let next = self.done.partition_point(|&done| done <= at);
        let Some(last) = next.checked_sub(1) else { return 0 };
        let until = self.slow_until[last];
        match self.slow_until.get(next) {
            Some(&after) if after > until => until + (at - self.done[last]),
            _ => until,
        }
    }
}

impl Frames {
    fn note_present(&mut self, pid: u32, at: u64) {
        const MAX_COUNTS: usize = 65_536;
        if self.activity.len() == MAX_COUNTS && !self.activity.contains_key(&pid) {
            self.untracked_presents = self.untracked_presents.saturating_add(1);
            return;
        }
        let (count, last) = self.activity.entry(pid).or_default();
        *count = count.saturating_add(1);
        *last = at.max(*last);
    }

    fn last_present_qpc(&self) -> Option<u64> {
        // Break ties by the more recent present. If an untracked process
        // could have drawn as many, we cannot rule out a hung main window.
        let &(count, last) = self.activity.values().max()?;
        (count > self.untracked_presents).then_some(last)
    }

    fn present(&mut self, pid: u32, at: u64) -> bool {
        if self.count >= MAX_FRAMES
            || (self.timelines.len() >= MAX_PRESENTERS && !self.timelines.contains_key(&pid))
        {
            return false;
        }
        self.count += 1;
        let line = self.timelines.entry(pid).or_default();
        self.open_places -= line.open.0.len();
        line.present(at, self.slow_from, &mut self.slow, &mut self.normal);
        if line.open.0.capacity() > MAX_ADDRS / MAX_PRESENTERS {
            line.open = Places::default();
        }
        true
    }

    fn durations(&self) -> impl Iterator<Item = u64> + '_ {
        self.timelines.values().flat_map(|t| t.done.windows(2).map(|w| w[1] - w[0]))
    }

    /// Counts a time that is over.
    fn spend(&mut self, pid: u32, (from, to): Span, kind: Kind, addr: u64) {
        let Some(line) = self.timelines.get_mut(&pid) else {
            self.before.at(addr).add(kind, to - from);
            return;
        };
        let first = line.done[0];
        if from < first.min(to) {
            self.before.at(addr).add(kind, first.min(to) - from);
        }
        let Some(&last) = line.done.last() else { return };
        let from = from.max(first);
        if to > last.max(from) {
            let places = &mut line.open.0;
            let addr =
                if self.open_places < MAX_ADDRS || places.contains_key(&addr) { addr } else { UNKNOWN_ADDR };
            places
                .entry(addr)
                .or_insert_with(|| {
                    self.open_places += 1;
                    Spent::default()
                })
                .add(kind, to - last.max(from));
        }
        let to = to.min(last);
        if to > from {
            let slow = line.slow_before(to) - line.slow_before(from);
            if slow > 0 {
                self.slow.at(addr).add(kind, slow);
            }
            if to - from > slow {
                self.normal.at(addr).add(kind, to - from - slow);
            }
        }
    }
}

/// Takes one run's events in and says at its end which frames were slow and where their time went.
#[derive(Debug)]
pub struct FrameFolder {
    ticks_per_ms: f64,
    freq: u64,
    hold: u64,
    step: u64,
    sample: u64,
    /// Whether the switches are all there is to know the running time from.
    has_no_samples: bool,
    slow_frame_ms: f64,
    held: Vec<(u64, u32, FoldEvent)>,
    newest: u64,
    /// Everything up to here is counted already.
    counted: Option<u64>,
    /// When to count the next of them.
    next: u64,
    dropped: u32,
    threads: HashMap<ThreadId, Thread>,
    frames: Frames,
}

impl Default for FrameFolder {
    fn default() -> Self {
        Self::new(1_000_000_000, LensOpen::DEFAULT_SLOW_FRAME_MS, true)
    }
}

impl FrameFolder {
    /// `ticks_per_s` is what the events' times count in. With `has_no_samples` the running time is taken from
    /// the switches.
    pub fn new(ticks_per_s: u64, slow_frame_ms: f64, has_no_samples: bool) -> Self {
        let ticks_per_s = ticks_per_s.max(1);
        let ticks = |ms: u64| (u128::from(ticks_per_s) * u128::from(ms) / 1_000).max(1) as u64;
        let slow_frame_ms = if slow_frame_ms.is_finite() && slow_frame_ms > 0.0 {
            slow_frame_ms
        } else {
            LensOpen::DEFAULT_SLOW_FRAME_MS
        };
        let ticks_per_ms = ticks_per_s as f64 / 1_000.0;
        Self {
            ticks_per_ms,
            freq: ticks_per_s,
            hold: ticks(HOLD_MS),
            step: ticks(STEP_MS),
            sample: ticks(SAMPLE_MS),
            has_no_samples,
            slow_frame_ms,
            held: Vec::new(),
            newest: 0,
            counted: None,
            next: 0,
            dropped: 0,
            threads: HashMap::new(),
            frames: Frames { slow_from: (slow_frame_ms * ticks_per_ms) as u64, ..Frames::default() },
        }
    }

    pub fn slow_frame_ms(&self) -> f64 {
        self.slow_frame_ms
    }

    /// How many events could not be counted, as they came too late or there were too many frames or threads.
    pub fn dropped(&self) -> u32 {
        self.dropped
    }

    /// Takes in what happened at `at`. `place_of` says which address of a callstack stands for it.
    pub fn push(&mut self, at: u64, event: FoldEvent, place_of: &mut impl FnMut(&[u64]) -> u64) {
        self.push_for(0, at, event, place_of);
    }

    /// Count an event in one process. Split a switch between processes into
    /// its two halves before passing it here.
    pub fn push_for(
        &mut self,
        pid: u32,
        at: u64,
        event: FoldEvent,
        place_of: &mut impl FnMut(&[u64]) -> u64,
    ) {
        if let FoldEvent::Switch { old: old @ Some(_), new: new @ Some(_) } = event {
            self.push_for(pid, at, FoldEvent::Switch { old, new: None }, place_of);
            return self.push_for(pid, at, FoldEvent::Switch { old: None, new }, place_of);
        }
        if matches!(event, FoldEvent::Present) {
            self.frames.note_present(pid, at);
        }
        if self.counted.is_some_and(|counted| at < counted) {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        if self.held.is_empty() && self.counted.is_none() {
            self.next = at.saturating_add(self.hold + self.step);
        }
        self.newest = self.newest.max(at);
        self.held.push((at, pid, event));
        if self.newest >= self.next {
            self.next = self.newest.saturating_add(self.step);
            self.count_until(self.newest.saturating_sub(self.hold), place_of);
        }
        if self.held.len() >= MAX_HELD {
            self.sort();
            let middle = self.held[MAX_HELD / 2].0;
            self.count_until(middle, place_of);
        }
    }

    /// Counts what is left. Nothing may come after it.
    pub fn finish(&mut self, place_of: &mut impl FnMut(&[u64]) -> u64) {
        self.count_until(u64::MAX, place_of);
        let mut full_from = BTreeMap::new();
        for ((pid, _), mut thread) in std::mem::take(&mut self.threads) {
            self.settle(pid, &mut thread);
            match thread.now {
                // A captured switch-in covers the tail of completed frames. Never
                // extend a lone profile sample or a wait to the end of the run.
                Now::Runs { since, switched_in: true } => {
                    if let Some(line) = self.frames.timelines.get_mut(&pid) {
                        // Skip whole frames covered by an earlier switch-in.
                        let end = full_from.entry(pid).or_insert_with(|| *line.done.last().unwrap());
                        if since < *end {
                            line.ran(&mut thread, since, *end);
                            *end = line.done[line.done.partition_point(|&at| at < since)];
                        }
                    }
                }
                Now::Runs { .. } => {}
                Now::Stands { on, addr, .. } => self.ran(pid, on, addr.unwrap_or(UNKNOWN_ADDR)),
            }
        }
    }

    fn sort(&mut self) {
        // Stable, as it is fast for what comes in few ordered pieces.
        self.held.sort_by_key(|(at, _, event)| (*at, event.order()));
    }

    fn count_until(&mut self, until: u64, place_of: &mut impl FnMut(&[u64]) -> u64) {
        self.sort();
        let later = self.held.split_off(self.held.partition_point(|&(at, _, _)| at <= until));
        for (at, pid, event) in std::mem::replace(&mut self.held, later) {
            self.count(pid, at, event, place_of);
        }
        self.counted = self.counted.max(Some(until));
    }

    fn count(&mut self, pid: u32, at: u64, event: FoldEvent, place_of: &mut impl FnMut(&[u64]) -> u64) {
        match event {
            FoldEvent::Present => {
                if !self.frames.present(pid, at) {
                    self.frames.presents_dropped = self.frames.presents_dropped.saturating_add(1);
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
            FoldEvent::Switch { old, new } => {
                if let Some((tid, leaves)) = old {
                    self.stops(at, (pid, tid), leaves);
                }
                if let Some(tid) = new {
                    self.starts(at, (pid, tid));
                }
            }
            FoldEvent::Sample { tid, addrs, is_whole } => {
                let addr = place_of(&addrs);
                if is_whole {
                    return self.sampled(pid, at, addr);
                }
                let before = self.thread((pid, tid), at).and_then(|thread| thread.sample.replace((at, addr)));
                if let Some((at, addr)) = before {
                    self.sampled(pid, at, addr);
                }
            }
            FoldEvent::Stack { tid, of, addrs } => {
                // The kernel's part of a stack comes by itself, and nothing is left of it here.
                if addrs.is_empty() {
                    return;
                }
                let Some(thread) = self.threads.get_mut(&(pid, tid)) else { return };
                let place = place_of(&addrs);
                if thread.sample.is_some_and(|(at, _)| at == of) {
                    thread.sample = None;
                    return self.sampled(pid, of, place);
                }
                let is_of_it = |rest: &Rest| rest.off.0 <= of && of <= rest.off.1;
                if let Some(at) = thread.rests.iter().position(is_of_it) {
                    let rest = thread.rests.remove(at);
                    self.rested(pid, rest, place);
                } else if let Now::Stands { since, addr, .. } = &mut thread.now
                    && *since <= of
                {
                    addr.get_or_insert(place);
                }
            }
        }
    }

    /// The thread, which is taken to run since `at` if it was not seen before.
    fn thread(&mut self, tid: ThreadId, at: u64) -> Option<&mut Thread> {
        if self.threads.len() >= MAX_THREADS && !self.threads.contains_key(&tid) {
            self.dropped = self.dropped.saturating_add(1);
            return None;
        }
        let new = || Thread {
            busy: (0, 0),
            now: Now::Runs { since: at, switched_in: false },
            rests: Vec::new(),
            sample: None,
        };
        Some(self.threads.entry(tid).or_insert_with(new))
    }

    fn stops(&mut self, at: u64, tid: ThreadId, leaves: Leaves) {
        let pid = tid.0;
        let is_ready = match leaves {
            Leaves::Waits => false,
            Leaves::Ready => true,
            Leaves::Ends | Leaves::Gone => return self.ends(at, tid, leaves == Leaves::Ends),
        };
        let Some(thread) = self.thread(tid, at) else { return };
        let now = Now::Stands { on: None, since: at, is_ready, addr: None };
        match std::mem::replace(&mut thread.now, now) {
            // One that was not seen before counts as running since now.
            Now::Runs { since, .. } => {
                if let Now::Stands { on, .. } = &mut thread.now {
                    *on = (since < at).then_some((since, at));
                }
                if let Some(line) = self.frames.timelines.get_mut(&pid) {
                    line.ran(self.threads.get_mut(&tid).unwrap(), since, at);
                }
            }
            // It came and went again unseen, so since when it ran is not known.
            Now::Stands { on, addr, .. } => self.ran(pid, on, addr.unwrap_or(UNKNOWN_ADDR)),
        }
    }

    fn ends(&mut self, at: u64, tid: ThreadId, is_now: bool) {
        let pid = tid.0;
        let Some(mut thread) = self.threads.remove(&tid) else { return };
        self.settle(pid, &mut thread);
        match thread.now {
            Now::Runs { since, .. } if is_now => {
                if let Some(line) = self.frames.timelines.get_mut(&pid) {
                    line.ran(&mut thread, since, at);
                }
                self.ran(pid, Some((since, at)), UNKNOWN_ADDR);
            }
            Now::Runs { .. } => {}
            Now::Stands { on, addr, .. } => self.ran(pid, on, addr.unwrap_or(UNKNOWN_ADDR)),
        }
    }

    fn starts(&mut self, at: u64, tid: ThreadId) {
        let pid = tid.0;
        let Some(thread) = self.thread(tid, at) else { return };
        // One that already runs was switched out unseen.
        let Now::Stands { on, since, is_ready, addr } =
            std::mem::replace(&mut thread.now, Now::Runs { since: at, switched_in: true })
        else {
            return;
        };
        let rest = Rest { on, off: (since, at), is_ready };
        if let Some(addr) = addr {
            return self.rested(pid, rest, addr);
        }
        thread.rests.push(rest);
        if thread.rests.len() > MAX_RESTS {
            let oldest = thread.rests.remove(0);
            self.rested(pid, oldest, UNKNOWN_ADDR);
        }
    }

    /// Counts what of a thread still waited for its stack.
    fn settle(&mut self, pid: u32, thread: &mut Thread) {
        for rest in std::mem::take(&mut thread.rests) {
            self.rested(pid, rest, UNKNOWN_ADDR);
        }
        if let Some((at, innermost)) = thread.sample.take() {
            self.sampled(pid, at, innermost);
        }
    }

    fn rested(&mut self, pid: u32, Rest { on, off, is_ready }: Rest, addr: u64) {
        self.ran(pid, on, addr);
        self.frames.spend(pid, off, if is_ready { Kind::Ready } else { Kind::Off }, addr);
    }

    fn ran(&mut self, pid: u32, span: Option<Span>, addr: u64) {
        if let Some(span) = span.filter(|_| self.has_no_samples) {
            self.frames.spend(pid, span, Kind::On, addr);
        }
    }

    fn sampled(&mut self, pid: u32, at: u64, addr: u64) {
        if !self.has_no_samples {
            self.frames.spend(pid, (at, at.saturating_add(self.sample)), Kind::On, addr);
        }
    }

    /// The addresses that names are needed for, those that matter most first and no more than `most`.
    pub fn addrs(&self, most: usize) -> Vec<u64> {
        let ranked = |places: &Places| {
            let mut addrs: Vec<(u64, u64)> =
                places.0.iter().map(|(&at, spent)| (spent.total(), at)).collect();
            addrs.sort_unstable_by_key(|&(spent, addr)| (std::cmp::Reverse(spent), addr));
            addrs
        };
        // Only what is in slow frames is ever said, or without frames what is in the whole run. The others are
        // for telling whether it is always there.
        let Frames { slow, normal, before, .. } = &self.frames;
        let mut opened = Places::default();
        let (first, then) = if self.frames.durations().next().is_none() {
            for (&addr, &spent) in self.frames.timelines.values().flat_map(|t| &t.open.0) {
                opened.at(addr).join(spent);
            }
            (before, &opened)
        } else {
            (slow, normal)
        };
        let then_only = ranked(then).into_iter().filter(|(_, addr)| !first.0.contains_key(addr));
        let addrs = ranked(first).into_iter().chain(then_only).map(|(_, addr)| addr);
        addrs.filter(|&addr| addr != UNKNOWN_ADDR).take(most).collect()
    }

    /// One-based number in `frame.times` of a Present_Start counted by the fold.
    /// No match for a dropped or ambiguous timestamp.
    pub fn present_number(&self, pid: u32, at: u64) -> Option<u64> {
        let done = &self.frames.timelines.get(&pid)?.done;
        let i = done.partition_point(|&t| t < at);
        (done.get(i) == Some(&at) && done.get(i + 1) != Some(&at)).then_some(i as u64 + 1)
    }

    /// The report, with each place by its name. Places of one name count as one.
    pub fn report(&self, mut name_of: impl FnMut(u64) -> FrameName) -> FrameProfileReport {
        let ms = |ticks: u64| ticks as f64 / self.ticks_per_ms;
        let durations = self.frames.durations().map(ms);
        let mut durations: Vec<f64> = durations.collect();
        let mut name = |addr| if addr == UNKNOWN_ADDR { UNKNOWN_FRAME.into() } else { name_of(addr) };
        let share = |part: u64, all: u64| if all > 0 { part as f64 / all as f64 } else { 0.0 };
        if durations.is_empty() {
            // A program that drew nothing has no slow frames to tell apart, so this is what took the most time
            // in all. That all counts as normal.
            let mut by_name: HashMap<FrameName, Spent> = HashMap::new();
            for (&addr, &spent) in
                self.frames.before.0.iter().chain(self.frames.timelines.values().flat_map(|t| &t.open.0))
            {
                by_name.entry(name(addr)).or_default().join(spent);
            }
            let all: u64 = by_name.values().map(|spent| spent.total()).sum();
            let hotspots = by_name.into_iter().map(|(frame, spent)| CorrelatedHotspot {
                frame: frame.to_string(),
                on_ms: ms(spent.on),
                off_ms: ms(spent.off),
                ready_ms: ms(spent.ready),
                slow_share: 0.0,
                normal_share: share(spent.total(), all),
            });
            return FrameProfileReport {
                last_present_qpc: self.frames.last_present_qpc(),
                presents_dropped: self.frames.presents_dropped,
                hotspots: rank(hotspots.collect(), false),
                ..FrameProfileReport::default()
            };
        }
        let spikes = self.frames.durations().filter(|&t| t > self.frames.slow_from).count();
        let count = durations.len() as u64;
        durations.sort_by(f64::total_cmp);
        let tenths = |ms: f64| Some((ms * 10.0).round() / 10.0);
        let frames = DigestFrames {
            count,
            p50_ms: tenths(nearest_rank(&durations, 50)),
            p95_ms: tenths(nearest_rank(&durations, 95)),
            max_ms: tenths(durations[durations.len() - 1]),
            spikes: spikes as u64,
        };

        let times = crate::frame_times::windows(
            self.freq,
            self.frames.timelines.iter().map(|(&pid, t)| (pid, t.done.as_slice())),
        );
        durations.clear();
        for t in self.frames.timelines.values() {
            durations.extend(t.busiest[..t.done.len() - 1].iter().copied().filter(|&t| t > 0).map(ms));
        }
        // Switch-free intervals with no observed running thread are unknown.
        let busiest_thread_ms = if durations.len() > count as usize / 2 {
            durations.sort_by(f64::total_cmp);
            // To a hundredth, as a program without a limit can draw a frame in a tenth of a millisecond.
            Some((nearest_rank(&durations, 50) * 100.0).round() / 100.0)
        } else {
            None
        };
        let mut by_name: HashMap<FrameName, (Spent, Spent)> = HashMap::new();
        for (&addr, &spent) in &self.frames.slow.0 {
            by_name.entry(name(addr)).or_default().0.join(spent);
        }
        for (&addr, &spent) in &self.frames.normal.0 {
            by_name.entry(name(addr)).or_default().1.join(spent);
        }
        let all_slow: u64 = by_name.values().map(|(slow, _)| slow.total()).sum();
        let all_normal: u64 = by_name.values().map(|(_, normal)| normal.total()).sum();
        let slow = by_name.into_iter().filter(|(_, (slow, _))| slow.total() > 0);
        let hotspots = slow.map(|(frame, (slow, normal))| CorrelatedHotspot {
            frame: frame.to_string(),
            on_ms: ms(slow.on),
            off_ms: ms(slow.off),
            ready_ms: ms(slow.ready),
            slow_share: share(slow.total(), all_slow),
            normal_share: share(normal.total(), all_normal),
        });
        FrameProfileReport {
            last_present_qpc: self.frames.last_present_qpc(),
            presents_dropped: self.frames.presents_dropped,
            hotspots: rank(hotspots.collect(), true),
            slow_frame_count: frames.spikes,
            normal_frame_count: count - frames.spikes,
            frames: Some(frames),
            busiest_thread_ms,
            times,
        }
    }
}

/// The value at this percentile of `sorted`, which has at least one.
fn nearest_rank(sorted: &[f64], percent: usize) -> f64 {
    let rank = (sorted.len() * percent).div_ceil(100).max(1);
    sorted[rank.min(sorted.len()) - 1]
}

#[cfg(test)]
#[path = "fold_tests.rs"]
mod tests;
