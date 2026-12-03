//! Where the viewer's pointer goes on the guest's desktop, with no Windows in it: a point in the
//! picture (the display driver's monitor, pixel for pixel) as `SendInput`'s absolute numbers, which
//! run from 0 to 65535 across the whole virtual desktop.

/// A rectangle on the virtual desktop, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

/// The picture's point `(x, y)` on `monitor`, as `SendInput`'s absolute numbers over `desktop`.
pub fn absolute(x: f64, y: f64, monitor: Rect, desktop: Rect) -> (i32, i32) {
    let along = |point: f64, start: i32, size: i32, desk_start: i32, desk_size: i32| {
        let on = f64::from(start) + point.clamp(0.0, f64::from((size - 1).max(0)));
        let span = f64::from((desk_size - 1).max(1));
        ((on - f64::from(desk_start)) * 65535.0 / span).round().clamp(0.0, 65535.0) as i32
    };
    (
        along(x, monitor.left, monitor.width, desktop.left, desktop.width),
        along(y, monitor.top, monitor.height, desktop.top, desktop.height),
    )
}

/// A refresh rate as Windows lists modes, in whole hertz: 59.94 is 60, 240.016 is 240.
pub fn hertz(millihertz: u32) -> u32 {
    millihertz.saturating_add(500) / 1000
}

#[cfg(test)]
mod tests {
    use super::*;

    const OURS: Rect = Rect { left: 0, top: 0, width: 800, height: 600 };
    /// Ours beside Hyper-V's 1024x768 to its right, as on the lab's guest.
    const DESKTOP: Rect = Rect { left: 0, top: 0, width: 1824, height: 768 };

    #[test]
    fn a_point_lands_on_our_monitor_within_the_whole_desktop() {
        assert_eq!(absolute(0.0, 0.0, OURS, DESKTOP), (0, 0));
        let (x, y) = absolute(799.0, 599.0, OURS, DESKTOP);
        assert_eq!((x, y), (28723, 51181), "799 x 65535 / 1823, 599 x 65535 / 767");
        assert_eq!(absolute(5000.0, -3.0, OURS, DESKTOP), (28723, 0), "kept on our monitor");
    }

    #[test]
    fn our_monitor_to_the_right_of_another() {
        let ours = Rect { left: 1024, top: 0, width: 800, height: 600 };
        assert_eq!(absolute(0.0, 0.0, ours, DESKTOP).0, 36812, "1024 x 65535 / 1823");
    }

    #[test]
    fn rates_in_whole_hertz() {
        assert_eq!(hertz(59_940), 60);
        assert_eq!(hertz(240_016), 240);
        assert_eq!(hertz(0), 0);
    }
}
