//! How much of a session's state the guest, and one process in it, may hold. Each limit is far past
//! what a guest uses, and what goes past it is refused like any other request the host can't meet.

use super::{Handled, Session};
use crate::fences::{FENCE_AREA, FENCE_PAGE};
use crate::pending::QueueAction;
use crate::waiting_room::{MOST_BYTES, MOST_PLACES};
use guesthouse_backend::{Backend, GuestMemory, SpaceId};
use guesthouse_messages::Status;
use guesthouse_messages::wire::put_u32;

/// Processes the guest has made and not ended.
pub(crate) const MOST_PROCESSES: usize = 4096;
/// Address spaces, one for each process number messages name.
pub(crate) const MOST_SPACES: usize = 4096;
/// Contexts, across all processes.
pub(crate) const MOST_CONTEXTS: usize = 16384;
/// Allocations, and the resources they are in. Each has records here for as long as the guest keeps
/// it, whatever its size, and nothing bounds how small it is. A heavy game has tens of thousands.
pub(crate) const MOST_ALLOCATIONS: usize = 1 << 18;
pub(crate) const MOST_RESOURCES: usize = 1 << 18;
/// Devices, and handles that share an object with another process. A process has a few devices, and
/// shares some of its resources and fences.
pub(crate) const MOST_DEVICES: usize = 1 << 18;
pub(crate) const MOST_SHARED_OBJECTS: usize = 1 << 18;
/// Entries of the small tables keyed by numbers the guest picks: devices' present limits, budget
/// reservations, and the kinds of surface range a process described.
pub(crate) const MOST_KEYED: usize = 4096;
/// Ranges of GPU addresses reserved, across all processes.
pub(crate) const MOST_RESERVED_RANGES: usize = 16384;
/// Commands the host doesn't know that are each said once in the log.
pub(crate) const MOST_UNKNOWN_COMMANDS_SAID: usize = 64;
/// The fence pages one process may hold, for its monitored fences and queues together: half of
/// them, so others always have some.
pub(crate) const PROCESS_FENCE_SHARE: usize = (FENCE_AREA / FENCE_PAGE / 2) as usize;

/// The share of the guest's GPU addresses one process may reserve, in quarters: three, so a
/// driver that reserves a great range still gets it, and the other processes always have a quarter.
///
/// AMD's OpenCL driver sets 256 GiB aside for the shared virtual memory of each device it finds. Two of
/// those fit and a third doesn't, as three are just past the share. They would leave the others less
/// than their quarter, and four are more than there is.
const PROCESS_ADDRESS_QUARTERS: u64 = 3;

/// The most the guest has had at once of what is limited here, to hold the limits against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MostHeld {
    allocations: usize,
    resources: usize,
    devices: usize,
    shared_objects: usize,
    waited: usize,
    waited_bytes: usize,
}

impl<B: Backend, M: GuestMemory> Session<B, M> {
    /// Whether the guest may have a resource with `count` more allocations.
    pub(super) fn resource_allowed(&self, count: usize) -> bool {
        let allowed = self.allocations.len().saturating_add(count) <= MOST_ALLOCATIONS
            && self.resources.len() < MOST_RESOURCES;
        if !allowed {
            log::warn!(
                "refused {count} allocations, as this guest has {} in {} resources already",
                self.allocations.len(),
                self.resources.len()
            );
        }
        allowed
    }

    pub(super) fn create_device(&mut self, out: &mut Vec<u8>) -> Handled {
        if self.devices.len() >= MOST_DEVICES {
            log::warn!("refused a device, as this guest has {MOST_DEVICES} already");
            // A handle of zero fails it, as with a context.
            put_u32(out, 0);
            return Ok(());
        }
        let handle = self.take_handle()?;
        self.devices.insert(handle);
        self.note_held();
        put_u32(out, handle);
        Ok(())
    }

    /// Keeps the most the guest has had at once. Called where one of the tables has grown.
    pub(super) fn note_held(&mut self) {
        let most = &mut self.most_held;
        most.allocations = most.allocations.max(self.allocations.len());
        most.resources = most.resources.max(self.resources.len());
        most.devices = most.devices.max(self.devices.len());
        most.shared_objects = most.shared_objects.max(self.shared_objects.len());
    }

    /// Says in the log how near the guest has come to the limits, if nearer than it said before.
    pub fn say_most_held(&mut self) {
        let waited = self.waiting_room.waited();
        let most = MostHeld { waited: waited.most_places, waited_bytes: waited.most_bytes, ..self.most_held };
        if most == std::mem::replace(&mut self.most_said, most) {
            return;
        }
        self.most_held = most;
        log::info!(
            "the most this guest has had at once: {} of {MOST_ALLOCATIONS} allocations, {} of {MOST_RESOURCES} \
             resources, {} of {MOST_DEVICES} devices, {} of {MOST_SHARED_OBJECTS} shared objects, {} of \
             {MOST_PLACES} waits and signals for the gpu, with {} of {MOST_BYTES} bytes",
            most.allocations,
            most.resources,
            most.devices,
            most.shared_objects,
            most.waited,
            most.waited_bytes
        );
    }

    /// Whether a process holds its share of fence pages already.
    pub(crate) fn fence_share_taken(&self, process: u32) -> bool {
        let space = self.spaces.get(&process).copied();
        let queues = self.queues.values().filter(|queue| Some(queue.space) == space).count();
        self.sync_objects.fences_held_by(process) + queues >= PROCESS_FENCE_SHARE
    }

    /// The GPU addresses one process may reserve, from what this backend gives the guest.
    pub(crate) fn process_address_share(&self) -> u64 {
        self.gpu_addresses.guest_reach() / 4 * PROCESS_ADDRESS_QUARTERS
    }

    /// Whether reserving `size` more bytes in a space would pass a process's share of addresses. A range
    /// it has for several adapters counts once.
    pub(crate) fn address_share_passed(&self, space: SpaceId, size: u64) -> bool {
        let held = self.reserved_addresses.iter().filter(|range| range.space == space && !range.again);
        let held = held.map(|range| range.size).fold(0, u64::saturating_add);
        held.saturating_add(size) > self.process_address_share()
    }

    /// What the guest hears of a signal that goes out once these queues are done, or now if they are.
    pub(super) fn signal_after_queues(
        &mut self,
        handles: impl Iterator<Item = u32> + Clone,
        action: QueueAction,
    ) -> Status {
        let Err(action) = self.after_queues(handles.clone(), action) else { return Status::SUCCESS };
        let status = self.refuse_wait(handles);
        if self.ticket.is_none() {
            // Whoever waits for this signal would never hear of the refusal either.
            self.run_queue_action(action);
        }
        status
    }

    /// Refuses a wait or a signal of these queues, as too much is waiting for the GPU already.
    ///
    /// A guest that asked for no answer would go on as if this had been taken. So its queues stop
    /// then: their next submission fails, which is how a program hears that its device is lost, and
    /// nothing waits for them any more.
    pub(super) fn refuse_wait(&mut self, handles: impl Iterator<Item = u32>) -> Status {
        let waited = self.waiting_room.waited();
        log::warn!(
            "refused a wait or a signal, as {} of at most {MOST_PLACES} are waiting for the gpu, with {} of {MOST_BYTES} bytes",
            waited.places,
            waited.bytes
        );
        if self.ticket.is_none() {
            for queue in self.queues_of(handles) {
                self.queues.get_mut(&queue).expect("just listed").failed = true;
            }
        }
        Status::NO_MEMORY
    }
}
