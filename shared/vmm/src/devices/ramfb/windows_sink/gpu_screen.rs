// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared triple-buffered GPU texture ring published directly by the jailed `gpu-copier` process.
//!
//! When a viewer is connected to `--frame-sock` and the guest's desktop is drawn by a real GPU,
//! `gpu-copier` copies each finished desktop surface GPU-to-GPU into one of these 3 shared D3D12
//! textures. Viewers open them directly via `OpenSharedHandle` / `OpenSharedResource1` with zero
//! CPU copy and atomic per-frame publishing.

use std::io;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::sync::{Arc, Mutex, MutexGuard};

use super::RING_SLOTS;
use crate::os::{RawObject, new_notify_event, signal_event, take_event};

/// High bit set on GPU ring generations so they never collide with `ramfb` / `FrameMemory` rings.
pub const GPU_GEN_BIT: u32 = 0x8000_0000;

/// An active ring of 3 shared `DxgkSharedResource` textures created by `gpu-copier`.
pub struct GpuRing {
    pub generation: u32,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub handles: [OwnedHandle; RING_SLOTS],
}

/// The latest published frame on a [`GpuRing`].
#[derive(Clone)]
pub struct GpuFrame {
    pub ring: Arc<GpuRing>,
    pub slot: u32,
    pub sequence: u64,
}

struct ActiveRing {
    ring: Arc<GpuRing>,
    /// Number of viewers currently holding each slot (decremented on `Release` or disconnect).
    refs: [usize; RING_SLOTS],
    /// Most recently published `(slot, sequence)`.
    last_frame: Option<(u32, u64)>,
}

struct State {
    active: Option<ActiveRing>,
    /// Previous rings still referenced by viewers awaiting `Release`.
    /// Holding `Arc<GpuRing>` keeps VMM-side NT handles alive until release.
    old: Vec<(Arc<GpuRing>, [usize; RING_SLOTS])>,
    /// Slot currently being written by `gpu-copier`: `(generation, slot)`.
    in_flight: Option<(u32, u32)>,
    viewers: usize,
    sequence: u64,
    next_slot: usize,
}

/// Coordinates the `gpu-copier` producer and up to `VIEWERS` `--frame-sock` seats.
pub struct GpuScreen {
    state: Mutex<State>,
    wake: OwnedHandle,
}

