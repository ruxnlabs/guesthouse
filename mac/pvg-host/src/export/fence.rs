// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Reader-release fence queue for safe-by-default zero-copy IOSurface scanout.
//!
//! When a guest swapchain alternates between helper-owned IOSurfaces (`A`, `B`, ...), acknowledging
//! flip `B` (`told(seq_B, true)`) returns the previous scanout surface `A` to the guest for
//! rendering. [`DirectFenceQueue`] holds `told(seq_B)` until every `rmframes` reader has released
//! `A` (and any producer GPU wait fence on `B` has completed), eliminating tearing without adding a
//! host blit copy.
//!
//! If a reader stalls or stays occluded past [`READER_FENCE_TIMEOUT`], the fence completes so the
//! guest flip never hangs, and zero-copy automatically backs off to the GPU-blit slot pool until
//! that stalled slot is released.
//!
//! A reader that works, but on a display slower than the guest, gives `A` back only when it shows
//! `B`, and the guest would run at that display's rate. After a wait past [`READER_HOLD_LIMIT`]
//! frames are copied for a while ([`CopyPause`]), which holds no flip.

use super::ShowTold;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Minimum distinct registered scanout surfaces before zero-copy direct publish engages.
/// Single-buffered guests stay on the blit pool and can never overwrite an active reader surface.
pub(super) const MIN_DIRECT_SURFACES: u32 = 2;

/// Maximum time a flip acknowledgement waits on a stalled or occluded reader before backing off
/// zero-copy to the fallback blit pool so the guest never hits a flip timeout or TDR.
pub(super) const READER_FENCE_TIMEOUT: Duration = Duration::from_millis(150);

/// The longest a reader may keep a flip waiting before frames are copied for a while: more than a
/// 240 Hz display takes to show the next frame.
pub(super) const READER_HOLD_LIMIT: Duration = Duration::from_millis(5);
/// How long frames are copied before zero-copy is tried again. It doubles, to the most, each time
/// the try ends in another long wait: a try costs the guest a frame of the slow display.
pub(super) const FIRST_COPY_PAUSE: Duration = Duration::from_secs(1);
pub(super) const MOST_COPY_PAUSE: Duration = Duration::from_secs(32);

/// The time in which frames are copied because a reader held the guest back.
#[derive(Default)]
struct CopyPause {
    until: Option<Instant>,
    length: Duration,
    /// When the first frame without a copy was shown since the last pause.
    tried: Option<Instant>,
}

impl CopyPause {
    fn is_on(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    fn held_back(&mut self, now: Instant) {
        if self.is_on(now) {
            return;
        }
        let soon = self.tried.is_some_and(|tried| now.duration_since(tried) < FIRST_COPY_PAUSE);
        let again = soon && !self.length.is_zero();
        self.length = if again { (self.length * 2).min(MOST_COPY_PAUSE) } else { FIRST_COPY_PAUSE };
        self.until = Some(now + self.length);
        self.tried = None;
    }
}

/// Currently presented helper-owned zero-copy scanout slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ActiveDirect {
    pub(super) generation: u32,
    pub(super) slot: i32,
    pub(super) mapping: u32,
}

