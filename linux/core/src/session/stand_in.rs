//! Standing in for the GPU at a queue's fence, for work that was lost: refused, or never run.
//!
//! The guest waits for the value that work would have written, so the host writes it. The guest takes
//! a fence for something that only goes up. The queue may still have earlier work, on the card or held
//! behind its gate, and that writes its own, lower values when it ends. So the host's value waits for
//! the work that came before, up to a deadline, and never for work that comes later.
//!
//! A submission that is only empty isn't lost, and doesn't come here: its value is written at once.

use super::Session;
use crate::pending::{GATE_TIMEOUT, GateStep, Pending};
use guesthouse_backend::{Backend, GuestMemory};
use std::time::Duration;

impl<B: Backend, M: GuestMemory> Session<B, M> {
    /// Sets a fence that's already in use, unless it is as far already.
    pub(super) fn raise_fence(&mut self, fence: u64, value: u64) {
        if value > self.fence_value(fence) {
            self.store_fence(fence, value);
        }
    }

    /// The GPU won't write this value to the queue's fence, as the work for it is lost.
    pub(super) fn stand_in(&mut self, queue: u32, value: u64) {
        let Some(record) = self.queues.get(&queue) else { return };
        let (fence, reached) = (record.fence, self.fence_value(record.fence));
        // Later work has a higher value. If that is what the card has, it writes past this one.
        let before = |&other: &u64| reached < other && other <= value;
        let held = self.gates.get(&queue).into_iter().flatten().filter_map(|step| match step {
            GateStep::Ring { value, .. } => Some(*value),
            _ => None,
        });
        let held = held.filter(before).max();
        let running = record.rung.filter(|_| !record.stays).map(|rung| rung.value).filter(before);
        let Some(after) = held.max(running) else { return self.raise_fence(fence, value) };
        // A failed queue can be sent any number of submissions, which all wait for the same.
        let same = self.pending.iter_mut().rev().find_map(|item| match item {
            Pending::StandIn { queue: other, after: its, value, .. } if (*other, *its) == (queue, after) => {
                Some(value)
            }
            _ => None,
        });
        if let Some(waiting) = same {
            *waiting = value.max(*waiting);
            return;
        }
        // What runs is given up on after the one, and a wait before it after the other.
        let gate = if held.is_some() { GATE_TIMEOUT } else { Duration::ZERO };
        let deadline = self.clock_now() + gate + self.queue_timeout();
        self.pending.push(Pending::StandIn { queue, after, value, deadline });
    }

    /// Raises the fence if it's time, or if the queue has gone lets it be. True once that is so.
    pub(super) fn finish_stand_in(&mut self, queue: u32, after: u64, value: u64, late: bool) -> bool {
        let Some(fence) = self.queues.get(&queue).map(|record| record.fence) else { return true };
        let due = late || self.fence_value(fence) >= after;
        if due {
            self.raise_fence(fence, value);
        }
        due
    }
}
