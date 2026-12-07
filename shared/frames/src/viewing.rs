//! A viewer's rules for the frames that come to it, with no window and no buffers in them: keep
//! only the newest frame, give a passed-over one straight back, and show a frame only if it is
//! really in a slot of the ring it names. They are the Linux host's GTK viewer's rules
//! (`linux/app-gtk/src/viewer/socket_frames.rs`, `catch_up` and `take_messages`; `ring.rs`,
//! `Buffers::slot`), here for every host's viewer to use; the Linux viewer itself still has its own
//! copy, to be swapped for this in a step of its own.

use crate::wire::Handles;
use crate::{Frame, Release, Ring};

/// The newest frame taken in and not yet shown. Each frame left unread holds a slot, so a viewer
/// that stops reading would leave the producer none: an older frame is released as soon as a newer
/// one comes.
#[derive(Debug, Default)]
pub struct Newest {
    frame: Option<Frame>,
}

impl Newest {
    /// A frame has come. Returns the release of the one it replaces, which was never shown.
    pub fn arrived(&mut self, frame: Frame) -> Option<Release> {
        self.frame.replace(frame).map(release)
    }

    /// A new ring has come: a frame held is in a ring that has gone, so it won't be shown. Returns
    /// its release all the same: a guest keeps a buffer alive while the host may still hold it, so
    /// every frame goes back, whatever ring it was in.
    pub fn new_ring(&mut self) -> Option<Release> {
        self.frame.take().map(release)
    }

    /// The frame to show now, if one has come since the last.
    pub fn take(&mut self) -> Option<Frame> {
        self.frame.take()
    }
}

/// The release of a frame's slot.
pub fn release(frame: Frame) -> Release {
    Release { generation: frame.generation, slot: frame.slot }
}

/// What a ring promises, for checking each frame against. Everything in a frame can come from a
/// guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingCheck {
    pub generation: u32,
    pub slots: u32,
    /// The bytes of each slot.
    pub size: u64,
}

impl RingCheck {
    pub fn new(ring: &Ring) -> Self {
        Self { generation: ring.generation, slots: ring.slots, size: ring.size }
    }

    /// The slot a frame is in, if it is really in this ring: its generation, a slot the ring has, and
    /// a picture inside the slot. A frame that isn't is released unshown.
    pub fn slot(&self, frame: &Frame) -> Option<u32> {
        let ours = frame.generation == self.generation && frame.slot < self.slots;
        (ours && frame.descriptor.fits(self.size)).then_some(frame.slot)
    }

    /// Whether the handles that came after the ring are this ring's: its generation, one for each slot.
    pub fn takes(&self, handles: &Handles) -> bool {
        handles.generation == self.generation && handles.handles.len() == self.slots as usize
    }
}

#[cfg(test)]
mod tests;
