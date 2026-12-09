//! Ranges in the zero state: reads give zero, writes are dropped, and the card doesn't fault.
//!
//! Windows puts a range in that state with a map that names no allocation, or with an unmap that
//! says so. Direct3D 12 does it for a tiled (reserved) resource, whose tiles with no memory bound
//! must read zero. Memory mapped over such a range lies on top of it, and when that memory is
//! unmapped again the range under it goes back to zero, not to nothing.
//!
//! `zero_ranges` keeps, for each space, where the guest asked for the zero state, whatever is
//! mapped on top. The backend keeps what it has actually mapped as zero, which is that less the
//! memory on top.

use super::Session;
use guesthouse_backend::{AddressRanges, Backend, GuestMemory, SpaceId};
use guesthouse_messages::address::{PROTECTION_NO_ACCESS, PROTECTION_ZERO, zero_state};

impl<B: Backend, M: GuestMemory> Session<B, M> {
    /// A map with no allocation: the range goes to the zero state, or to nothing, by `protection`.
    /// Anything mapped there goes first. Returns whether the backend could do what was asked.
    pub(super) fn map_no_allocation(
        &mut self,
        address: u64,
        length: u64,
        protection: u64,
        space: SpaceId,
    ) -> bool {
        if !self.backend.has_zero_pages() {
            log::debug!(
                "a map with no allocation at {address:#x} for {length:#x}, protection {protection:#x}: \
                 this backend has no zero pages, so nothing is mapped there"
            );
            return true;
        }
        let zero = zero_state(protection);
        log::debug!(
            "a map with no allocation at {address:#x} for {length:#x}, protection {protection:#x}: {}",
            if zero { "zero pages" } else { "no access" }
        );
        if let Err(error) = self.clear_gpu_addresses(address, length, space) {
            log::warn!("clearing {address:#x} for {length:#x} for a map with no allocation: {error}");
            return false;
        }
        if zero { self.start_zero(address, length, space) } else { self.end_zero(address, length, space) }
    }

    /// What an unmap asks the range to become. A protection naming neither state leaves the range as
    /// it was before memory was mapped on it.
    pub(super) fn after_unmap(&mut self, address: u64, length: u64, protection: u64, space: SpaceId) {
        if !self.backend.has_zero_pages() {
            return;
        }
        if protection & PROTECTION_NO_ACCESS != 0 {
            self.end_zero(address, length, space);
        } else if protection & PROTECTION_ZERO != 0 {
            // A free still waiting for the GPU can hold pages here, which the unmap left alone, and
            // zero pages can't go under them. They go first, as for a map.
            if let Err(error) = self.clear_gpu_addresses(address, length, space) {
                log::warn!("clearing {address:#x} for {length:#x} for an unmap to zero: {error}");
                return;
            }
            self.start_zero(address, length, space);
        }
    }

    /// Notes a range as zero and has the backend map it so. Not over the host's own ranges: a guest
    /// may name any address, and zero pages there would take the host's mapping out of the space.
    fn start_zero(&mut self, address: u64, length: u64, space: SpaceId) -> bool {
        let end = address.saturating_add(length);
        if self.gpu_addresses.host_ranges().iter().any(|&(from, to)| address < to && from < end) {
            log::warn!("zero pages at {address:#x} for {length:#x} would lie over the host's own addresses");
            return false;
        }
        self.zero_ranges.entry(space).or_default().insert(address, length);
        match self.backend.map_zero(space, address, length) {
            Ok(()) => true,
            Err(error) => {
                log::warn!("zero pages at {address:#x} for {length:#x}: {error}");
                false
            }
        }
    }

    /// Takes the zero state off a range.
    fn end_zero(&mut self, address: u64, length: u64, space: SpaceId) -> bool {
        let Some(ranges) = self.zero_ranges.get_mut(&space) else { return true };
        let taken = ranges.remove(address, length);
        if ranges.is_empty() {
            self.zero_ranges.remove(&space);
        }
        self.unmap_zero_pieces(&taken, space)
    }

    fn unmap_zero_pieces(&mut self, pieces: &[(u64, u64)], space: SpaceId) -> bool {
        let mut done = true;
        for &(start, end) in pieces {
            if let Err(error) = self.backend.unmap_zero(space, start, end - start) {
                log::warn!("taking zero pages off {start:#x} for {:#x}: {error}", end - start);
                done = false;
            }
        }
        done
    }

    /// Puts the zero state back under memory just unmapped from a range, where the guest had asked
    /// for it.
    pub(crate) fn refill_zero(&mut self, address: u64, length: u64, space: SpaceId) {
        let Some(ranges) = self.zero_ranges.get(&space) else { return };
        for (start, end) in ranges.within(address, length) {
            if let Err(error) = self.backend.map_zero(space, start, end - start) {
                log::warn!("zero pages back at {start:#x} for {:#x}: {error}", end - start);
            }
        }
    }

    /// Takes the zero state off a reservation the guest has given back, once the GPU is done with
    /// it, but not off any part another reservation of the same space holds by now.
    pub(crate) fn end_zero_of_reservation(&mut self, address: u64, length: u64, space: SpaceId) {
        let Some(ranges) = self.zero_ranges.get(&space) else { return };
        let mut going = AddressRanges::default();
        for (start, end) in ranges.within(address, length) {
            going.insert(start, end - start);
        }
        let held = self.reserved_addresses.iter().filter(|range| range.space == space);
        for range in held {
            going.remove(range.address, range.size);
        }
        let pieces: Vec<(u64, u64)> = going.pieces().collect();
        for &(start, end) in &pieces {
            self.end_zero(start, end - start, space);
        }
    }

    /// Forgets a space's zero ranges as it closes: the backend lets them go with the space.
    pub(crate) fn forget_zero(&mut self, space: SpaceId) {
        self.zero_ranges.remove(&space);
    }
}
