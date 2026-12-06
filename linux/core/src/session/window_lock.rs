//! Lab only, on with `GUESTHOUSE_LAB_VRAM_LOCK=1`: a measurement build, not a product path.
//!
//! A first CPU lock usually moves an allocation to guest pages for good, so the card reads it over
//! PCIe from then on (`allocation.rs` `lock_for_cpu`). Here the allocation stays in video memory:
//! the lock takes a window range as usual, the backend exports the memory as a file, and QEMU lays
//! the file's pages over its own mapping of the window there (event 0xf011, sent on the lock's
//! channel ahead of the reply, so the pages are in place before the guest learns the address). The
//! daemon lays the same file over its own view, so its readers of guest data see the same bytes.
//!
//! Left out on purpose, as a lab run doesn't need them: a range held this way is never handed out
//! again (no unmap event), and allocations are answered without `CACHED_FOR_CPU` so the guest maps
//! them write-combined, which also makes the guest's CPU reads of them slow.

use super::{Handled, Session};
use guesthouse_backend::{Backend, GuestMemory, MemoryId};
use guesthouse_messages::Status;
use guesthouse_messages::address::PAGE_SIZE;
use guesthouse_messages::allocation::lock_answer;
use guesthouse_messages::wire::align_up;
use std::os::fd::{AsFd, OwnedFd};

/// A file QEMU must lay over the window at `address` before the reply goes.
#[derive(Debug)]
pub struct WindowMap {
    pub address: u64,
    pub length: u64,
    pub file: OwnedFd,
}

impl WindowMap {
    /// The frame's payload: the guest physical address and the length, little-endian.
    pub fn payload(&self) -> [u8; 16] {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.address.to_le_bytes());
        bytes[8..].copy_from_slice(&self.length.to_le_bytes());
        bytes
    }
}

/// QEMU's event number for a window map.
pub const WINDOW_MAP_EVENT: u16 = 0xf011;

impl<B: Backend, M: GuestMemory> Session<B, M> {
    pub(super) fn lock_in_vram(
        &mut self,
        handle: u32,
        memory: MemoryId,
        size: u64,
        out: &mut Vec<u8>,
    ) -> Handled {
        let length = align_up(size, PAGE_SIZE);
        let (fresh, limit) = (self.placed_io_space()?.after_fences(), self.memory.window()?.end);
        let Some((address, _)) = self.guest_ranges.take(length, fresh, limit) else {
            lock_answer(Status::NO_MEMORY, 0, out);
            return Ok(());
        };
        let file = self.backend.export_memory(memory, size)?;
        if let Err(error) = self.memory.overlay_window(address, length, file.as_fd()) {
            log::warn!("lab VRAM lock of {handle:#x}: laying it over the daemon's window: {error}");
            self.guest_ranges.release(address, length);
            lock_answer(Status::NO_MEMORY, 0, out);
            return Ok(());
        }
        self.window_kept.insert(address);
        self.window_maps.push(WindowMap { address, length, file });
        let allocation = self.allocations.get_mut(&handle).expect("the caller found it");
        allocation.guest_address = Some(address);
        log::debug!("lab VRAM lock of {handle:#x}: {size:#x} bytes at {address:#x}");
        lock_answer(Status::SUCCESS, address, out);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_payload_is_the_address_then_the_length() {
        let (file, _) = std::os::unix::net::UnixStream::pair().unwrap();
        let map = WindowMap { address: 0x100_0000_1000, length: 0x2000, file: file.into() };
        let payload = map.payload();
        assert_eq!(u64::from_le_bytes(payload[..8].try_into().unwrap()), 0x100_0000_1000);
        assert_eq!(u64::from_le_bytes(payload[8..].try_into().unwrap()), 0x2000);
    }
}
