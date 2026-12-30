//! CPU locks that leave an allocation in video memory.
//!
//! A first CPU lock usually moves an allocation to guest pages for good, so the card reads it over
//! PCIe from then on (`allocation.rs` `lock_for_cpu`). For an allocation the vendor's driver asked
//! to have in video memory the CPU reaches through the BAR, as it would on a PC
//! (`AllocationShape::cpu_in_video`), the allocation stays in video memory instead. The lock takes
//! a window range as usual, the backend exports the memory as a file, and QEMU lays the file's
//! pages over its own mapping of the window there ([`WINDOW_MAP_EVENT`], sent on the lock's channel
//! ahead of the reply, so the pages are in place before the guest learns the address). The daemon
//! lays the same file over its own view, so its readers of guest data see the same bytes. Such an
//! allocation is answered without `CACHED_FOR_CPU`, so the guest maps it write-combined, as a BAR
//! wants.
//!
//! When it is freed, the daemon puts the window's own pages back in its view at once, and asks QEMU
//! to do the same ([`WINDOW_RESTORE_EVENT`]). The range goes back to be handed out again only once
//! QEMU says it has ([`WINDOW_RESTORED_EVENT`]): the next lock of the range may come on the other
//! channel, which QEMU reads on its own, and its pages must not be undone by a restore QEMU reads
//! late.
//!
//! Only with a QEMU that says it knows these events, by [`OPEN_FLAG_WINDOW_MAPS`] on a channel's
//! open, and only with [`crate::Config::vram_lock`].

use super::{Handled, Session};
use guesthouse_backend::{Backend, GuestMemory, MemoryId};
use guesthouse_messages::Status;
use guesthouse_messages::address::PAGE_SIZE;
use guesthouse_messages::allocation::lock_answer;
use guesthouse_messages::wire::align_up;
use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};

/// QEMU's event: lay the file passed with it over the window at an address. To QEMU.
pub const WINDOW_MAP_EVENT: u16 = 0xf011;
/// QEMU's event: put the window's own pages back over a range. To QEMU.
pub const WINDOW_RESTORE_EVENT: u16 = 0xf012;
/// QEMU's answer to [`WINDOW_RESTORE_EVENT`], with the range's address. From QEMU.
pub const WINDOW_RESTORED_EVENT: u16 = 0xf013;
/// The flag on a channel's open event by which QEMU says it knows the three events above.
pub const OPEN_FLAG_WINDOW_MAPS: u16 = 0x100;

/// Something QEMU must do to the window, before the reply at hand goes.
#[derive(Debug)]
pub enum WindowEvent {
    /// Lay `file` over the window at `address`.
    Map { address: u64, length: u64, file: OwnedFd },
    /// Put the window's own pages back over the range.
    Restore { address: u64, length: u64 },
}

impl WindowEvent {
    /// QEMU's event number.
    pub fn event(&self) -> u16 {
        match self {
            Self::Map { .. } => WINDOW_MAP_EVENT,
            Self::Restore { .. } => WINDOW_RESTORE_EVENT,
        }
    }

    /// The frame's payload: the guest physical address and the length, little-endian.
    pub fn payload(&self) -> [u8; 16] {
        let (Self::Map { address, length, .. } | Self::Restore { address, length }) = self;
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&address.to_le_bytes());
        bytes[8..].copy_from_slice(&length.to_le_bytes());
        bytes
    }

    /// The file to pass with the frame.
    pub fn file(&self) -> Option<&OwnedFd> {
        match self {
            Self::Map { file, .. } => Some(file),
            Self::Restore { .. } => None,
        }
    }
}

/// The window ranges video memory holds, and those on their way back.
#[derive(Debug, Default)]
pub(crate) struct WindowLocks {
    /// QEMU said at a channel's open that it knows the events.
    qemu_knows: bool,
    events: Vec<WindowEvent>,
    /// Address to length, for each range laid over with video memory.
    kept: HashMap<u64, u64>,
    /// Ranges QEMU was asked to restore and hasn't said it has.
    returning: HashMap<u64, u64>,
    /// Locks and restores so far, for the log.
    locks: u64,
    restores: u64,
    /// The log has said that no more ranges may hold video memory, which it says once.
    said_full: bool,
}

/// How often the log says how many ranges video memory holds.
const COUNTS_EVERY: u64 = 1000;

impl<B: Backend, M: GuestMemory> Session<B, M> {
    /// A channel opened, and QEMU said it knows the window events. From then on allocations made
    /// for the CPU in video memory stay there when locked.
    pub fn qemu_knows_window_maps(&mut self) {
        if !self.window.qemu_knows && self.config.vram_lock {
            log::info!("QEMU lays video memory into the window: CPU locks can leave it in video memory");
        }
        self.window.qemu_knows = true;
    }

    /// Whether a new allocation the driver asked to have where `cpu_in_video` says stays in video
    /// memory when locked.
    pub(super) fn stays_in_video(&self, cpu_in_video: bool) -> bool {
        cpu_in_video && self.config.vram_lock && self.window.qemu_knows
    }

