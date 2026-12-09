//! Zero pages: ranges where reads give zero, writes are dropped and the card doesn't fault.
//!
//! amdgpu has them as partially resident pages (`AMDGPU_VM_PAGE_PRT`), mapped with no buffer. A
//! buffer mapped over them takes their place with `AMDGPU_VA_OP_REPLACE` (see [`SpaceVm::map`]), and
//! they are taken off with `AMDGPU_VA_OP_CLEAR`, only where the space's books say they are, so no
//! buffer's mapping is cleared with them.

use super::{Books, SpaceVm};
use crate::{AmdBackend, memory};
use guesthouse_backend::{AddressRanges, BackendError, SpaceId};
use std::io;

impl AmdBackend {
    /// Puts a range of a space in the zero state, or takes it off.
    pub(crate) fn zero_pages(
        &mut self,
        space: SpaceId,
        address: u64,
        length: u64,
        zero: bool,
    ) -> Result<(), BackendError> {
        let Some(space_now) = self.spaces.get_mut(&space) else {
            // A closed space took its zero pages with it.
            return if zero { Err(BackendError::new("this address space is closed")) } else { Ok(()) };
        };
        let said = if zero { "zero pages" } else { "no zero pages" };
        log::debug!("{said} at {address:#x} for {length:#x} in space {space:?}");
        let done = if zero {
            space_now.vm.map_zero(address, length)
        } else {
            space_now.vm.unmap_zero(address, length)
        };
        done.map_err(|error| BackendError::new(format!("GEM_VA, {said}: {error}")))
    }
}

impl SpaceVm {
    /// Puts a range in the zero state. Refused where a buffer is mapped: the core unmaps those first.
    pub fn map_zero(&mut self, address: u64, length: u64) -> io::Result<()> {
        if let Some((&start, _)) = buffer_in(&self.books, address, length) {
            return Err(io::Error::other(format!("a buffer is mapped at {start:#x}")));
        }
        memory::map_zero(&self.file, address, length)?;
        self.zero.insert(address, length);
        Ok(())
    }

    /// Takes the zero state off what part of a range has it.
    pub fn unmap_zero(&mut self, address: u64, length: u64) -> io::Result<()> {
        for (start, end) in self.zero.within(address, length) {
            memory::clear(&self.file, start, end - start)?;
            self.zero.remove(start, end - start);
        }
        Ok(())
    }
}

/// The first buffer mapping that overlaps a range.
fn buffer_in(books: &Books, address: u64, length: u64) -> Option<(&u64, &super::Placed)> {
    let end = address.saturating_add(length);
    books
        .mappings
        .range(..end)
        .next_back()
        .filter(|(start, placed)| start.saturating_add(placed.length) > address)
}

/// Whether every byte of a range is mapped to a buffer or lies in zero pages.
pub(super) fn covers(books: &Books, zero: &AddressRanges, address: u64, bytes: u64) -> bool {
    let Some(end) = address.checked_add(bytes) else {
        return false;
    };
    let mut reached = address;
    while reached < end {
        match books.mapped_to(reached).or_else(|| zero.end_at(reached)) {
            Some(to) => reached = to,
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GemHandle;

    #[test]
    fn a_copy_may_reach_through_zero_pages_but_not_past_them() {
        let mut books = Books::default();
        books.add(GemHandle(7), GemHandle(3), 0x4_d3ff_0000, 0, 0x2_0000);
        let mut zero = AddressRanges::default();
        zero.insert(0x4_d3fe_0000, 0x1_0000);
        zero.insert(0x4_d401_0000, 0x1_0000);
        assert!(covers(&books, &zero, 0x4_d3fe_0000, 0x4_0000), "zero, buffer, zero");
        assert!(!covers(&books, &zero, 0x4_d3fe_0000, 0x4_1000), "one page past the last zero page");
        assert!(!books.covers(0x4_d401_8000, 0x100), "a buffer alone doesn't hold the hole");
        assert!(covers(&books, &zero, 0x4_d401_8000, 0x100), "the page Marathon's copy faulted on");
    }

    #[test]
    fn only_a_buffer_mapped_in_the_range_stands_in_the_way() {
        let mut books = Books::default();
        books.add(GemHandle(7), GemHandle(3), 0x2_0000, 0, 0x1_0000);
        assert!(buffer_in(&books, 0x1_0000, 0x1_0000).is_none());
        assert!(buffer_in(&books, 0x3_0000, 0x1_0000).is_none());
        assert!(buffer_in(&books, 0x1_0000, 0x1_1000).is_some());
        assert!(buffer_in(&books, 0x2_f000, 0x1_0000).is_some());
    }
}
