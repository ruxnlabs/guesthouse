//! How much of what the guest asked for may wait for the GPU at once.
//!
//! A wait of a queue stays until its fence moves or its time is up, and a signal behind a queue until
//! that queue's work is done. The guest can send more of both meanwhile, so there is a limit on how
//! many are kept and on what they hold. Each takes a [`Place`], and gives it back when it goes,
//! whichever way that is.

use std::cell::Cell;
use std::rc::Rc;

/// The most that waits at once. The kernel in the guest lets a program queue a few frames ahead, and
/// a frame has at most some hundred waits, signals and presents, so with dozens of programs drawing
/// at once this is still several times more than a guest uses.
pub const MOST_PLACES: usize = 1 << 16;
/// The most bytes of handles, values and messages that they hold between them. With the usual one or
/// two fences each, all the places together hold a sixteenth of it.
pub const MOST_BYTES: usize = 32 << 20;

/// What waits now, and the most that has at once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Waited {
    pub places: usize,
    pub bytes: usize,
    pub most_places: usize,
    pub most_bytes: usize,
}

#[derive(Debug, Default)]
pub struct WaitingRoom(Rc<Cell<Waited>>);

/// One thing's place among what waits, given back when it is dropped.
#[derive(Debug)]
pub struct Place {
    room: Rc<Cell<Waited>>,
    bytes: usize,
}

impl WaitingRoom {
    pub fn waited(&self) -> Waited {
        self.0.get()
    }

    /// Whether this many more may wait, holding this many bytes between them.
    pub fn has_room(&self, places: usize, bytes: usize) -> bool {
        let now = self.0.get();
        now.places.saturating_add(places) <= MOST_PLACES && now.bytes.saturating_add(bytes) <= MOST_BYTES
    }

    /// Takes a place for something that holds `bytes`. The caller has asked [`Self::has_room`].
    pub fn take(&self, bytes: usize) -> Place {
        let mut now = self.0.get();
        now.places += 1;
        now.bytes += bytes;
        now.most_places = now.most_places.max(now.places);
        now.most_bytes = now.most_bytes.max(now.bytes);
        self.0.set(now);
        Place { room: Rc::clone(&self.0), bytes }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut now = self.room.get();
        now.places -= 1;
        now.bytes -= self.bytes;
        self.room.set(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_comes_back_when_it_is_dropped_and_the_most_stays() {
        let room = WaitingRoom::default();
        let first = room.take(100);
        let second = room.take(50);
        drop(first);
        assert_eq!(room.waited(), Waited { places: 1, bytes: 50, most_places: 2, most_bytes: 150 });
        drop(second);
        assert_eq!(room.waited(), Waited { places: 0, bytes: 0, most_places: 2, most_bytes: 150 });
    }

    #[test]
    fn room_ends_at_either_limit() {
        let room = WaitingRoom::default();
        assert!(room.has_room(MOST_PLACES, MOST_BYTES));
        assert!(!room.has_room(MOST_PLACES + 1, 0));
        assert!(!room.has_room(1, MOST_BYTES + 1));
        assert!(!room.has_room(usize::MAX, usize::MAX));
        let _all = room.take(MOST_BYTES);
        assert!(room.has_room(1, 0));
        assert!(!room.has_room(1, 1));
    }
}
