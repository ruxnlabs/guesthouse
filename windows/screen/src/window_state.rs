//! Per-machine viewer window placement persistence (`viewer-NAME.window`) and sensible sizing.

use std::path::Path;

/// Work-area rectangle in screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectPx {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }
}

/// Last saved normal window geometry and whether the viewer was maximized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedWindow {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

/// Computes an 80%-of-work-area centered default window with even dimensions (friendly to swapchains).
pub fn default_window(work: RectPx) -> SavedWindow {
    let w_avail = work.width().max(1) as u32;
    let h_avail = work.height().max(1) as u32;
    let min_w = 960.min(w_avail);
    let min_h = 540.min(h_avail);
    let width = (((w_avail * 4) / 5).clamp(min_w, w_avail)) & !1;
    let height = (((h_avail * 4) / 5).clamp(min_h, h_avail)) & !1;
    let width = width.max(w_avail.min(640));
    let height = height.max(h_avail.min(400));
    let x = work.left + (work.width() - width as i32) / 2;
    let y = work.top + (work.height() - height as i32) / 2;
    SavedWindow {
        x,
        y,
        width,
        height,
        maximized: false,
    }
}

/// Keeps a previously saved window inside `work` so it stays visible even if monitors changed.
pub fn clamp_to_work(saved: SavedWindow, work: RectPx) -> SavedWindow {
    let w_avail = work.width().max(1) as u32;
    let h_avail = work.height().max(1) as u32;
    let min_w = 640.min(w_avail);
    let min_h = 400.min(h_avail);
    let width = saved.width.clamp(min_w, w_avail);
    let height = saved.height.clamp(min_h, h_avail);
    let max_x = work.right - width as i32;
    let max_y = work.bottom - height as i32;
    let x = saved.x.clamp(work.left, max_x.max(work.left));
    let y = saved.y.clamp(work.top, max_y.max(work.top));
    SavedWindow {
        x,
        y,
        width,
        height,
        maximized: saved.maximized,
    }
}

/// Formats `state` into key=value lines.
pub fn format(state: SavedWindow) -> String {
    format!(
        "x={}\ny={}\nwidth={}\nheight={}\nmaximized={}\n",
        state.x, state.y, state.width, state.height, state.maximized
    )
}

/// Parses `viewer-NAME.window` contents back into [`SavedWindow`].
pub fn parse(text: &str) -> Option<SavedWindow> {
    let mut x = None;
    let mut y = None;
    let mut width = None;
    let mut height = None;
    let mut maximized = Some(false);
    for line in text.lines() {
        let Some((k, v)) = line.trim().split_once('=') else { continue };
        match k.trim() {
            "x" => x = v.trim().parse().ok(),
            "y" => y = v.trim().parse().ok(),
            "width" => width = v.trim().parse().ok(),
            "height" => height = v.trim().parse().ok(),
            "maximized" => maximized = v.trim().parse().ok(),
            _ => {}
        }
    }
    Some(SavedWindow {
        x: x?,
        y: y?,
        width: width?,
        height: height?,
        maximized: maximized?,
    })
}

/// Reads the saved window state for machine `name` from `folder`.
pub fn read(folder: &Path, name: &str) -> Option<SavedWindow> {
    let text = std::fs::read_to_string(folder.join(state_file(name))).ok()?;
    parse(&text)
}

/// Saves window state for machine `name` in `folder`.
pub fn write(folder: &Path, name: &str, state: SavedWindow) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    std::fs::write(folder.join(state_file(name)), format(state))
}

fn state_file(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    format!("viewer-{safe}.window")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_window_is_eighty_percent_centered_and_even() {
        let work_4k = RectPx {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2102,
        };
        assert_eq!(
            default_window(work_4k),
            SavedWindow {
                x: 384,
                y: 211,
                width: 3072,
                height: 1680,
                maximized: false,
            }
        );

        let work_fhd = RectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        assert_eq!(
            default_window(work_fhd),
            SavedWindow {
                x: 192,
                y: 104,
                width: 1536,
                height: 824,
                maximized: false,
            }
        );
    }

    #[test]
    fn clamp_to_work_keeps_offscreen_and_oversized_window_visible() {
        let secondary = RectPx {
            left: -3840,
            top: 0,
            right: 0,
            bottom: 2102,
        };
        let clamped = clamp_to_work(
            SavedWindow {
                x: -5000,
                y: 2000,
                width: 4500,
                height: 3000,
                maximized: true,
            },
            secondary,
        );
        assert_eq!(
            clamped,
            SavedWindow {
                x: -3840,
                y: 0,
                width: 3840,
                height: 2102,
                maximized: true,
            }
        );
    }

    #[test]
    fn round_trip_format_and_parse() {
        let state = SavedWindow {
            x: -1200,
            y: 140,
            width: 2400,
            height: 1350,
            maximized: true,
        };
        assert_eq!(parse(&format(state)), Some(state));
        assert_eq!(parse("width=abc\n"), None);
    }
}