impl GpuScreen {
    pub fn new() -> io::Result<Arc<Self>> {
        let state =
            State { active: None, old: Vec::new(), in_flight: None, viewers: 0, sequence: 0, next_slot: 0 };
        Ok(Arc::new(Self { state: Mutex::new(state), wake: new_notify_event()? }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn event(&self) -> RawObject {
        self.wake.as_raw_handle() as RawObject
    }

    pub fn take_event(&self) {
        take_event(self.event());
    }

    fn wake(&self) {
        let _ = signal_event(self.event());
    }

    pub fn viewer_connected(&self) {
        self.lock().viewers += 1;
    }

    pub fn viewer_disconnected(&self) {
        let mut st = self.lock();
        st.viewers = st.viewers.saturating_sub(1);
        if st.viewers == 0 {
            if let Some(old) = st.active.take()
                && old.refs.iter().any(|&count| count > 0)
            {
                st.old.push((old.ring, old.refs));
            }
            st.in_flight = None;
            drop(st);
            self.wake();
        }
    }

    pub fn has_viewers(&self) -> bool {
        self.lock().viewers > 0
    }

    /// True once a GPU ring has been created and at least one frame has been published on it.
    pub fn is_active(&self) -> bool {
        self.lock().active.as_ref().is_some_and(|a| a.last_frame.is_some())
    }

    pub fn latest(&self) -> Option<GpuFrame> {
        self.lock().active.as_ref().and_then(|a| {
            let (slot, sequence) = a.last_frame?;
            Some(GpuFrame { ring: Arc::clone(&a.ring), slot, sequence })
        })
    }

    /// Picks a ring slot for the next GPU-to-GPU copy that is neither held by any viewer,
    /// nor the latest published frame, nor already in flight.
    pub fn free_slot(&self) -> Option<u32> {
        let mut st = self.lock();
        if st.viewers == 0 {
            return None;
        }
        let Some(active) = &st.active else {
            // No ring exists yet: let `gpu-copier` create it and copy the first frame into slot 0.
            st.in_flight = Some((0, 0));
            st.next_slot = 1;
            return Some(0);
        };
        let generation = active.ring.generation;
        let last_slot = active.last_frame.map(|(slot, _)| slot);
        let in_flight_slot = st.in_flight.filter(|(g, _)| *g == generation).map(|(_, slot)| slot);
        for offset in 0..RING_SLOTS {
            let idx = (st.next_slot + offset) % RING_SLOTS;
            let slot = idx as u32;
            if active.refs[idx] == 0 && last_slot != Some(slot) && in_flight_slot != Some(slot) {
                st.in_flight = Some((generation, slot));
                st.next_slot = (idx + 1) % RING_SLOTS;
                return Some(slot);
            }
        }
        None
    }

    pub fn set_ring(
        &self,
        raw_generation: u32,
        width: u32,
        height: u32,
        fourcc: u32,
        handles: [OwnedHandle; RING_SLOTS],
    ) {
        let generation = raw_generation | GPU_GEN_BIT;
        let mut st = self.lock();
        if let Some(old) = st.active.take()
            && old.refs.iter().any(|&count| count > 0)
        {
            st.old.push((old.ring, old.refs));
        }
        st.active = Some(ActiveRing {
            ring: Arc::new(GpuRing { generation, width, height, fourcc, handles }),
            refs: [0; RING_SLOTS],
            last_frame: None,
        });
        if let Some((_, slot)) = st.in_flight {
            st.in_flight = Some((generation, slot));
        }
        drop(st);
        self.wake();
    }

    pub fn publish_frame(&self, raw_generation: u32, slot: u32, width: u32, height: u32, fourcc: u32) {
        if raw_generation == 0 || (slot as usize) >= RING_SLOTS {
            return;
        }
        let generation = raw_generation | GPU_GEN_BIT;
        let mut st = self.lock();
        let State { active, sequence, in_flight, .. } = &mut *st;
        *in_flight = None;
        let next_seq = sequence.wrapping_add(1).max(1);
        let Some(active) = active.as_mut() else { return };
        if active.ring.generation == generation
            && (active.ring.width, active.ring.height, active.ring.fourcc) == (width, height, fourcc)
        {
            *sequence = next_seq;
            active.last_frame = Some((slot, next_seq));
            drop(st);
            self.wake();
        }
    }

    /// Clears an in-flight present slot reservation after a failed, refused, or timed-out copy.
    pub fn cancel_in_flight(&self) {
        self.lock().in_flight = None;
    }

    pub fn take_slot(&self, generation: u32, slot: u32) {
        let idx = slot as usize;
        if idx >= RING_SLOTS {
            return;
        }
        let mut st = self.lock();
        if let Some(active) = st.active.as_mut().filter(|a| a.ring.generation == generation) {
            active.refs[idx] += 1;
        } else if let Some((_, refs)) = st.old.iter_mut().find(|(ring, _)| ring.generation == generation) {
            refs[idx] += 1;
        }
    }

    pub fn release_slot(&self, generation: u32, slot: u32) {
        let idx = slot as usize;
        if idx >= RING_SLOTS {
            return;
        }
        let mut st = self.lock();
        if let Some(active) = st.active.as_mut().filter(|a| a.ring.generation == generation) {
            active.refs[idx] = active.refs[idx].saturating_sub(1);
        } else if let Some(pos) = st.old.iter().position(|(ring, _)| ring.generation == generation) {
            st.old[pos].1[idx] = st.old[pos].1[idx].saturating_sub(1);
            if st.old[pos].1.iter().all(|&count| count == 0) {
                st.old.swap_remove(pos);
            }
        }
    }

    pub fn clear(&self) {
        let mut st = self.lock();
        st.active = None;
        st.old.clear();
        st.in_flight = None;
        drop(st);
        self.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_handles() -> [OwnedHandle; RING_SLOTS] {
        let e = || crate::os::new_notify_event().unwrap();
        [e(), e(), e()]
    }

    #[test]
    fn last_viewer_disconnect_clears_active_ring() {
        let gs = GpuScreen::new().unwrap();
        gs.viewer_connected();
        gs.set_ring(1, 1920, 1080, 0x3432_5258, test_handles());
        gs.publish_frame(1, 0, 1920, 1080, 0x3432_5258);
        assert!(gs.is_active());
        assert!(gs.latest().is_some());

        gs.viewer_disconnected();
        assert!(!gs.has_viewers());
        assert!(!gs.is_active());
        assert!(gs.latest().is_none());
    }
}
