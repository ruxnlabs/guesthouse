// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A viewer as the sink knows it: what it said, what it was told, and what it has.

use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::os::windows::io::AsRawHandle;
use std::sync::Arc;

use guesthouse_frames_core::wire::{Handles, Packet, Reassembly};
use guesthouse_frames_core::{Format, Hello, Message, Release, Ring};

use super::super::RamFbConfig;
use super::gpu_screen::{GPU_GEN_BIT, GpuRing, GpuScreen};
use super::pointer::Told;
use super::{RING_SLOTS, Shape};
use crate::os::{ClientProcess, PipeEnd, RawObject};

/// How much is read of a viewer that says too much, before others get their turn.
const MOST_READS: usize = 16;
/// `DXGI_SHARED_RESOURCE_READ`. A viewer can't draw on its textures by mistake then. One that means to can still
/// get itself more from Windows, and spoils only what it sees itself.
const ONLY_READ: u32 = 0x8000_0000;

/// What is written in one go.
struct Parcel {
    bytes: Vec<u8>,
    written: usize,
    /// Those in the viewer's process that it hears of by this. Once it has read all of the parcel they are its
    /// own to close, and until then nobody's but ours.
    handles: Vec<u64>,
    /// Keeps VMM-side NT handles alive until the viewer has read `Packet::GpuHandles`.
    _gpu_ring: Option<Arc<GpuRing>>,
}

pub(super) struct Viewer {
    pub(super) place: usize,
    /// Where its handles are put. Nothing for one that needs none.
    process: Option<ClientProcess>,
    incoming: Reassembly,
    /// What it has not read yet.
    unread: VecDeque<Parcel>,
    /// What it takes, once it has said so.
    pub(super) formats: Option<Vec<Format>>,
    /// The number of its ring, and which of the textures it has.
    ring: Option<(u32, [bool; RING_SLOTS])>,
    /// The ring before this one, and how many of its textures the viewer still has.
    last_ring: Option<(u32, usize)>,
    /// Active copy-free GPU desktop ring sent to this viewer, and which slots it holds.
    gpu_ring: Option<(Arc<GpuRing>, [bool; RING_SLOTS])>,
    /// Previous GPU ring whose frames are still awaiting `Release`.
    /// Holding `Arc<GpuRing>` keeps VMM-side handles valid until slots are released.
    last_gpu_ring: Option<(Arc<GpuRing>, [bool; RING_SLOTS])>,
    /// Last GPU frame sequence queued to this viewer.
    pub(super) gpu_seq: u64,
    /// True once this viewer has sent `Hello` and been counted in `gpu_screen`.
    gpu_registered: bool,
    /// The name of the card that its textures are on.
    pub(super) card: Option<String>,
    /// The picture it has, by where that is and what it hashes to.
    pub(super) has: Option<(RamFbConfig, u64)>,
    /// Whether it got that once more after it had stopped changing. A picture may be copied while the guest
    /// draws, and then look half finished.
    pub(super) settled: bool,
    pub(super) pointer: Told,
    /// The size of its window, if it said so.
    pub(super) wanted: Option<(u32, u32)>,
}

impl Viewer {
    pub(super) fn new(place: usize, process: Option<ClientProcess>) -> Self {
        Self {
            place,
            process,
            incoming: Reassembly::default(),
            unread: VecDeque::new(),
            formats: None,
            ring: None,
            last_ring: None,
            gpu_ring: None,
            last_gpu_ring: None,
            gpu_seq: 0,
            gpu_registered: false,
            card: None,
            has: None,
            settled: false,
            pointer: Told::default(),
            wanted: None,
        }
    }

    pub(super) fn say(&mut self, packet: &Packet) {
        self.unread.push_back(Parcel {
            bytes: packet.encode(),
            written: 0,
            handles: Vec::new(),
            _gpu_ring: None,
        });
    }

    /// Whether it has read all that it was told.
    pub(super) fn is_up_to_date(&self) -> bool {
        self.unread.is_empty()
    }

    /// One parcel after the other, each once the last one was read.
    pub(super) fn flush(&mut self, end: &mut PipeEnd) -> io::Result<()> {
        while let Some(first) = self.unread.front_mut()
            && end.all_read()?
        {
            if first.written < first.bytes.len() {
                first.written += end.write(&first.bytes[first.written..])?;
            } else {
                self.unread.pop_front();
            }
        }
        Ok(())
    }

