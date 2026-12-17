//! A pause of the whole VM: QEMU stops its processors and lets them go on later, maybe hours later,
//! and QEMU and the daemon stay alive all the while.
//!
//! Every limit on how long the guest's work may take runs on the host's clock, and a paused guest
//! sends nothing. So while the VM is paused no deadline runs out: no queue is failed, nothing counts
//! toward the fault rate, and no gate opens before its fence. [`Session::poll`] still runs, and still
//! sees fences move, as work already on the card finishes in milliseconds and what waited for it goes
//! on. When the VM goes on, each deadline moves later by the time it was paused, so what had three
//! seconds left still has three. What the host driver says faulted is still counted while paused: it
//! did fault, and the fault rate is what keeps a guest from stalling the card for others.
//!
//! What is left on the host clock, and why: a doorbell the backend holds until a time (its time to
//! give way, which is the card's), the rest a freed address range gets before it is used again (the
//! card's work went on), the still screen a viewer catches up to (so a paused VM can still be seen),
//! and the times kept only for the log.

use super::Session;
use guesthouse_backend::{Backend, GuestMemory};
use std::time::Instant;

impl<B: Backend, M: GuestMemory> Session<B, M> {
    /// The VM has been paused at `now`. Pausing a paused VM changes nothing.
    pub fn pause(&mut self, now: Instant) {
        if self.paused_at.is_some() {
            return;
        }
        self.paused_at = Some(now);
        log::info!("the VM is paused, so none of its deadlines run until it goes on");
        self.release_video_memory_while_paused();
    }

    /// The VM goes on at `now`. Every deadline moves later by the time it was paused. Going on with a
    /// VM that wasn't paused changes nothing.
    pub fn resume(&mut self, now: Instant) {
        let Some(from) = self.paused_at.take() else { return };
        let gap = now.saturating_duration_since(from);
        self.pending.iter_mut().for_each(|item| item.shift(gap));
        self.gates.values_mut().flatten().for_each(|step| step.shift(gap));
        self.shift_copy_deadlines(gap);
        self.frames.shift_deadlines(gap);
        self.faults.skip(from, now);
        log::info!("the VM goes on after {:.1} seconds paused", gap.as_secs_f64());
    }

    pub fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    /// The time a new deadline counts from: now, or while paused the moment the pause began, so that
    /// moving it on by the pause when the VM goes on leaves it all its time.
    pub(crate) fn clock_now(&self) -> Instant {
        self.paused_at.unwrap_or_else(Instant::now)
    }

    /// Whether every queue with work on the card has reached its last fence. Work held behind a gate
    /// hasn't, nor has a queue whose work never ends until the guest ends it, which is left out.
    pub fn queues_settled(&self) -> bool {
        self.queues.values().all(|queue| {
            queue.failed
                || queue.stays
                || queue.last_fence.is_none_or(|value| self.fence_value(queue.fence) >= value)
        })
    }

    /// Where the guest's video memory would be let go while the VM is paused: nothing is yet. When it
    /// is, it must wait for [`Session::queues_settled`], and be put back in [`Session::resume`] before
    /// any deadline starts again.
    fn release_video_memory_while_paused(&mut self) {}
}
