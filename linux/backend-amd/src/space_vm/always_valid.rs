//! A space's buffers made always valid on its own open, which no submission lists: see
//! [`crate::AmdBackend::make_always_valid`].

use super::{ALWAYS_VALID_BIT, SpaceVm};
use crate::memory::{self, GemHandle, MapFlags};

impl SpaceVm {
    /// Notes a buffer made always valid on this open, by its handle here.
    pub fn adopt_own(&mut self, handle: GemHandle) {
        self.own_handles.insert(handle);
    }

    /// Every mapping here of the always-valid buffer `key`: address, place, length and
    /// how it was mapped.
    pub fn own_mappings(&self, key: GemHandle) -> Vec<(u64, u64, u64, MapFlags)> {
        let placed = self.books.placed_of(key).into_iter();
        placed
            .filter_map(|(address, offset, length)| {
                self.own_flags.get(&address).map(|&flags| (address, offset, length, flags))
            })
            .collect()
    }

    /// Takes back every mapping of the always-valid buffer `key` and lets it go.
    pub fn close_own(&mut self, key: GemHandle) {
        for address in self.forget(key) {
            log::debug!("unmapped {address:#x} of an always-valid buffer");
        }
        let handle = GemHandle(key.0 & !ALWAYS_VALID_BIT);
        if self.own_handles.remove(&handle) {
            memory::close(&self.file, handle);
        }
    }
}