    /// An error is a viewer to let go of.
    pub(super) fn hear(&mut self, end: &mut PipeEnd, gpu_screen: Option<&GpuScreen>) -> io::Result<()> {
        let mut buf = [0; 4096];
        for _ in 0..MOST_READS {
            match end.read(&mut buf) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(len) => self.incoming.feed(&buf[..len]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
            while let Some(packet) = self.incoming.take().map_err(io::Error::other)? {
                self.take(packet, gpu_screen)?;
            }
        }
        Ok(())
    }

    fn take(&mut self, packet: Packet, gpu_screen: Option<&GpuScreen>) -> io::Result<()> {
        match (packet, self.formats.is_some()) {
            (Packet::Message(Message::Hello(Hello { formats, .. })), false) => {
                self.formats = Some(formats);
                if let Some(gs) = gpu_screen
                    && !self.gpu_registered
                {
                    gs.viewer_connected();
                    self.gpu_registered = true;
                }
            }
            (Packet::Message(Message::Release(release)), true) => self.gets_back(release, gpu_screen),
            (Packet::Message(Message::CursorWanted), true) => self.pointer.is_wanted = true,
            (Packet::Mode(mode), true) => self.wanted = Some((mode.width, mode.height)),
            // There is nothing to wait for, and keys go to `--input-sock`. A viewer that serves Linux guests too
            // says all of it anyway.
            (Packet::Message(Message::SyncWanted), true)
            | (Packet::Input(_) | Packet::Clipboard(_), true) => {}
            _ => return Err(io::Error::other("a packet that no viewer sends, or not then")),
        }
        Ok(())
    }

    fn gets_back(&mut self, Release { generation, slot }: Release, gpu_screen: Option<&GpuScreen>) {
        if generation & GPU_GEN_BIT != 0 {
            let idx = slot as usize;
            let mut released = false;
            if let Some((ring, out)) = self.gpu_ring.as_mut().filter(|(r, _)| r.generation == generation)
                && let Some(held) = out.get_mut(idx)
                && *held
            {
                *held = false;
                released = ring.generation == generation;
            } else if let Some((_, out)) =
                self.last_gpu_ring.as_mut().filter(|(r, _)| r.generation == generation)
                && let Some(held) = out.get_mut(idx)
                && *held
            {
                *held = false;
                released = true;
                if !out.contains(&true) {
                    self.last_gpu_ring = None;
                }
            }
            if released && let Some(gs) = gpu_screen {
                gs.release_slot(generation, slot);
            }
            return;
        }
        if let Some((_, out)) = self.ring.as_mut().filter(|(ring, _)| *ring == generation) {
            if let Some(out) = out.get_mut(slot as usize) {
                *out = false;
            }
        } else if let Some((_, out)) = self.last_ring.as_mut().filter(|(old, _)| *old == generation) {
            *out = out.saturating_sub(1);
        }
    }

    pub(super) fn knows_gpu_ring(&self, generation: u32) -> bool {
        self.gpu_ring.as_ref().is_some_and(|(ring, _)| ring.generation == generation)
    }

    pub(super) fn has_gpu_slot_free(&self, generation: u32, slot: u32) -> bool {
        self.gpu_ring
            .as_ref()
            .filter(|(ring, _)| ring.generation == generation)
            .is_some_and(|(_, out)| out.get(slot as usize) == Some(&false))
    }

    pub(super) fn may_get_gpu_ring(&self) -> bool {
        self.last_gpu_ring.as_ref().is_none_or(|(_, out)| !out.contains(&true))
    }

    pub(super) fn give_gpu_ring(&mut self, ring: Arc<GpuRing>) -> io::Result<()> {
        let mut handles = Vec::with_capacity(RING_SLOTS);
        for handle in &ring.handles {
            let raw = handle.as_raw_handle() as RawObject;
            let given = match &self.process {
                Some(process) => process.give(raw, ONLY_READ),
                None => Ok(raw as u64),
            };
            match given {
                Ok(h) => handles.push(h),
                Err(e) => {
                    self.take_back(&handles);
                    return Err(e);
                }
            }
        }
        let size = u64::from(ring.width) * 4 * u64::from(ring.height);
        let msg = Ring { generation: ring.generation, slots: RING_SLOTS as u32, size };
        let mut bytes = Packet::Message(Message::Ring(msg)).encode();
        bytes.extend(
            Packet::GpuHandles(Handles { generation: ring.generation, handles: handles.clone() }).encode(),
        );
        // Only track handles for `take_back` when we duplicated them directly into `self.process`.
        let tracked = if self.process.is_some() { handles } else { Vec::new() };
        self.unread.push_back(Parcel {
            bytes,
            written: 0,
            handles: tracked,
            _gpu_ring: Some(Arc::clone(&ring)),
        });
        if let Some((old_ring, old_out)) = self.gpu_ring.replace((ring, [false; RING_SLOTS])) {
            self.last_gpu_ring = old_out.contains(&true).then_some((old_ring, old_out));
        }
        Ok(())
    }

    pub(super) fn take_gpu_slot(&mut self, slot: u32, gpu_screen: &GpuScreen) {
        if let Some((ring, out)) = &mut self.gpu_ring
            && let Some(held) = out.get_mut(slot as usize)
            && !*held
        {
            *held = true;
            gpu_screen.take_slot(ring.generation, slot);
        }
    }

    pub(super) fn release_all_gpu(&mut self, gpu_screen: Option<&GpuScreen>) {
        if let Some(gs) = gpu_screen {
            if let Some((ring, out)) = self.gpu_ring.take() {
                for (slot, &held) in out.iter().enumerate() {
                    if held {
                        gs.release_slot(ring.generation, slot as u32);
                    }
                }
            }
            if let Some((ring, out)) = self.last_gpu_ring.take() {
                for (slot, &held) in out.iter().enumerate() {
                    if held {
                        gs.release_slot(ring.generation, slot as u32);
                    }
                }
            }
            if self.gpu_registered {
                gs.viewer_disconnected();
                self.gpu_registered = false;
            }
        }
    }

    /// Whether it has not kept all that it was given.
    pub(super) fn has_room(&self) -> bool {
        self.ring.is_none_or(|(_, out)| out.contains(&false))
    }

    /// A texture to fill of the ring with this number.
    pub(super) fn free_slot(&self, generation: u32) -> Option<usize> {
        let (_, out) = self.ring.as_ref().filter(|(ring, _)| *ring == generation)?;
        out.iter().position(|&out| !out)
    }

    pub(super) fn knows_ring(&self, generation: u32) -> bool {
        self.ring.is_some_and(|(ring, _)| ring == generation)
    }

    /// A guest that changes its mode all the time would fill a viewer that hangs with textures.
    pub(super) fn may_get_a_ring(&self) -> bool {
        self.last_ring.is_none_or(|(_, out)| out == 0)
    }

    pub(super) fn has_taken(&mut self, slot: usize) {
        if let Some((_, out)) = &mut self.ring {
            out[slot] = true;
        }
    }

    /// Put a new ring's textures in its process, if they are handles, and tell it.
    pub(super) fn give_ring(
        &mut self,
        generation: u32,
        (width, height, _): Shape,
        textures: &[RawObject],
    ) -> io::Result<()> {
        let mut handles = Vec::new();
        for &texture in textures {
            let given = match &self.process {
                Some(process) => process.give(texture, ONLY_READ),
                None => Ok(texture as u64),
            };
            match given {
                Ok(handle) => handles.push(handle),
                Err(e) => {
                    self.take_back(&handles);
                    return Err(e);
                }
            }
        }
        let size = u64::from(width) * 4 * u64::from(height);
        let ring = Ring { generation, slots: textures.len() as u32, size };
        let mut bytes = Packet::Message(Message::Ring(ring)).encode();
        bytes.extend(Packet::Handles(Handles { generation, handles: handles.clone() }).encode());
        self.unread.push_back(Parcel { bytes, written: 0, handles, _gpu_ring: None });
        let new = (generation, [false; RING_SLOTS]);
        let old = self.ring.replace(new);
        self.last_ring = old.map(|(ring, out)| (ring, out.iter().filter(|&&out| out).count()));
        Ok(())
    }

    fn take_back(&self, handles: &[u64]) {
        if let Some(process) = &self.process {
            handles.iter().for_each(|&handle| process.take_back(handle));
        }
    }

    /// It was sent away, and `all_read` says whether it had read all that was written.
    pub(super) fn has_gone(mut self, all_read: bool) {
        if all_read && self.unread.front().is_some_and(|first| first.written == first.bytes.len()) {
            self.unread.pop_front();
        }
        for parcel in &self.unread {
            self.take_back(&parcel.handles);
        }
    }
}

#[cfg(test)]
impl Viewer {
    /// Handles in its process that it has not read of yet, as far as is known.
    pub(super) fn untold(&self) -> Vec<u64> {
        self.unread.iter().flat_map(|parcel| parcel.handles.clone()).collect()
    }
}

#[cfg(test)]
mod tests;
