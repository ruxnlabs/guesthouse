// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Zero-copy helper-owned `IOSurface` scanout direct publish path for [`Export`].

use super::counts::note_zero_copy;
use super::fence::{ActiveDirect, MIN_DIRECT_SURFACES};
use super::plan::Outcome;
use super::publisher::{DirectCheck, Publisher};
use super::{Export, Shown};
use crate::display::Showing;
use crate::own;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

impl Export {
    /// Attempts zero-copy direct IOSurface publish when the shown surface is backed by a
    /// compatible, uncontended helper-owned IOSurface, at least two distinct scanout surfaces
    /// are registered (so single-buffered guests never tear), and no reader is stalled.
    ///
    /// Returns `Some(Outcome)` if direct publish succeeded or must wait (`Outcome::NoSlot`), or
    /// `None` to fall back to the GPU-blit slot pool.
    pub(super) fn try_direct(&mut self, gpu_sync_want: bool, show_seq: u64) -> Option<Outcome> {
        let direct_stalled = self.fences.is_stalled(|g, s| self.publisher.slot_in_use_gen(g, s));
        if !self.zero_copy_enabled || direct_stalled {
            return None;
        }
        let (Some(surface), Some(iosurface)) = (self.surface, self.iosurface.as_ref()) else {
            return None;
        };
        let format = self.surface_format;
        let direct_slot = match self.publisher.check_direct(
            iosurface,
            surface.width,
            surface.height,
            format,
            surface.mapping,
        ) {
                DirectCheck::Ready(slot) => Some(slot),
                DirectCheck::NeedsRegister => {
                    if self.in_flight.load(Ordering::Acquire) > 0 {
                        return Some(Outcome::NoSlot);
                    }
                    self.publisher.register_direct(iosurface, surface.mapping)
                }
                DirectCheck::Incompatible => None,
            };
        let multi_buffered = self.publisher.direct_count() >= MIN_DIRECT_SURFACES;
        if multi_buffered
            && let Some(index) = direct_slot
            && let Some(generation) = self.publisher.acquire_direct(index)
        {
            let next_active = ActiveDirect { generation, slot: index, mapping: surface.mapping };
            let wait_ready = self.wait.as_ref().is_none_or(|(ev, val)| ev.is_signaled(*val));
            // Fast path: producer already finished on GPU (or had no wait fence) and nothing
            // is in flight on the export queue -> publish directly on CPU with signal_value=0,
            // zero Metal command buffers, zero GPU blits, and zero completion wakeups.
            if wait_ready && self.in_flight.load(Ordering::Acquire) == 0 {
                self.wait = None;
                self.gpu_sync = false;
                if self.idle_export {
                    self.clear_copy();
                }
                self.publisher.publish_slot(index, generation);
                note_zero_copy(&self.counts, &self.copied, index, surface);
                self.lens.present_now(show_seq, index, surface, true, None);
                self.fences.on_committed(Some(next_active), self.untold.take(), true, Instant::now());
                self.poll_fences();
                return Some(Outcome::Published);
            }
            let event = if gpu_sync_want { self.publisher.next_gpu_event() } else { None };
            if event.is_some() != self.gpu_sync && self.in_flight.load(Ordering::Acquire) != 0 {
                self.publisher.cancel_slot(index, generation);
                return Some(Outcome::NoSlot);
            }
            self.gpu_sync = event.is_some();
            if self.idle_export {
                self.clear_copy();
            }
            if wait_ready {
                self.wait = None;
            }
            if self.own.is_none() {
                self.own = own::Queue::new();
            }
            if let Some(ref queue) = self.own {
                let in_flight = Arc::clone(&self.in_flight);
                in_flight.fetch_add(1, Ordering::AcqRel);
                let copied = Arc::clone(&self.copied);
                let wait_gated = self.wait.is_some();
                let wait_value = self.wait.as_ref().map(|(_, val)| *val);
                let fence_seq = wait_gated.then(|| self.untold.as_ref().map(|(seq, _)| *seq)).flatten();
                let wait = self.wait.as_ref().map(|(ev, val)| (ev, *val));
                let drawn = if let Some((event, signal_value)) = event {
                    let host_time = Publisher::now();
                    let seq_cell = Arc::new(AtomicU64::new(0));
                    let ready_publisher = Arc::clone(&self.publisher);
                    let ready_seq = Arc::clone(&seq_cell);
                    let ready = move || {
                        let seq = ready_publisher.publish_gpu(index, generation, host_time, signal_value);
                        ready_seq.store(seq, Ordering::Release);
                    };
                    let done_publisher = Arc::clone(&self.publisher);
                    let done_counts = Arc::clone(&self.counts);
                    let done_wake = self.wake.clone();
                    let done_seq = Arc::clone(&seq_cell);
                    let done_lens = self.lens.clone();
                    let done = move |completed: bool, gpu_ns: u64, err: i32| {
                        let seq = done_seq.load(Ordering::Acquire);
                        done_publisher.complete_gpu(index, generation, host_time, seq, completed);
                        if !completed {
                            done_counts.failed.fetch_add(1, Ordering::Relaxed);
                            done_lens.record_metal_failure(wait_value, Some(index), err);
                        } else {
                            note_zero_copy(&done_counts, &copied, index, surface);
                            done_lens.present_now(
                                show_seq,
                                index,
                                surface,
                                true,
                                (gpu_ns > 0).then_some(gpu_ns),
                            );
                        }
                        in_flight.fetch_sub(1, Ordering::Release);
                        let msg = match fence_seq {
                            Some(show_seq) => Shown::GpuDone { seq: show_seq, completed },
                            None => Shown::Completed,
                        };
                        let _ = done_wake.send(msg);
                    };
                    // SAFETY: `event` lives on `Publisher` until `drain_in_flight` finishes.
                    unsafe { queue.show_direct(wait, Some((event, signal_value, ready)), done) }
                } else {
                    let publisher = Arc::clone(&self.publisher);
                    let counts = Arc::clone(&self.counts);
                    let wake = self.wake.clone();
                    let lens = self.lens.clone();
                    let done = move |completed: bool, gpu_ns: u64, err: i32| {
                        if completed {
                            publisher.publish_slot(index, generation);
                            note_zero_copy(&counts, &copied, index, surface);
                            lens.present_now(
                                show_seq,
                                index,
                                surface,
                                true,
                                (gpu_ns > 0).then_some(gpu_ns),
                            );
                        } else {
                            publisher.cancel_slot(index, generation);
                            counts.failed.fetch_add(1, Ordering::Relaxed);
                            lens.record_metal_failure(wait_value, Some(index), err);
                        }
                        in_flight.fetch_sub(1, Ordering::Release);
                        let msg = match fence_seq {
                            Some(show_seq) => Shown::GpuDone { seq: show_seq, completed },
                            None => Shown::Completed,
                        };
                        let _ = wake.send(msg);
                    };
                    // SAFETY: no export shared event; wait event stays live through CB commit.
                    unsafe { queue.show_direct(wait, None::<(*mut c_void, u64, fn())>, done) }
                };
                if drawn == Showing::Committed {
                    self.wait = None;
                    self.fences.on_committed(
                        Some(next_active),
                        self.untold.take(),
                        !wait_gated,
                        Instant::now(),
                    );
                    self.poll_fences();
                    return Some(Outcome::Published);
                }
                if drawn == Showing::Failed {
                    self.lens.record_fault(None, false, "metal_command_buffer_failed", None);
                }
                self.in_flight.fetch_sub(1, Ordering::Release);
            }
            self.publisher.cancel_slot(index, generation);
        }
        // Direct slot contended, single-buffered warm-up, or incompatible: fall back to blit.
        if multi_buffered {
            self.counts.zero_copy_fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        None
    }
}
