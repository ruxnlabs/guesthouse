//! Where the cursor's point is in its picture, found without the compositor saying: the compositor
//! puts the cursor plane at the pointer's place less the hotspot, and the pointer's place is the
//! one this presenter last gave it. That holds once the compositor has caught up, so the hotspot is
//! reckoned only when the pointer has been still a while and the plane was placed since it moved.
//! (ghkms could take the hotspot from the compositor, but DRM then hides the cursor plane from a
//! compositor that doesn't ask for hotspots, and mutter asks only of drivers it knows.)

use std::time::{Duration, Instant};

/// How long the pointer must be still before its place and the plane's are taken to agree.
pub const SETTLE: Duration = Duration::from_millis(50);

/// The cursor plane's place and size, and when a commit put it there.
type Placed = ((i32, i32), (u32, u32), Instant);

#[derive(Debug, Default)]
pub struct Hotspot {
    /// The pointer's place as last put into the guest, and when.
    pointer: Option<((f64, f64), Instant)>,
    /// The cursor plane's place and size at the last commit, and when.
    plane: Option<Placed>,
    hot: (u32, u32),
    /// The pointer moved since the hotspot was last reckoned.
    unsettled: bool,
}

impl Hotspot {
    pub fn pointer_moved(&mut self, place: (f64, f64), now: Instant) {
        self.pointer = Some((place, now));
        self.unsettled = true;
    }

    /// A commit put the cursor plane here, this size. A plane that hasn't moved tells nothing new:
    /// a new shape with another hotspot moves the plane.
    pub fn placed(&mut self, place: (i32, i32), size: (u32, u32), now: Instant) {
        if self.plane.is_some_and(|(before, before_size, _)| (before, before_size) == (place, size)) {
            return;
        }
        self.plane = Some((place, size, now));
        self.unsettled = true;
    }

    /// The hotspot as best known `now`, reckoned again when it can be.
    pub fn now(&mut self, now: Instant) -> (u32, u32) {
        let (Some(((x, y), moved)), Some(((plane_x, plane_y), (width, height), placed))) =
            (self.pointer, self.plane)
        else {
            return self.hot;
        };
        if self.unsettled && now.duration_since(moved) >= SETTLE && placed >= moved {
            let hot_x = (x.round() as i64 - i64::from(plane_x)).clamp(0, i64::from(width.max(1) - 1));
            let hot_y = (y.round() as i64 - i64::from(plane_y)).clamp(0, i64::from(height.max(1) - 1));
            self.hot = (hot_x as u32, hot_y as u32);
            self.unsettled = false;
        }
        self.hot
    }

    /// How long until the hotspot can be reckoned, while that wants only time to pass; `None` when
    /// it waits for nothing or for the next commit.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        let ((_, moved), _) = (self.pointer?, self.plane?);
        let left = SETTLE.saturating_sub(now.duration_since(moved));
        (self.unsettled && !left.is_zero()).then_some(left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hotspot_is_the_pointer_less_the_plane_once_still() {
        let start = Instant::now();
        let mut hotspot = Hotspot::default();
        hotspot.pointer_moved((300.0, 200.0), start);
        hotspot.placed((296, 199), (64, 64), start + Duration::from_millis(10));
        assert_eq!(hotspot.now(start + Duration::from_millis(20)), (0, 0), "not still long enough");
        assert_eq!(hotspot.wait(start + Duration::from_millis(20)), Some(Duration::from_millis(30)));
        assert_eq!(hotspot.now(start + SETTLE), (4, 1));
        assert_eq!(hotspot.wait(start + SETTLE), None);
    }

    #[test]
    fn a_plane_placed_before_the_last_move_proves_nothing() {
        let start = Instant::now();
        let mut hotspot = Hotspot::default();
        hotspot.placed((10, 10), (64, 64), start);
        hotspot.pointer_moved((500.0, 500.0), start + Duration::from_millis(1));
        assert_eq!(hotspot.now(start + Duration::from_secs(1)), (0, 0));
    }

    #[test]
    fn it_stays_inside_the_picture() {
        let start = Instant::now();
        let mut hotspot = Hotspot::default();
        hotspot.pointer_moved((5.0, 5.0), start);
        hotspot.placed((10, -100), (32, 32), start);
        assert_eq!(hotspot.now(start + SETTLE), (0, 31));
    }

    #[test]
    fn a_new_shape_while_still_is_reckoned_at_once() {
        let start = Instant::now();
        let mut hotspot = Hotspot::default();
        hotspot.pointer_moved((100.0, 100.0), start);
        hotspot.placed((98, 98), (64, 64), start);
        assert_eq!(hotspot.now(start + SETTLE), (2, 2));
        let later = start + Duration::from_secs(2);
        hotspot.placed((92, 90), (64, 64), later);
        assert_eq!(hotspot.now(later), (8, 10));
    }
}
