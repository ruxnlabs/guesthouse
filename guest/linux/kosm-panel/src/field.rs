//! A one-line text field in the shared window's look (`guesthouse_ui::components::text_field_box`).
//! That one is drawn and typed into through the app's own view, so a window of its own can't use
//! it; this draws the same box around a line of `guesthouse_ui::line_edit::LineEdit`, which the
//! panel feeds its keys. The line scrolls to keep the caret in view, and a press puts the caret
//! where it lands. No input method composes in it: a program's name is typed as its keys say.

use gpui::{
    App, Bounds, ContentMask, CursorStyle, DispatchPhase, Div, Hsla, InteractiveElement, MouseButton,
    MouseDownEvent, ParentElement, SharedString, Stateful, Styled, TextRun, Window, canvas, div, fill, point,
    px, size,
};
use guesthouse_ui::Palette;
use guesthouse_ui::line_edit::LineEdit;
use std::rc::Rc;

/// A press in the field: the text's index it landed on, and whether Shift was held.
pub type OnPress = Rc<dyn Fn(usize, bool, &mut Window, &mut App)>;

pub struct Field<'a> {
    pub value: &'a str,
    pub placeholder: &'a str,
    /// The line as it is being edited, when this field has the caret.
    pub edit: Option<&'a LineEdit>,
    pub enabled: bool,
}

pub fn field_box(id: impl Into<SharedString>, field: Field, p: &Palette, on_press: OnPress) -> Stateful<Div> {
    let text = field.edit.map_or(field.value, |edit| edit.text.as_str());
    let empty = text.is_empty();
    let shown = SharedString::from(if empty { field.placeholder } else { text }.to_owned());
    let color: Hsla = if empty || !field.enabled { p.muted } else { p.text }.into();
    let accent: Hsla = p.accent.into();
    let edit = field.edit.cloned();
    let caret = edit.as_ref().map(LineEdit::caret);
    let enabled = field.enabled;

    let line = canvas(
        move |bounds, window, _| {
            let style = window.text_style();
            let font_size = style.font_size.to_pixels(window.rem_size());
            let run = TextRun {
                len: shown.len(),
                font: style.font(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let line = window.text_system().shape_line(shown, font_size, &[run], None);
            // Scrolled left only as far as keeps the caret inside the box.
            let caret_x = caret.filter(|_| !empty).map_or(px(0.), |at| line.x_for_index(at));
            let scroll = (caret_x - bounds.size.width + px(2.)).max(px(0.));
            (line, scroll)
        },
        move |bounds, (line, scroll), window, cx| {
            let line_height = window.line_height();
            let top = bounds.top() + (bounds.size.height - line_height) / 2.;
            let left = bounds.left() - scroll;
            let x = |at: usize| left + if empty { px(0.) } else { line.x_for_index(at) };
            // What of the box shows: none of it where the page has scrolled it away.
            let visible = window.content_mask().bounds.intersect(&bounds);
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                if let Some(edit) = edit.as_ref().filter(|edit| !edit.selection.is_empty()) {
                    let from = point(x(edit.selection.start), top);
                    let to = point(x(edit.selection.end), top + line_height);
                    window.paint_quad(fill(Bounds::from_corners(from, to), Hsla { a: 0.3, ..accent }));
                }
                // A line that can't be painted (no glyphs for it) leaves the field empty, not the window.
                let _ = line.paint(point(left, top), line_height, gpui::TextAlign::Left, None, window, cx);
                if let Some(edit) = edit.as_ref().filter(|edit| edit.selection.is_empty()) {
                    let caret = Bounds::new(point(x(edit.caret()), top), size(px(1.5), line_height));
                    window.paint_quad(fill(caret, accent));
                }
            });
            if !enabled {
                return;
            }
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && visible.contains(&event.position)
                {
                    let at = if empty { 0 } else { line.closest_index_for_x(event.position.x - left) };
                    on_press(at, event.modifiers.shift, window, cx);
                }
            });
        },
    )
    .size_full();

    let border = if field.edit.is_some() { p.accent } else { p.border_strong };
    let mut field_box = div()
        .id(id.into())
        .w_full()
        .h(px(34.0))
        .px(px(10.0))
        .rounded(px(7.0))
        .bg(p.surface0)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .overflow_hidden()
        .text_size(px(13.0))
        .child(line);
    field_box = if enabled { field_box.cursor(CursorStyle::IBeam) } else { field_box.opacity(0.6) };
    field_box
}