    /// What QEMU must do to the window before the reply goes.
    pub fn take_window_events(&mut self) -> Vec<WindowEvent> {
        std::mem::take(&mut self.window.events)
    }

    /// How many window ranges video memory holds, and how many are on their way back.
    pub fn window_counts(&self) -> (usize, usize) {
        (self.window.kept.len(), self.window.returning.len())
    }

    /// A range of the window nothing uses any more can be handed out again. Once enough has come
    /// back, the host is given the memory behind every free one, so a guest that locked a great
    /// deal and freed it does not hold the host's memory for as long as it runs.
    pub(super) fn release_window_range(&mut self, address: u64, length: u64) {
        self.guest_ranges.release(address, length);
        for &(address, length) in self.guest_ranges.free_to_give_up() {
            self.memory.give_up(address, length);
        }
    }

    /// QEMU has restored the range at `address`, which can be handed out again.
    pub fn window_restored(&mut self, address: u64) {
        match self.window.returning.remove(&address) {
            Some(length) => self.release_window_range(address, length),
            None => log::warn!("QEMU restored {address:#x}, which wasn't on its way back"),
        }
    }

    /// Takes back a freed allocation's range if video memory held it: the daemon's view gets the
    /// window's pages again now, QEMU's once it reads the restore. False for any other range.
    pub(super) fn give_back_window(&mut self, address: u64) -> bool {
        let Some(length) = self.window.kept.remove(&address) else { return false };
        if let Err(error) = self.memory.restore_window(address, length) {
            // Handing the range out again would show the next allocation the freed one's memory.
            log::warn!("restoring the window at {address:#x} here: {error}; the range stays out");
            return true;
        }
        self.window.events.push(WindowEvent::Restore { address, length });
        self.window.returning.insert(address, length);
        self.window.restores += 1;
        self.log_window_counts();
        true
    }

    fn log_window_counts(&self) {
        if (self.window.locks + self.window.restores).is_multiple_of(COUNTS_EVERY) {
            self.note_window_counts("so far");
        }
    }

    /// Says in the log how many ranges video memory holds, if any lock has left one there.
    pub(super) fn note_window_counts(&self, when: &str) {
        let window = &self.window;
        if window.locks > 0 {
            log::info!(
                "window, {when}: {} locks and {} restores; {} ranges held by video memory, {} on their way back",
                window.locks,
                window.restores,
                window.kept.len(),
                window.returning.len()
            );
        }
    }

    pub(super) fn lock_in_vram(
        &mut self,
        handle: u32,
        memory: MemoryId,
        size: u64,
        out: &mut Vec<u8>,
    ) -> Handled {
        // One on its way back still is a mapping of QEMU's.
        if self.window.kept.len() + self.window.returning.len() >= self.config.window_locks {
            if !std::mem::replace(&mut self.window.said_full, true) {
                log::warn!(
                    "refused a CPU lock in video memory, as {} are there already, the most this system's \
                     limit on memory mappings (vm.max_map_count) leaves room for",
                    self.config.window_locks
                );
            }
            lock_answer(Status::NO_MEMORY, 0, out);
            return Ok(());
        }
        let length = align_up(size, PAGE_SIZE);
        let (fresh, limit) = (self.placed_io_space()?.after_fences(), self.memory.window()?.end);
        let Some((address, _)) = self.guest_ranges.take(length, fresh, limit) else {
            lock_answer(Status::NO_MEMORY, 0, out);
            return Ok(());
        };
        let file = self
            .backend
            .export_memory(memory, size)
            .inspect_err(|_| self.guest_ranges.release(address, length))?;
        if let Err(error) = self.memory.overlay_window(address, length, file.as_fd()) {
            log::warn!(
                "CPU lock of {handle:#x} in video memory: laying it over the daemon's window: {error}"
            );
            self.guest_ranges.release(address, length);
            lock_answer(Status::NO_MEMORY, 0, out);
            return Ok(());
        }
        self.window.kept.insert(address, length);
        self.window.events.push(WindowEvent::Map { address, length, file });
        self.window.locks += 1;
        self.log_window_counts();
        let allocation = self.allocations.get_mut(&handle).expect("the caller found it");
        allocation.guest_address = Some(address);
        log::debug!("CPU lock of {handle:#x} in video memory: {size:#x} bytes at {address:#x}");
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
        let map = WindowEvent::Map { address: 0x100_0000_1000, length: 0x2000, file: file.into() };
        let payload = map.payload();
        assert_eq!(u64::from_le_bytes(payload[..8].try_into().unwrap()), 0x100_0000_1000);
        assert_eq!(u64::from_le_bytes(payload[8..].try_into().unwrap()), 0x2000);
        assert_eq!(map.event(), WINDOW_MAP_EVENT);
        assert!(map.file().is_some());
        let restore = WindowEvent::Restore { address: 0x100_0000_1000, length: 0x2000 };
        assert_eq!(restore.payload(), payload);
        assert_eq!(restore.event(), WINDOW_RESTORE_EVENT);
        assert!(restore.file().is_none());
    }
}
