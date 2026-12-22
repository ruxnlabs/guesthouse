//! Brings a question that has just opened into sight. It opens by the row that asked it, which can be
//! at the foot of the window or behind the machine bar.

use gpui::{App, Bounds, Div, ParentElement, Pixels, Point, ScrollHandle, Styled, Window, canvas, point, px};
use std::cell::Cell;
use std::rc::Rc;

/// What one frame needs to bring a question into sight.
#[derive(Clone)]
pub(crate) struct Reveal {
    pub page: ScrollHandle,
    /// A question has opened that is not yet brought into sight.
    pub asked: Rc<Cell<bool>>,
    /// How much of the page's top and foot is its own space, or behind the machine bar.
    pub top: f32,
    pub foot: f32,
}

impl Reveal {
    /// `question`, to which the page moves once if it has just opened and is not all in sight.
    pub fn watch(&self, question: Div) -> Div {
        let Self { page, asked, top, foot } = self.clone();
        let look = move |at: Bounds<Pixels>, window: &mut Window, _: &mut App| {
            if !asked.take() {
                return;
            }
            let window_part = page.bounds();
            let sight = (window_part.top() + px(top), window_part.bottom() - px(foot));
            let by = shift((at.top(), at.bottom()), sight);
            if by != px(0.0) {
                // This frame's page is laid out already: the next one has it moved.
                let Point { x, y } = page.offset();
                page.set_offset(point(x, y + by));
                window.request_animation_frame();
            }
        };
        question.relative().child(canvas(look, |_, (), _, _| ()).absolute().inset_0())
    }
}

/// How far a question from its top to its foot moves to be in `sight`: not at all where it is, and
/// with its top at the top where all of it doesn't fit.
fn shift((top, foot): (Pixels, Pixels), sight: (Pixels, Pixels)) -> Pixels {
    if top < sight.0 || foot - top > sight.1 - sight.0 {
        sight.0 - top
    } else {
        (sight.1 - foot).min(px(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_moves_only_as_far_as_it_is_out_of_sight() {
        let moved = |top: f32, foot: f32| f32::from(shift((px(top), px(foot)), (px(60.0), px(500.0))));
        assert_eq!(moved(100.0, 300.0), 0.0);
        assert_eq!(moved(60.0, 500.0), 0.0);
        assert_eq!(moved(450.0, 600.0), -100.0, "its foot was behind the bar");
        assert_eq!(moved(20.0, 200.0), 40.0, "its top was over the page's");
        assert_eq!(moved(300.0, 900.0), -240.0, "it is taller than the window: it starts at the top");
        assert_eq!(moved(60.0, 900.0), 0.0);
    }
}
