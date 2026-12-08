//! A rectangle of the guest's screen: the part of the frame that is one program window's picture.
//! The own surface is given it as its viewport's source, so the rest of the frame is not shown.

/// A rectangle of the guest's frame, in the frame's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// How far a rectangle may reach past its cell, and so past the frame's edge, as one worked out
/// for a monitor's scale does.
const PAST_THE_CELL: i32 = 2;

impl Crop {
    /// Whether all of it is on a frame of this size. One that is not was worked out for another
    /// screen than the frame's, and what is left of it on the frame is not its window: a window
    /// opened for a screen wider than the newest frame showed a strip of that frame's edge over all
    /// of itself (measured: dark for a quarter of a second, each time a second program opened).
    pub fn is_on(self, (frame_width, frame_height): (i32, i32)) -> bool {
        self.x + self.width <= frame_width + PAST_THE_CELL
            && self.y + self.height <= frame_height + PAST_THE_CELL
    }

    /// The part of it that is on a frame of this size, if any is. A guest can change its screen's
    /// size under a rectangle that was right for the old one, and the own surface's viewport must
    /// never reach past its buffer: the compositor ends the whole connection for that.
    pub fn within(self, (frame_width, frame_height): (i32, i32)) -> Option<Self> {
        let right = (self.x + self.width).min(frame_width);
        let bottom = (self.y + self.height).min(frame_height);
        let (width, height) = (right - self.x, bottom - self.y);
        (width > 0 && height > 0).then_some(Self { width, height, ..self })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: (i32, i32) = (1920, 1080);

    #[test]
    fn a_rectangle_keeps_only_what_is_on_the_frame() {
        let inside = Crop { x: 100, y: 100, width: 320, height: 500 };
        assert_eq!(inside.within(FRAME), Some(inside));
        let over = Crop { x: 1800, y: 1000, width: 320, height: 500 };
        assert_eq!(over.within(FRAME), Some(Crop { x: 1800, y: 1000, width: 120, height: 80 }));
        assert_eq!(Crop { x: 1920, y: 0, width: 10, height: 10 }.within(FRAME), None);
    }

    #[test]
    fn a_rectangle_of_another_screen_is_not_on_the_frame() {
        assert!(Crop { x: 0, y: 0, width: 1920, height: 1080 }.is_on(FRAME));
        assert!(
            Crop { x: 1000, y: 100, width: 922, height: 981 }.is_on(FRAME),
            "a pixel or two past its cell"
        );
        assert!(!Crop { x: 1900, y: 0, width: 1904, height: 946 }.is_on(FRAME), "a cell of a wider screen");
        assert!(!Crop { x: 0, y: 200, width: 800, height: 946 }.is_on(FRAME), "and of a taller one");
    }
}
