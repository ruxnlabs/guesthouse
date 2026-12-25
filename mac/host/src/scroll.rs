// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Turns scrolling into the whole wheel notches the guest's USB tablet can carry.
//!
//! The tablet's wheel is a pair of buttons (`wheel-up`, `wheel-down`, and the same for left and
//! right) that are pressed and released once per notch, so the guest only ever sees whole
//! notches. A trackpad reports many small distances instead. This gathers them and hands out a
//! notch each time a whole one has built up, keeping what is left over so slow movement is not
//! lost and fast movement is as many notches as it adds up to.

/// How many points of trackpad movement make one wheel notch.
///
/// AppKit scrolls a line as 10 points, and a guest's wheel notch is 3 lines (the default of
/// Windows and of the Linux toolkits). So 3 x 10 moves the guest's page about as far as the same
/// trackpad movement moves a page in a Mac app.
pub const POINTS_PER_NOTCH: f64 = 30.0;

/// High-resolution wheel units per standard wheel notch (matches Linux `REL_WHEEL_HI_RES` and
/// Windows `WHEEL_DELTA`).
pub const HI_RES_PER_NOTCH: i32 = 120;

/// A mouse wheel reports lines, and one line is one notch.
const LINES_PER_NOTCH: f64 = 1.0;

/// Where an event falls in a scroll, as the window knows it from `NSEvent.phase` and
/// `momentumPhase`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    /// A new gesture begins: fingers touch down. What was left over is dropped first.
    Start,
    /// Part of a gesture, or of the momentum after it, or a mouse wheel's own event.
    During,
    /// The gesture, or its momentum, is over. What is left over is dropped after this event.
    End,
}

impl Gesture {
    /// From the C side: 1 start, 2 end, anything else during.
    pub fn from_code(code: u32) -> Gesture {
        match code {
            1 => Gesture::Start,
            2 => Gesture::End,
            _ => Gesture::During,
        }
    }
}

/// Whole notches to send: positive `up` is wheel-up, positive `left` is wheel-left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Notches {
    pub up: i32,
    pub left: i32,
}

/// High-resolution (1/120th-notch) scroll deltas: positive `up` is wheel-up, positive `left` is
/// wheel-left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HiResNotches {
    pub up: i32,
    pub left: i32,
}

/// Sub-unit high-resolution trackpad scroll accumulator on each axis.
#[derive(Default)]
pub struct HiResScrollAccumulator {
    x: f64,
    y: f64,
}

impl HiResScrollAccumulator {
    /// Converts precise trackpad movement (`dx`, `dy`, in points) into signed 1/120th-notch
    /// deltas (`4.0` units per point, matching Osmose `FineWheel`).
    pub fn add(&mut self, dx: f64, dy: f64, gesture: Gesture) -> HiResNotches {
        if gesture == Gesture::Start {
            self.clear();
        }
        let notches = HiResNotches { up: take_hi_res(&mut self.y, dy), left: take_hi_res(&mut self.x, dx) };
        if gesture == Gesture::End {
            self.clear();
        }
        notches
    }

    /// Drops what is left over on both axes.
    pub fn clear(&mut self) {
        self.x = 0.0;
        self.y = 0.0;
    }
}

/// The scroll gathered so far on each axis, short of a notch.
#[derive(Default)]
pub struct ScrollAccumulator {
    x: f64,
    y: f64,
    /// Whether the remainder is in points (true) or lines.
    precise: bool,
}

impl ScrollAccumulator {
    /// A scroll of (`dx`, `dy`), in points when `precise` (a trackpad) and in lines when not
    /// (a mouse wheel). Positive `dy` shows what is above, which is the wheel turned up;
    /// positive `dx` is the wheel tilted left.
    pub fn add(&mut self, dx: f64, dy: f64, precise: bool, gesture: Gesture) -> Notches {
        if precise != self.precise {
            // Points and lines don't add up: start again in the new unit.
            self.precise = precise;
            self.clear();
        }
        if gesture == Gesture::Start {
            self.clear();
        }
        let per_notch = if precise { POINTS_PER_NOTCH } else { LINES_PER_NOTCH };
        let notches = Notches {
            up: take_notches(&mut self.y, dy, per_notch),
            left: take_notches(&mut self.x, dx, per_notch),
        };
        if gesture == Gesture::End {
            self.clear();
        }
        notches
    }

