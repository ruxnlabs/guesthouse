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

use super::ShowTold;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Minimum distinct registered scanout surfaces before zero-copy direct publish engages.
/// Single-buffered guests stay on the blit pool and can never overwrite an active reader surface.
pub(super) const MIN_DIRECT_SURFACES: u32 = 2;

/// Maximum time a flip acknowledgement waits on a stalled or occluded reader before backing off
/// zero-copy to the fallback blit pool so the guest never hits a flip timeout or TDR.
pub(super) const READER_FENCE_TIMEOUT: Duration = Duration::from_millis(150);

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
        assert_eq!(r2.next_deadline, Some(t1 + READER_FENCE_TIMEOUT));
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
        let r1 = q.poll(t_gpu_done + Duration::from_millis(5), |g, s| (g, s) == (1, 0), |f| {
            timed_out.push(f)
        });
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
}
