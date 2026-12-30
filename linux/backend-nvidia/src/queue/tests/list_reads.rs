//! How a list's commands are read for what the host watches in them.

use super::*;
use std::cell::Cell;

/// The most words a ring entry can name.
const LONGEST_ENTRY: u64 = 0x1F_FFFF;
/// Where a ring entry keeps its length.
const LENGTH_SHIFT: u32 = u32::BITS + ONE_WORD_SHIFT;
const ENTRIES: usize = 6;

/// Finds every entry's commands, and counts the reads still being held when the next one comes.
#[derive(Default)]
struct OneAtATime {
    reads: Cell<usize>,
    handed_on: Cell<usize>,
    most_held: Cell<usize>,
}

impl HostServices for OneAtATime {
    fn take_gpu_addresses(&mut self, _: u64, _: u64) -> Result<u64, guesthouse_backend::BackendError> {
        Ok(0)
    }
    fn read_at_gpu_address(&self, _: SpaceId, _: u64, _: &mut [u8]) -> Option<usize> {
        None
    }
    fn shared_span(&self, _: SpaceId, _: u64) -> Option<guesthouse_backend::SharedSpan> {
        None
    }
    fn guest_span(&self, _: SpaceId, _: u64) -> Option<guesthouse_backend::GuestSpan> {
        None
    }
    fn read_guest_span(&self, _: SpaceId, _: u64, out: &mut [u8]) -> Option<usize> {
        self.reads.set(self.reads.get() + 1);
        self.most_held.set(self.most_held.get().max(self.reads.get() - self.handed_on.get()));
        Some(out.len())
    }
    fn write_guest_span(&mut self, _: SpaceId, _: u64, _: u32) -> bool {
        true
    }
    fn write_u32(&mut self, _: u64, _: u32) -> Result<(), MemoryError> {
        Ok(())
    }
    fn write_u64(&mut self, _: u64, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn read_guest(&self, _: u64, _: &mut [u8]) -> usize {
        0
    }
    fn fence_value(&self, _: u64) -> Result<u64, MemoryError> {
        Ok(0)
    }
}

#[test]
fn the_longest_entries_of_a_list_are_read_and_handed_on_one_at_a_time() {
    let listing = (LONGEST_ENTRY << LENGTH_SHIFT).to_le_bytes().repeat(ENTRIES);
    let host = OneAtATime::default();
    super::super::listing::each_command_buffer(&host, SpaceId(1), &listing, |words| {
        assert_eq!(words.len() as u64, LONGEST_ENTRY);
        host.handed_on.set(host.handed_on.get() + 1);
    });
    assert_eq!((host.reads.get(), host.handed_on.get()), (ENTRIES, ENTRIES));
    assert_eq!(host.most_held.get(), 1, "each entry's commands are let go before the next is read");
}
