//! Which of the compositor's buffers are in the ring the host knows, with no ioctl in it. The
//! compositor draws into two or three buffers and reuses them; each is shared with the host once.
//! A buffer the ring doesn't have yet, or a change of size, starts a new generation with every
//! buffer seen so far, as the host opens a ring's handles all at once.

/// A buffer the compositor showed, as `ghkms` names it, with its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shown {
    pub buffer_id: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
    pub modifier: u64,
}

impl Shown {
    /// The bytes a slot of this buffer's ring holds, as the host checks a frame against.
    pub fn size(&self) -> u64 {
        u64::from(self.pitch) * u64::from(self.height)
    }

    fn same_shape(&self, other: &Shown) -> bool {
        (self.width, self.height, self.pitch, self.format)
            == (other.width, other.height, other.pitch, other.format)
    }
}

/// What to do for a buffer on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Share these buffers, in slot order, as a new ring of this generation, then show `slot`.
    NewRing { generation: u32, buffers: Vec<Shown>, slot: u32 },
    /// The ring has it already.
    Show { generation: u32, slot: u32 },
}

/// The most buffers a ring holds: a compositor uses two or three, and anything past this is a
/// compositor making new ones each frame, which gets a fresh ring of just the newest.
pub const MOST_BUFFERS: usize = 4;

#[derive(Debug, Default)]
pub struct Ring {
    generation: u32,
    buffers: Vec<Shown>,
}

impl Ring {
    /// The buffer now on screen.
    pub fn shown(&mut self, buffer: Shown) -> Step {
        if let Some(slot) = self.buffers.iter().position(|known| known.buffer_id == buffer.buffer_id) {
            return Step::Show { generation: self.generation, slot: slot as u32 };
        }
        let fits = self.buffers.first().is_none_or(|first| first.same_shape(&buffer));
        if !fits || self.buffers.len() >= MOST_BUFFERS {
            self.buffers.clear();
        }
        self.buffers.push(buffer);
        self.generation = self.generation.wrapping_add(1);
        let slot = self.buffers.len() as u32 - 1;
        Step::NewRing { generation: self.generation, buffers: self.buffers.clone(), slot }
    }

    /// Whether a buffer is in the ring now.
    pub fn has(&self, buffer_id: u64) -> bool {
        self.buffers.iter().any(|buffer| buffer.buffer_id == buffer_id)
    }
}

/// The frames sent to the host that it hasn't given back, with the buffer each is in. The host may
/// read such a buffer, whatever ring it was sent in, so it must not be freed: the presenter keeps
/// its file open until the host gives the last of its frames back.
#[derive(Debug, Default)]
pub struct Held {
    frames: Vec<(u32, u32, u64)>,
}

/// The most frames the host may hold: it holds the one on screen and one or two being drawn. A host
/// that never gives frames back gets its oldest forgotten rather than the guest's memory held.
pub const MOST_HELD: usize = 16;

impl Held {
    pub fn sent(&mut self, generation: u32, slot: u32, buffer_id: u64) {
        if self.frames.len() >= MOST_HELD {
            self.frames.remove(0);
        }
        self.frames.push((generation, slot, buffer_id));
    }

    /// The buffer a release names, if a frame of that ring and slot is held; that frame is forgotten.
    pub fn released(&mut self, generation: u32, slot: u32) -> Option<u64> {
        let at = self.frames.iter().position(|&(held_generation, held_slot, _)| {
            (held_generation, held_slot) == (generation, slot)
        })?;
        Some(self.frames.remove(at).2)
    }

    pub fn holds(&self, buffer_id: u64) -> bool {
        self.frames.iter().any(|&(_, _, held)| held == buffer_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(buffer_id: u64) -> Shown {
        Shown { buffer_id, width: 1920, height: 1080, pitch: 7680, format: 0x3432_5258, modifier: 0 }
    }

    #[test]
    fn each_new_buffer_makes_a_new_ring_with_the_ones_before() {
        let mut ring = Ring::default();
        assert_eq!(ring.shown(buffer(3)), Step::NewRing { generation: 1, buffers: vec![buffer(3)], slot: 0 });
        assert_eq!(
            ring.shown(buffer(4)),
            Step::NewRing { generation: 2, buffers: vec![buffer(3), buffer(4)], slot: 1 }
        );
        assert_eq!(ring.shown(buffer(3)), Step::Show { generation: 2, slot: 0 });
        assert_eq!(ring.shown(buffer(4)), Step::Show { generation: 2, slot: 1 });
    }

    #[test]
    fn a_new_size_starts_over() {
        let mut ring = Ring::default();
        ring.shown(buffer(3));
        let mut bigger = buffer(9);
        bigger.width = 2560;
        bigger.pitch = 10240;
        assert_eq!(ring.shown(bigger), Step::NewRing { generation: 2, buffers: vec![bigger], slot: 0 });
    }

    #[test]
    fn a_compositor_making_new_buffers_doesnt_grow_the_ring_past_its_most() {
        let mut ring = Ring::default();
        for id in 1..=MOST_BUFFERS as u64 {
            ring.shown(buffer(id));
        }
        let step = ring.shown(buffer(99));
        assert_eq!(
            step,
            Step::NewRing { generation: MOST_BUFFERS as u32 + 1, buffers: vec![buffer(99)], slot: 0 }
        );
    }

    #[test]
    fn a_held_buffer_stays_held_across_rings_until_its_last_frame_comes_back() {
        let mut held = Held::default();
        held.sent(1, 0, 3);
        held.sent(2, 0, 3);
        held.sent(2, 1, 4);
        assert_eq!(held.released(1, 0), Some(3), "a release of an older ring still names its buffer");
        assert!(held.holds(3), "a later frame of the same buffer is still out");
        assert_eq!(held.released(2, 0), Some(3));
        assert!(!held.holds(3));
        assert_eq!(held.released(2, 0), None, "given back once only");
        assert_eq!(held.released(9, 9), None);
        assert!(held.holds(4));
    }

    #[test]
    fn a_host_that_never_gives_back_holds_no_more_than_the_most() {
        let mut held = Held::default();
        for sequence in 0..MOST_HELD as u64 + 5 {
            held.sent(1, 0, sequence);
        }
        assert!(!held.holds(0));
        assert!(held.holds(MOST_HELD as u64 + 4));
    }
}