struct PendingFence {
    seq: u64,
    told: ShowTold,
    /// Previous direct slot that must be unheld by all readers before `told` fires.
    guarded: Option<(u32, i32)>,
    gpu_done: bool,
    completed: bool,
    armed_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TimedOutFence {
    pub(super) seq: u64,
    pub(super) slot: Option<u32>,
    pub(super) timeout_ms: u64,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct PollOutcome {
    pub(super) answered_ok: u64,
    pub(super) fence_timeouts: u64,
    pub(super) next_deadline: Option<Instant>,
}

/// Strict-FIFO acknowledgement queue pairing producer GPU completion with reader-release fences.
#[derive(Default)]
pub(super) struct DirectFenceQueue {
    active: Option<ActiveDirect>,
    stalled: Option<(u32, i32)>,
    pending: VecDeque<PendingFence>,
    pause: CopyPause,
    readers: u32,
}

impl DirectFenceQueue {
    /// Returns true while a previously timed-out direct slot is still pinned by a slow/occluded
    /// reader; clears automatically as soon as that slot is released.
    pub(super) fn is_stalled(&mut self, slot_in_use: impl Fn(u32, i32) -> bool) -> bool {
        if let Some((g, slot)) = self.stalled
            && !slot_in_use(g, slot)
        {
            self.stalled = None;
        }
        self.stalled.is_some()
    }

    /// Whether frames are to be copied for now, because a reader held the guest back.
    pub(super) fn copies_for_now(&self, now: Instant) -> bool {
        self.pause.is_on(now)
    }

    /// How many readers there are now. The reader that held the guest back may have left.
    pub(super) fn on_readers(&mut self, readers: u32) {
        if self.readers != readers {
            self.readers = readers;
            self.pause = CopyPause::default();
        }
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn has_active_direct(&self) -> bool {
        self.active.is_some()
    }

    /// True if a frame must route its `told` callback through this fence queue (either to guard
    /// the previously presented direct slot or to preserve strict FIFO ordering behind an earlier
    /// fenced flip).
    pub(super) fn needs_fence(&self) -> bool {
        self.active.is_some() || !self.pending.is_empty()
    }

    /// Records a committed frame (`next_direct` is `Some` for zero-copy, `None` for blit fallback)
    /// and arms a fence guarding the previously presented direct slot.
    pub(super) fn on_committed(
        &mut self,
        next_direct: Option<ActiveDirect>,
        seq_told: Option<(u64, ShowTold)>,
        gpu_done: bool,
        now: Instant,
    ) {
        if next_direct.is_some() {
            self.pause.tried.get_or_insert(now);
        }
        let prev = std::mem::replace(&mut self.active, next_direct);
        if let Some((seq, told)) = seq_told {
            self.pending.push_back(PendingFence {
                seq,
                told,
                guarded: prev.map(|p| (p.generation, p.slot)),
                gpu_done,
                completed: true,
                armed_at: now,
            });
        }
    }

    /// Marks the producer GPU wait for `seq` completed so its fence can release once readers finish.
    /// Resets `armed_at` to `now` so `READER_FENCE_TIMEOUT` measures only reader release latency
    /// after the producer GPU work finishes, never penalizing slow GPU frames as reader stalls.
    pub(super) fn on_gpu_done(&mut self, seq: u64, completed: bool, now: Instant) {
        if let Some(fence) = self.pending.iter_mut().find(|f| f.seq == seq) {
            fence.gpu_done = true;
            fence.completed = completed;
            fence.armed_at = now;
        }
    }

    /// Clears active/stalled state after a slot table resize (new generation invalidates old holds).
    pub(super) fn on_resize(&mut self) {
        self.active = None;
        self.stalled = None;
    }

    /// Releases every ready fence from the front in strict FIFO order.
    pub(super) fn poll(
        &mut self,
        now: Instant,
        slot_in_use: impl Fn(u32, i32) -> bool,
        mut on_timeout: impl FnMut(TimedOutFence),
    ) -> PollOutcome {
        let mut out = PollOutcome::default();
        let _ = self.is_stalled(&slot_in_use);

        while let Some(front) = self.pending.front() {
            if !front.gpu_done {
                break;
            }
            let still_held = front.guarded.is_some_and(|(g, slot)| slot_in_use(g, slot));
            if !still_held {
                let fence = self.pending.pop_front().expect("checked front");
                if fence.completed {
                    out.answered_ok += 1;
                }
                (fence.told)(fence.seq, fence.completed);
                continue;
            }
            // Only a slot that is still held here counts. If this thread comes late to one that
            // was given back, no reader held the guest.
            let limit = front.armed_at + READER_HOLD_LIMIT;
            if now < limit {
                out.next_deadline = Some(limit);
                break;
            }
            self.pause.held_back(now);
            let deadline = front.armed_at + READER_FENCE_TIMEOUT;
            if now >= deadline {
                let fence = self.pending.pop_front().expect("checked front");
                self.stalled = fence.guarded;
                out.fence_timeouts += 1;
                on_timeout(TimedOutFence {
                    seq: fence.seq,
                    slot: fence.guarded.and_then(|(_, s)| u32::try_from(s).ok()),
                    timeout_ms: READER_FENCE_TIMEOUT.as_millis() as u64,
                });
                if fence.completed {
                    out.answered_ok += 1;
                }
                (fence.told)(fence.seq, fence.completed);
                continue;
            }
            out.next_deadline = Some(deadline);
            break;
        }
        out
    }

    /// Drains all remaining pending fences during shutdown so Kosmodrom never hangs on teardown.
    pub(super) fn drain_shutdown(&mut self) {
        self.active = None;
        self.stalled = None;
        while let Some(fence) = self.pending.pop_front() {
            (fence.told)(fence.seq, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type ShowLog = Arc<Mutex<Vec<(u64, bool)>>>;

    fn recorder() -> (ShowLog, ShowTold) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_c = Arc::clone(&log);
        let told: ShowTold = Arc::new(move |seq, ok| log_c.lock().unwrap().push((seq, ok)));
        (log, told)
    }

    #[test]
    fn fence_holds_flip_ack_until_previous_direct_slot_released_by_readers() {
        let mut q = DirectFenceQueue::default();
        let (log, told) = recorder();
        let t0 = Instant::now();

        // Frame 1 publishes direct slot 0; no prior direct slot to guard.
        q.on_committed(
            Some(ActiveDirect { generation: 1, slot: 0, mapping: 10 }),
            Some((1, Arc::clone(&told))),
            true,
            t0,
        );
        let r1 = q.poll(t0, |_, _| true, |_| {});
        assert_eq!(r1.answered_ok, 1);
        assert_eq!(*log.lock().unwrap(), vec![(1, true)]);

        // Frame 2 publishes direct slot 1 while reader still holds slot 0.
        let t1 = t0 + Duration::from_millis(8);
        q.on_committed(
            Some(ActiveDirect { generation: 1, slot: 1, mapping: 20 }),
            Some((2, Arc::clone(&told))),
            true,
            t1,
        );
        let r2 = q.poll(t1, |g, s| (g, s) == (1, 0), |_| {});
        assert_eq!(r2.answered_ok, 0);
        assert_eq!(r2.next_deadline, Some(t1 + READER_HOLD_LIMIT));
        assert_eq!(*log.lock().unwrap(), vec![(1, true)]);

        // Reader sends RELEASE for slot 0 -> flip 2 ack fires immediately!
        let t2 = t1 + Duration::from_millis(3);
        let r3 = q.poll(t2, |_, _| false, |_| {});
        assert_eq!(r3.answered_ok, 1);
        assert_eq!(r3.fence_timeouts, 0);
        assert_eq!(*log.lock().unwrap(), vec![(1, true), (2, true)]);
    }

    #[test]
    fn fence_preserves_fifo_order_and_waits_for_both_gpu_and_reader() {
        let mut q = DirectFenceQueue::default();
        let (log, told) = recorder();
        let t0 = Instant::now();

        q.on_committed(
            Some(ActiveDirect { generation: 2, slot: 0, mapping: 1 }),
            Some((1, Arc::clone(&told))),
            true,
            t0,
        );
        q.poll(t0, |_, _| false, |_| {});

        // Frame 2: GPU not done yet AND reader holds slot 0.
        q.on_committed(
            Some(ActiveDirect { generation: 2, slot: 1, mapping: 2 }),
            Some((2, Arc::clone(&told))),
            false,
            t0,
        );
        // Frame 3: GPU done AND slot 1 already released, but must stay behind Frame 2 (FIFO).
        q.on_committed(None, Some((3, Arc::clone(&told))), true, t0);

        // Reader releases slot 0, but Frame 2 GPU still running -> neither fires yet.
        assert_eq!(q.poll(t0, |_, _| false, |_| {}).answered_ok, 0);
        assert_eq!(*log.lock().unwrap(), vec![(1, true)]);

        // Frame 2 GPU completes -> both Frame 2 and Frame 3 drain in exact FIFO order.
        q.on_gpu_done(2, true, t0);
        let out = q.poll(t0, |_, _| false, |_| {});
        assert_eq!(out.answered_ok, 2);
        assert_eq!(*log.lock().unwrap(), vec![(1, true), (2, true), (3, true)]);
    }

    #[test]
    fn slow_producer_gpu_frame_does_not_trigger_false_reader_fence_timeout() {
        let mut q = DirectFenceQueue::default();
        let (log, told) = recorder();
        let t0 = Instant::now();

        q.on_committed(
            Some(ActiveDirect { generation: 1, slot: 0, mapping: 1 }),
            Some((1, Arc::clone(&told))),
            true,
            t0,
        );
        q.poll(t0, |_, _| false, |_| {});

        // Frame 2 committed at t0 with pending producer GPU wait.
        q.on_committed(
            Some(ActiveDirect { generation: 1, slot: 1, mapping: 2 }),
            Some((2, Arc::clone(&told))),
            false,
            t0,
        );

        // Producer GPU takes longer than READER_FENCE_TIMEOUT (200 ms), then finishes.
        let t_gpu_done = t0 + Duration::from_millis(200);
        q.on_gpu_done(2, true, t_gpu_done);
        let mut timed_out = Vec::new();
        // Right after GPU completion, reader has NOT yet had time to swap and release slot 0 ->
        // must NOT immediately time out or mark stalled!
        let r1 =
            q.poll(t_gpu_done + Duration::from_millis(5), |g, s| (g, s) == (1, 0), |f| timed_out.push(f));
        assert_eq!(r1.answered_ok, 0);
        assert_eq!(r1.fence_timeouts, 0);
        assert!(timed_out.is_empty());
        assert!(!q.is_stalled(|g, s| (g, s) == (1, 0)));
        assert_eq!(r1.next_deadline, Some(t_gpu_done + READER_FENCE_TIMEOUT));

        // Reader releases slot 0 cleanly 10 ms after GPU completion -> zero timeouts.
        let r2 = q.poll(t_gpu_done + Duration::from_millis(10), |_, _| false, |f| timed_out.push(f));
        assert_eq!(r2.answered_ok, 1);
        assert_eq!(r2.fence_timeouts, 0);
        assert_eq!(*log.lock().unwrap(), vec![(1, true), (2, true)]);
    }

    #[test]
    fn stalled_reader_times_out_backs_off_and_resumes_on_release() {
        let mut q = DirectFenceQueue::default();
        let (log, told) = recorder();
        let t0 = Instant::now();

        q.on_committed(
            Some(ActiveDirect { generation: 1, slot: 0, mapping: 1 }),
            Some((1, Arc::clone(&told))),
            true,
            t0,
        );
        q.poll(t0, |_, _| false, |_| {});

        q.on_committed(
            Some(ActiveDirect { generation: 1, slot: 1, mapping: 2 }),
            Some((2, Arc::clone(&told))),
            true,
            t0,
        );
        // Still held before timeout: stays gated, not stalled.
        let mut timed_out = Vec::new();
        assert_eq!(
            q.poll(t0 + Duration::from_millis(100), |g, s| (g, s) == (1, 0), |f| timed_out.push(f))
                .answered_ok,
            0
        );
        assert!(timed_out.is_empty());
        assert!(!q.is_stalled(|g, s| (g, s) == (1, 0)));

        // At timeout: releases guest flip, counts timeout, engages backoff while slot 0 pinned.
        let out = q.poll(t0 + READER_FENCE_TIMEOUT, |g, s| (g, s) == (1, 0), |f| timed_out.push(f));
        assert_eq!(out.answered_ok, 1);
        assert_eq!(out.fence_timeouts, 1);
        assert_eq!(
            timed_out,
            vec![TimedOutFence {
                seq: 2,
                slot: Some(0),
                timeout_ms: READER_FENCE_TIMEOUT.as_millis() as u64
            }]
        );
        assert!(q.is_stalled(|g, s| (g, s) == (1, 0)));
        assert_eq!(*log.lock().unwrap(), vec![(1, true), (2, true)]);

        // Reader unminimizes and releases slot 0 -> backoff clears automatically.
        assert!(!q.is_stalled(|_, _| false));
    }

    /// Shows frame `seq` directly at `at` and lets a reader give the frame before back `wait` later.
    fn direct_frame(q: &mut DirectFenceQueue, told: &ShowTold, seq: u64, at: Instant, wait: Duration) {
        let slot = i32::from(seq.is_multiple_of(2));
        let active = ActiveDirect { generation: 1, slot, mapping: 1 + slot as u32 };
        q.on_committed(Some(active), Some((seq, Arc::clone(told))), true, at);
        // The export thread looks again when it is told to.
        let mut now = at;
        while now < at + wait {
            let Some(next) = q.poll(now, |_, s| s != slot, |_| {}).next_deadline else { break };
            now = next;
        }
        q.poll(at + wait, |_, _| false, |_| {});
    }

    #[test]
    fn a_reader_as_fast_as_the_guest_keeps_zero_copy() {
        let mut q = DirectFenceQueue::default();
        let (log, told) = recorder();
        let t0 = Instant::now();
        for seq in 0..240 {
            let at = t0 + Duration::from_micros(4167) * seq as u32;
            direct_frame(&mut q, &told, seq, at, Duration::from_micros(4100));
            assert!(!q.copies_for_now(at + Duration::from_micros(4100)));
        }
        assert_eq!(log.lock().unwrap().len(), 240);
    }

    #[test]
    fn a_reader_that_holds_the_guest_back_gets_copies_for_a_while() {
        let mut q = DirectFenceQueue::default();
        let (_, told) = recorder();
        let wait = Duration::from_millis(16);
        let mut at = Instant::now();
        direct_frame(&mut q, &told, 0, at, Duration::ZERO);

        // Each try that ends in a long wait makes the pause after it twice as long, to the most.
        // The guest shows nothing for a while before each try: that is no success of zero-copy.
        for seconds in [1, 2, 4, 8, 16, 32, 32] {
            direct_frame(&mut q, &told, 1, at, wait);
            let end = at + READER_HOLD_LIMIT + Duration::from_secs(seconds);
            assert!(q.copies_for_now(end - Duration::from_millis(1)), "{seconds} s");
            assert!(!q.copies_for_now(end), "{seconds} s");
            // The copy that follows guards the direct frame too. Its wait adds nothing.
            q.on_committed(None, Some((2, Arc::clone(&told))), true, at + wait);
            q.poll(at + wait * 2, |_, _| true, |_| {});
            q.poll(at + wait * 3, |_, _| false, |_| {});
            assert!(!q.copies_for_now(end), "{seconds} s");
            at = end + Duration::from_secs(3);
            direct_frame(&mut q, &told, 0, at, Duration::ZERO);
        }

        // Zero-copy went well for longer than the first pause: the next one is short again.
        at += Duration::from_secs(5);
        direct_frame(&mut q, &told, 1, at, wait);
        assert!(q.copies_for_now(at + wait));
        assert!(!q.copies_for_now(at + READER_HOLD_LIMIT + FIRST_COPY_PAUSE));
    }

    #[test]
    fn a_pause_ends_when_a_reader_comes_or_goes() {
        let mut q = DirectFenceQueue::default();
        let (_, told) = recorder();
        let t0 = Instant::now();
        q.on_readers(1);
        direct_frame(&mut q, &told, 0, t0, Duration::ZERO);
        direct_frame(&mut q, &told, 1, t0, Duration::from_millis(16));
        q.on_readers(1);
        assert!(q.copies_for_now(t0 + Duration::from_millis(20)));
        q.on_readers(0);
        assert!(!q.copies_for_now(t0 + Duration::from_millis(20)));
    }

    #[test]
    fn a_late_look_at_a_slot_given_back_is_no_wait_for_a_reader() {
        let mut q = DirectFenceQueue::default();
        let (log, told) = recorder();
        let t0 = Instant::now();
        direct_frame(&mut q, &told, 0, t0, Duration::ZERO);
        let active = ActiveDirect { generation: 1, slot: 0, mapping: 1 };
        q.on_committed(Some(active), Some((1, Arc::clone(&told))), true, t0);
        // Held at the first look, given back soon after, and the thread comes back late.
        q.poll(t0, |_, _| true, |_| {});
        let late = t0 + Duration::from_millis(30);
        q.poll(late, |_, _| false, |_| {});
        assert_eq!(log.lock().unwrap().len(), 2);
        assert!(!q.copies_for_now(late));
    }
}
