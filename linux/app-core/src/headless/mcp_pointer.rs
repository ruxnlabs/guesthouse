//! Where an agent last put the pointer, and the nudge that makes a still screen draw.
//!
//! A Windows guest's display driver hands over a frame when the screen changes, and a viewer that
//! has just connected is sent nothing until it does: on a still screen there is no picture to take
//! (seen: 1.5 s of waiting, then QEMU's empty console). The pointer is drawn into the frame, so a step
//! aside and back is a change that leaves the guest as it was (seen: each move brings a
//! frame; a move to where the pointer already is brings none, and neither does a relative move).
//! The place is kept in the run folder, so a helper started later puts the pointer back where the
//! one before it left it. Before any agent has moved it, the nudge is at the middle of the screen:
//! within a few pixels of the left edge a move brought no frame (seen, cause not looked for).

use guesthouse_mcp_core::keys::{CoordSpace, InputAction};
use std::fs;
use std::path::{Path, PathBuf};

const POINTER_FILE: &str = "mcp-pointer";
const NOWHERE_YET: (f32, f32) = (0.5, 0.5);
/// Pixels aside. One is not always a move: QEMU's tablet counts in 32767ths of the screen, and
/// two places a pixel apart can land on one pixel of the guest's.
const ASIDE: f32 = 2.0;

pub(super) struct Pointer {
    file: PathBuf,
    /// As fractions of the screen, which a change of its size leaves true.
    at: Option<(f32, f32)>,
}

impl Pointer {
    pub fn of(run_folder: &Path) -> Self {
        let file = run_folder.join(POINTER_FILE);
        let at = fs::read_to_string(&file).ok().and_then(|text| {
            let (x, y) = text.trim().split_once(' ')?;
            Some((x.parse::<f32>().ok()?, y.parse::<f32>().ok()?))
        });
        Self { file, at: at.filter(|(x, y)| (0.0..=1.0).contains(x) && (0.0..=1.0).contains(y)) }
    }

    /// Remembers where these actions leave the pointer, if they move it.
    pub fn note(&mut self, actions: &[InputAction], space: CoordSpace, width: u32, height: u32) {
        let Some((x, y)) = actions.iter().rev().find_map(place) else { return };
        let at = match space {
            CoordSpace::Normalized => (x, y),
            CoordSpace::Pixels => (x / width.max(1) as f32, y / height.max(1) as f32),
        };
        let at = (at.0.clamp(0.0, 1.0), at.1.clamp(0.0, 1.0));
        if self.at != Some(at) {
            self.at = Some(at);
            let _ = fs::write(&self.file, format!("{} {}\n", at.0, at.1));
        }
    }

    /// A step aside and back, in the screen's pixels.
    pub fn nudge(&self, width: u32, height: u32) -> [InputAction; 2] {
        let (x, y) = self.at.unwrap_or(NOWHERE_YET);
        let (x, y) = ((x * width as f32).round(), (y * height as f32).round());
        let aside = if x >= ASIDE { x - ASIDE } else { x + ASIDE };
        [InputAction::Move { x: aside, y }, InputAction::Move { x, y }]
    }
}

fn place(action: &InputAction) -> Option<(f32, f32)> {
    match action {
        InputAction::Move { x, y } => Some((*x, *y)),
        InputAction::Click { x, y, .. }
        | InputAction::DoubleClick { x, y, .. }
        | InputAction::MouseDown { x, y, .. }
        | InputAction::MouseUp { x, y, .. } => Some(((*x)?, (*y)?)),
        InputAction::Drag { to_x, to_y, .. } => Some((*to_x, *to_y)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    fn moves(nudge: &[InputAction; 2]) -> [(f32, f32); 2] {
        nudge.clone().map(|action| match action {
            InputAction::Move { x, y } => (x, y),
            _ => panic!("a nudge only moves"),
        })
    }

    #[test]
    fn the_nudge_ends_where_the_agent_left_the_pointer_and_a_later_helper_knows_where() {
        let scratch = Scratch::new();
        let run = scratch.path("run");
        fs::create_dir_all(&run).unwrap();
        let mut pointer = Pointer::of(&run);
        assert_eq!(moves(&pointer.nudge(1920, 1080)), [(958.0, 540.0), (960.0, 540.0)], "nowhere yet");
        let click = InputAction::Click { x: Some(0.5), y: Some(0.25), button: Default::default() };
        let key = InputAction::Key { key: "enter".into() };
        pointer.note(&[click, key], CoordSpace::Normalized, 1920, 1080);
        assert_eq!(moves(&pointer.nudge(1920, 1080)), [(958.0, 270.0), (960.0, 270.0)]);
        let later = Pointer::of(&run);
        assert_eq!(
            moves(&later.nudge(1280, 720)),
            [(638.0, 180.0), (640.0, 180.0)],
            "a new size, same place"
        );
    }

    #[test]
    fn pixels_are_read_against_the_screen_they_were_given_for() {
        let scratch = Scratch::new();
        let mut pointer = Pointer::of(&scratch.path("no such folder"));
        pointer.note(&[InputAction::Move { x: 480.0, y: 270.0 }], CoordSpace::Pixels, 1920, 1080);
        assert_eq!(moves(&pointer.nudge(1920, 1080))[1], (480.0, 270.0));
    }
}