    /// Drops what is left over, for when the pointer goes away mid-gesture.
    pub fn clear(&mut self) {
        self.x = 0.0;
        self.y = 0.0;
    }
}

/// Adds `delta` to the axis's `remainder` and takes out the whole notches. Moving the other way
/// than the remainder drops it: a half notch up does not make the first move down shorter.
fn take_notches(remainder: &mut f64, delta: f64, per_notch: f64) -> i32 {
    if !delta.is_finite() || delta == 0.0 {
        return 0;
    }
    if remainder.signum() != delta.signum() {
        *remainder = 0.0;
    }
    *remainder += delta;
    let whole = (*remainder / per_notch).trunc();
    *remainder -= whole * per_notch;
    whole as i32
}

fn take_hi_res(remainder: &mut f64, points: f64) -> i32 {
    if !points.is_finite() || points == 0.0 {
        return 0;
    }
    let scaled = points * (f64::from(HI_RES_PER_NOTCH) / POINTS_PER_NOTCH);
    if !scaled.is_finite() {
        return 0;
    }
    if *remainder != 0.0 && remainder.signum() != scaled.signum() {
        *remainder = 0.0;
    }
    *remainder += scaled;
    let whole = remainder.trunc();
    *remainder -= whole;
    whole.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(notches: i32) -> Notches {
        Notches { up: notches, left: 0 }
    }

    #[test]
    fn slow_movement_is_kept_until_it_adds_up() {
        let mut scroll = ScrollAccumulator::default();
        let mut total = 0;
        for _ in 0..60 {
            total += scroll.add(0.0, 1.0, true, Gesture::During).up;
        }
        assert_eq!(total, 2);
    }

    #[test]
    fn fast_movement_is_not_capped() {
        let mut scroll = ScrollAccumulator::default();
        let big = POINTS_PER_NOTCH * 25.0 + POINTS_PER_NOTCH / 2.0;
        assert_eq!(scroll.add(0.0, big, true, Gesture::During), up(25));
        // The half notch is still there.
        assert_eq!(scroll.add(0.0, POINTS_PER_NOTCH / 2.0, true, Gesture::During), up(1));
    }

    #[test]
    fn down_and_left_are_negative() {
        let mut scroll = ScrollAccumulator::default();
        let notches = scroll.add(-2.0 * POINTS_PER_NOTCH, -3.0 * POINTS_PER_NOTCH, true, Gesture::During);
        assert_eq!(notches, Notches { up: -3, left: -2 });
    }

    #[test]
    fn a_mouse_wheel_line_is_a_notch() {
        let mut scroll = ScrollAccumulator::default();
        assert_eq!(scroll.add(0.0, 1.0, false, Gesture::During), up(1));
        assert_eq!(scroll.add(0.0, -3.0, false, Gesture::During), up(-3));
        assert_eq!(scroll.add(1.0, 0.0, false, Gesture::During), Notches { up: 0, left: 1 });
    }

    #[test]
    fn reversing_drops_the_remainder() {
        let mut scroll = ScrollAccumulator::default();
        let most = POINTS_PER_NOTCH * 0.9;
        assert_eq!(scroll.add(0.0, most, true, Gesture::During), up(0));
        // Without the reset, 0.7 of a notch would be left up and this would need 0.3 more down.
        assert_eq!(scroll.add(0.0, -POINTS_PER_NOTCH * 0.2, true, Gesture::During), up(0));
        assert_eq!(scroll.add(0.0, -POINTS_PER_NOTCH * 0.8, true, Gesture::During), up(-1));
    }

    #[test]
    fn a_new_gesture_starts_from_nothing() {
        let mut scroll = ScrollAccumulator::default();
        scroll.add(0.0, POINTS_PER_NOTCH * 0.9, true, Gesture::During);
        assert_eq!(scroll.add(0.0, POINTS_PER_NOTCH * 0.2, true, Gesture::Start), up(0));
    }

    #[test]
    fn the_end_counts_its_own_movement_then_drops_the_rest() {
        let mut scroll = ScrollAccumulator::default();
        scroll.add(0.0, POINTS_PER_NOTCH * 0.6, true, Gesture::During);
        assert_eq!(scroll.add(0.0, POINTS_PER_NOTCH * 0.6, true, Gesture::End), up(1));
        // The 0.2 left over is gone.
        assert_eq!(scroll.add(0.0, POINTS_PER_NOTCH * 0.9, true, Gesture::During), up(0));
    }

    #[test]
    fn momentum_carries_on_from_the_gesture() {
        let mut scroll = ScrollAccumulator::default();
        // The fingers' events and the momentum after them are all `During` until momentum ends.
        scroll.add(0.0, POINTS_PER_NOTCH * 0.7, true, Gesture::During);
        assert_eq!(scroll.add(0.0, POINTS_PER_NOTCH * 0.4, true, Gesture::During), up(1));
    }

    #[test]
    fn points_and_lines_do_not_mix() {
        let mut scroll = ScrollAccumulator::default();
        scroll.add(0.0, POINTS_PER_NOTCH * 0.9, true, Gesture::During);
        assert_eq!(scroll.add(0.0, 0.5, false, Gesture::During), up(0));
        assert_eq!(scroll.add(0.0, 0.5, false, Gesture::During), up(1));
    }

    #[test]
    fn nothing_for_empty_or_broken_deltas() {
        let mut scroll = ScrollAccumulator::default();
        assert_eq!(scroll.add(0.0, 0.0, true, Gesture::During), Notches::default());
        assert_eq!(scroll.add(f64::NAN, f64::INFINITY, true, Gesture::During), Notches::default());
    }

    #[test]
    fn hi_res_converts_points_at_four_units_per_point() {
        let mut acc = HiResScrollAccumulator::default();
        assert_eq!(acc.add(0.0, 0.5, Gesture::During), HiResNotches { up: 2, left: 0 });
        assert_eq!(acc.add(-1.5, -0.5, Gesture::During), HiResNotches { up: -2, left: -6 });
        assert_eq!(
            acc.add(POINTS_PER_NOTCH, POINTS_PER_NOTCH, Gesture::During),
            HiResNotches { up: HI_RES_PER_NOTCH, left: HI_RES_PER_NOTCH }
        );
    }

    #[test]
    fn hi_res_accumulates_fractional_deltas_and_drops_on_reversal() {
        let mut acc = HiResScrollAccumulator::default();
        let mut total = 0;
        for _ in 0..300 {
            total += acc.add(0.0, 0.1, Gesture::During).up;
        }
        assert!((total - HI_RES_PER_NOTCH).abs() <= 1, "total={total}");

        acc.clear();
        // 0.2 pt -> 0.8 units (remainder 0.8)
        assert_eq!(acc.add(0.0, 0.2, Gesture::During), HiResNotches::default());
        // Reversing drops the +0.8 remainder so -0.2 pt yields -0.8 (0 whole), not 0.0.
        assert_eq!(acc.add(0.0, -0.2, Gesture::During), HiResNotches::default());
        assert_eq!(acc.add(0.0, -0.1, Gesture::During), HiResNotches { up: -1, left: 0 });
    }

    #[test]
    fn hi_res_respects_gesture_boundaries_and_ignores_invalid_deltas() {
        let mut acc = HiResScrollAccumulator::default();
        assert_eq!(acc.add(0.2, 0.2, Gesture::During), HiResNotches::default());
        // Start drops prior remainder before accumulating.
        assert_eq!(acc.add(0.1, 0.1, Gesture::Start), HiResNotches::default());
        // End counts its own movement (0.4 + 0.8 = 1.2 -> 1) then clears remainder.
        assert_eq!(acc.add(0.2, 0.2, Gesture::End), HiResNotches { up: 1, left: 1 });
        assert_eq!(acc.add(0.2, 0.2, Gesture::During), HiResNotches::default());
        // Zero and non-finite deltas are ignored without disturbing remainder.
        assert_eq!(acc.add(0.0, 0.0, Gesture::During), HiResNotches::default());
        assert_eq!(acc.add(f64::NAN, f64::INFINITY, Gesture::During), HiResNotches::default());
        assert_eq!(acc.add(f64::NEG_INFINITY, 0.1, Gesture::During), HiResNotches { up: 1, left: 0 });
    }
}
