//! Tracks allocations recently opened on each `(process, device)` until the guest kernel maps
//! them without a paging queue, where Windows may send a guest-local handle at `0x38` instead of
//! the host handle.

use std::collections::VecDeque;

const MAX_OPENED_PER_DEVICE: usize = 16;

#[derive(Debug, Default)]
pub(crate) struct OpenedSurface {
    /// Recently opened allocation handles for this `(process, device)`, oldest first.
    opened: VecDeque<u32>,
    /// Set when the latest `OpenResource` returned a single allocation, as a fallback if a kernel
    /// map arrives without a preceding `MakeResident`.
    single_opened: Option<u32>,
    /// Set when a kernel `MakeResident(device, paging_queue=0, count=1, handle)` names a handle
    /// in `opened`; not clobbered by interleaved `OpenResource` calls.
    resident: Option<u32>,
}

impl OpenedSurface {
    pub(crate) fn note_opened(&mut self, handles: &[u32]) {
        for &handle in handles {
            self.opened.retain(|&existing| existing != handle);
            if self.opened.len() >= MAX_OPENED_PER_DEVICE {
                self.opened.pop_front();
            }
            self.opened.push_back(handle);
        }
        self.single_opened = match handles {
            [only] => Some(*only),
            _ => None,
        };
    }

    pub(crate) fn clear_single_opened(&mut self) {
        self.single_opened = None;
    }

    pub(crate) fn note_resident(&mut self, handle: u32) {
        if self.opened.contains(&handle) {
            self.resident = Some(handle);
        }
    }

    pub(crate) fn take_for_kernel_map(&mut self) -> Option<u32> {
        let handle = self.resident.take().or_else(|| self.single_opened.take())?;
        self.opened.retain(|&existing| existing != handle);
        if self.single_opened == Some(handle) {
            self.single_opened = None;
        }
        Some(handle)
    }

    pub(crate) fn forget(&mut self, handle: u32) {
        self.opened.retain(|&existing| existing != handle);
        if self.resident == Some(handle) {
            self.resident = None;
        }
        if self.single_opened == Some(handle) {
            self.single_opened = None;
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.opened.is_empty() && self.resident.is_none() && self.single_opened.is_none()
    }
}
