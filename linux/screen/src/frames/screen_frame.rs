//! Pure geometry for placing the guest's picture in the viewer window at fractional scale.

const FILL_PIXELS: u32 = 4;
const SCALE_STEPS: i64 = 120;
const MOST_LOST: f64 = 0.01;
const STEPS_LOST: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Placement {
    pub x: f32,
    pub y: f32,
    pub width: i32,
    pub height: i32,
}

/// The room `width` by `height` logical pixels give the picture, in the screen's own pixels at `scale`.
pub fn room_pixels(width: i32, height: i32, scale: f64) -> (u32, u32) {
    let side = |length: i32| (f64::from(length.max(0)) * scale).round() as u32;
    (side(width), side(height))
}

/// Whether a frame of `frame`'s size fills a room `width` by `height` at `scale`.
pub fn fills_room(width: i32, height: i32, scale: f64, frame: (i32, i32)) -> bool {
    let (room_x, room_y) = room_pixels(width, height, scale);
    let near =
        |room: u32, frame: i32| u32::try_from(frame).is_ok_and(|frame| room.abs_diff(frame) <= FILL_PIXELS);
    near(room_x, frame.0) && near(room_y, frame.1)
}

/// Computes placement for a frame of `frame_size` inside a logical window `width x height` at `scale`.
pub fn fit_picture(width: i32, height: i32, scale: f64, frame_size: Option<(i32, i32)>) -> Placement {
    if width <= 0 || height <= 0 {
        return Placement::default();
    }
    if let Some((fw, fh)) = frame_size {
        if fills_room(width, height, scale, (fw, fh)) {
            return Placement { x: 0.0, y: 0.0, width, height };
        }
        let ratio = f64::from(fw.max(1)) / f64::from(fh.max(1));
        return place(width, height, ratio, scale, (0.0, 0.0));
    }
    Placement { x: 0.0, y: 0.0, width, height }
}

pub fn pixel_step(scale: f64) -> i64 {
    let steps = ((scale * SCALE_STEPS as f64).round() as i64).max(1);
    let (mut a, mut b) = (steps, SCALE_STEPS);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    SCALE_STEPS / a
}

pub fn place(width: i32, height: i32, ratio: f64, scale: f64, origin: (f64, f64)) -> Placement {
    let plain = plain_fit(width, height, ratio);
    let Some(stepped) = in_steps(width, height, ratio, scale, origin) else { return plain };
    let lost = |whole: i32, kept: i32| f64::from(whole - kept);
    let allowed = |whole: i32| (STEPS_LOST * pixel_step(scale) as f64).max(f64::from(whole) * MOST_LOST);
    let shape = f64::from(stepped.width) / f64::from(stepped.height);
    let cheap = lost(plain.width, stepped.width) <= allowed(plain.width)
        && lost(plain.height, stepped.height) <= allowed(plain.height)
        && (shape / ratio - 1.0).abs() <= MOST_LOST;
    if cheap { stepped } else { plain }
}

fn plain_fit(width: i32, height: i32, ratio: f64) -> Placement {
    let (room_x, room_y) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let (fit_x, fit_y) = if room_x / room_y > ratio {
        ((room_y * ratio).round().max(1.0), room_y)
    } else {
        (room_x, (room_x / ratio).round().max(1.0))
    };
    Placement {
        x: ((room_x - fit_x) / 2.0).floor() as f32,
        y: ((room_y - fit_y) / 2.0).floor() as f32,
        width: fit_x as i32,
        height: fit_y as i32,
    }
}

fn in_steps(width: i32, height: i32, ratio: f64, scale: f64, origin: (f64, f64)) -> Option<Placement> {
    let step = pixel_step(scale) as f64;
    let first_x = (origin.0 / step).ceil();
    let first_y = (origin.1 / step).ceil();
    let room_x = (((origin.0 + f64::from(width)) / step).floor() - first_x).max(1.0);
    let room_y = (((origin.1 + f64::from(height)) / step).floor() - first_y).max(1.0);
    let (steps_x, _) = if room_x / room_y > ratio {
        ((room_y * ratio).round().clamp(1.0, room_x), room_y)
    } else {
        (room_x, (room_x / ratio).round().clamp(1.0, room_y))
    };
    let takes = |steps: f64| integral_at_scale(steps * step, scale);
    let steps_x = nearest(steps_x, 1.0, steps_x, takes)?;
    let steps_y = nearest((steps_x / ratio).round().clamp(1.0, room_y), 1.0, room_y, takes)?;
    let centred_x = first_x + ((room_x - steps_x) / 2.0).floor();
    let centred_y = first_y + ((room_y - steps_y) / 2.0).floor();
    let left = nearest(centred_x, first_x, first_x + room_x - steps_x, takes)? * step;
    let top = nearest(centred_y, first_y, first_y + room_y - steps_y, takes)? * step;
    Some(Placement {
        x: (left - origin.0) as f32,
        y: (top - origin.1) as f32,
        width: (steps_x * step) as i32,
        height: (steps_y * step) as i32,
    })
}

fn integral_at_scale(logical: f64, scale: f64) -> bool {
    let device = logical as f32 * scale as f32;
    device == device.trunc()
}

fn nearest(wanted: f64, least: f64, most: f64, takes: impl Fn(f64) -> bool) -> Option<f64> {
    let farthest = (wanted - least).max(most - wanted).max(0.0) as i64;
    (0..=farthest)
        .flat_map(|away| [wanted - away as f64, wanted + away as f64])
        .find(|steps| (least..=most).contains(steps) && takes(*steps))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIXTEEN_NINE: f64 = 16.0 / 9.0;

    #[test]
    fn a_frame_the_size_asked_fills_the_room_at_a_fractional_scale() {
        assert_eq!(room_pixels(2456, 1330, 1.25), (3070, 1663));
        assert!(fills_room(2456, 1330, 1.25, (3070, 1662)));
        assert!(fills_room(2456, 1330, 1.25, (3068, 1662)));
        assert!(!fills_room(2456, 1330, 1.25, (1920, 1080)));
        assert!(!fills_room(2456, 1330, 1.25, (3060, 1662)));
    }

    #[test]
    fn the_step_is_the_scales_denominator() {
        assert_eq!([1.0, 2.0, 1.5, 1.25, 1.45, 1.75].map(pixel_step), [1, 1, 2, 4, 20, 4]);
    }

    #[test]
    fn a_whole_screen_of_the_frames_shape_is_covered_at_a_scale_that_allows_it() {
        let placed = place(2560, 1440, SIXTEEN_NINE, 1.5, (0.0, 0.0));
        assert_eq!(placed, Placement { x: 0.0, y: 0.0, width: 2560, height: 1440 });
    }
}
