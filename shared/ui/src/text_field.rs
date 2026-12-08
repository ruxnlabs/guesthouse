//! The focused text field: its line drawn with the caret, the selection and what an input method is
//! composing, and the platform's input handler (typed text, input methods, dead keys), which GPUI
//! calls on the window's view. The line itself is `line_edit.rs`.
//!
//! As GPUI's own `examples/input.rs` does it: the element registers the handler as it paints, and
//! only while the view's focus handle has the focus, so a key reaches the line only through it.

use crate::line_edit::LineEdit;
use crate::theme::Palette;
use crate::view::GuesthouseView;
use gpui::{
    App, Bounds, ContentMask, Context, DispatchPhase, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, GlobalElementId, Hsla, InputHandler, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine, SharedString, Style,
    TextRun, UTF16Selection, UnderlineStyle, Window, fill, point, px, relative, size,
};
use std::ops::Range;

/// Where the focused line was last drawn: what the input method's candidate window and the
/// mouse need.
#[derive(Clone)]
pub(crate) struct FieldLayout {
    bounds: Bounds<Pixels>,
    /// The shaped text; `None` while the field is empty and shows its placeholder.
    line: Option<ShapedLine>,
    /// How far the line is scrolled left to keep the caret in view.
    scroll: Pixels,
    /// For a masked field, where each character of the text starts, and its end: the line drawn is
    /// one dot a character, so its indices are the dots'.
    starts: Option<Vec<usize>>,
}

/// What a masked field draws for each character.
const DOT: char = '•';

/// The dots a masked field shows for `text`.
pub(crate) fn dots(text: &str) -> String {
    text.chars().map(|_| DOT).collect()
}

/// Where each character of `text` starts, and its end.
fn starts(text: &str) -> Vec<usize> {
    text.char_indices().map(|(at, _)| at).chain([text.len()]).collect()
}

impl FieldLayout {
    /// The drawn line's index for the text's index `at`.
    fn drawn(&self, at: usize) -> usize {
        match &self.starts {
            Some(starts) => starts.partition_point(|start| *start < at) * DOT.len_utf8(),
            None => at,
        }
    }

    fn x_for(&self, at: usize) -> Pixels {
        let at = self.drawn(at);
        self.bounds.left() - self.scroll + self.line.as_ref().map_or(px(0.), |l| l.x_for_index(at))
    }

    fn index_for(&self, position: Point<Pixels>) -> usize {
        let x = position.x - self.bounds.left() + self.scroll;
        let at = self.line.as_ref().map_or(0, |l| l.closest_index_for_x(x));
        match &self.starts {
            Some(starts) => starts[(at / DOT.len_utf8()).min(starts.len() - 1)],
            None => at,
        }
    }
}

/// The focused field's line, drawn from a copy of the view's `LineEdit`.
pub(crate) struct FieldText {
    edit: LineEdit,
    view: Entity<GuesthouseView>,
    placeholder: SharedString,
    text: Hsla,
    muted: Hsla,
    caret: Hsla,
    selection: Hsla,
    masked: bool,
}

impl FieldText {
    /// Draws the text as dots, and keeps input methods out of it.
    pub(crate) fn masked(self, masked: bool) -> Self {
        Self { masked, ..self }
    }

    pub(crate) fn new(edit: LineEdit, view: Entity<GuesthouseView>, placeholder: &str, p: &Palette) -> Self {
        let accent: Hsla = p.accent.into();
        Self {
            edit,
            view,
            placeholder: SharedString::from(placeholder.to_owned()),
            text: p.text.into(),
            muted: p.muted.into(),
            caret: accent,
            selection: Hsla { a: 0.3, ..accent },
            masked: false,
        }
    }
}

pub(crate) struct Prepainted {
    layout: FieldLayout,
    line: ShapedLine,
    selection: Option<PaintQuad>,
    caret: Option<PaintQuad>,
}

impl IntoElement for FieldText {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for FieldText {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Prepainted {
        let edit = &self.edit;
        let style = window.text_style();
        let empty = edit.text.is_empty();
        let (shown, color) = if empty {
            (self.placeholder.clone(), self.muted)
        } else if self.masked {
            (SharedString::from(dots(&edit.text)), self.text)
        } else {
            (SharedString::from(edit.text.clone()), self.text)
        };
        let run = TextRun {
            len: shown.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs: Vec<TextRun> = match edit.marked.clone().filter(|_| !empty && !self.masked) {
            Some(marked) => {
                let underline = UnderlineStyle { color: Some(color), thickness: px(1.), wavy: false };
                [
                    TextRun { len: marked.start, ..run.clone() },
                    TextRun { len: marked.end - marked.start, underline: Some(underline), ..run.clone() },
                    TextRun { len: shown.len() - marked.end, ..run },
                ]
                .into_iter()
                .filter(|r| r.len > 0)
                .collect()
            }
            None => vec![run],
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window.text_system().shape_line(shown, font_size, &runs, None);

        // Scroll only as far as it takes to keep the caret in view, from where it was.
        let width = bounds.size.width;
        let starts = (self.masked && !empty).then(|| starts(&edit.text));
        let drawn =
            FieldLayout { bounds, line: None, scroll: px(0.), starts: starts.clone() }.drawn(edit.caret());
        let caret_x = if empty { px(0.) } else { line.x_for_index(drawn) };
        let mut scroll = self.view.read(cx).field_layout.as_ref().map_or(px(0.), |l| l.scroll);
        if caret_x - scroll > width - px(2.) {
            scroll = caret_x - width + px(2.);
        }
        if caret_x < scroll {
            scroll = caret_x;
        }
        let overflow = if empty { px(0.) } else { (line.width - width + px(2.)).max(px(0.)) };
        scroll = scroll.min(overflow).max(px(0.));

        let layout = FieldLayout { bounds, line: (!empty).then(|| line.clone()), scroll, starts };
        let (selection, caret) = if edit.selection.is_empty() {
            let x = layout.x_for(edit.caret());
            (
                None,
                Some(fill(
                    Bounds::new(point(x, bounds.top()), size(px(1.5), bounds.size.height)),
                    self.caret,
                )),
            )
        } else {
            let from = point(layout.x_for(edit.selection.start), bounds.top());
            let to = point(layout.x_for(edit.selection.end), bounds.bottom());
            (Some(fill(Bounds::from_corners(from, to), self.selection)), None)
        };
        Prepainted { layout, line, selection, caret }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        prepainted: &mut Prepainted,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.view.read(cx).focus_handle.clone();
        let handler = ElementInputHandler::new(bounds, self.view.clone());
        if self.masked {
            window.handle_input(&focus_handle, Masked(handler), cx);
        } else {
            window.handle_input(&focus_handle, handler, cx);
        }

        let origin = point(bounds.left() - prepainted.layout.scroll, bounds.top());
        let line_height = window.line_height();
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            if let Some(selection) = prepainted.selection.take() {
                window.paint_quad(selection);
            }
            // A line that can't be painted (no glyphs for it) leaves the field empty, not the window.
            let _ = prepainted.line.paint(origin, line_height, window, cx);
            if focus_handle.is_focused(window)
                && let Some(caret) = prepainted.caret.take()
            {
                window.paint_quad(caret);
            }
        });

        // A press in the line puts the caret there (Shift extends the selection); dragging selects.
        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble
                && event.button == MouseButton::Left
                && bounds.contains(&event.position)
            {
                view.update(cx, |view, cx| view.place_caret(event.position, event.modifiers.shift, true, cx));
            }
        });
        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble && event.pressed_button == Some(MouseButton::Left) {
                view.update(cx, |view, cx| {
                    if view.dragging {
                        view.place_caret(event.position, true, true, cx);
                    }
                });
            }
        });
        let view = self.view.clone();
        window.on_mouse_event(move |_: &MouseUpEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |view, _| view.dragging = false);
            }
        });

        let layout = prepainted.layout.clone();
        self.view.update(cx, |view, _| view.field_layout = Some(layout));
    }
}

impl GuesthouseView {
    fn place_caret(&mut self, position: Point<Pixels>, extend: bool, drag: bool, cx: &mut Context<Self>) {
        let Some(layout) = &self.field_layout else { return };
        let at = layout.index_for(position);
        self.edit.unmark();
        self.edit.move_to(at, extend);
        self.dragging = drag;
        cx.notify();
    }
}

/// What GPUI asks of the focused line for typed text and input methods. All ranges are UTF-16.
impl EntityInputHandler for GuesthouseView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        self.active_field?;
        let range = self.edit.bytes_of_utf16(&range_utf16);
        actual_range.replace(self.edit.utf16_of_range(&range));
        Some(self.edit.text[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        self.active_field?;
        Some(UTF16Selection {
            range: self.edit.utf16_of_range(&self.edit.selection),
            reversed: self.edit.reversed,
        })
    }

    fn marked_text_range(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<Range<usize>> {
        self.active_field?;
        self.edit.marked.as_ref().map(|r| self.edit.utf16_of_range(r))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.marked.is_some() {
            self.edit.unmark();
            self.commit_edit(cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_field.is_none() {
            return;
        }
        let range = range_utf16.map(|r| self.edit.bytes_of_utf16(&r));
        let before = self.edit.text.clone();
        self.edit.replace(range, text);
        if self.edit.text != before {
            self.commit_edit(cx);
        } else {
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        selected_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_field.is_none() {
            return;
        }
        let range = range_utf16.map(|r| self.edit.bytes_of_utf16(&r));
        // The selection is UTF-16 inside `text`: the same count over `text` gives its bytes.
        let in_text = LineEdit::new(text);
        let selected = selected_utf16.map(|r| in_text.bytes_of_utf16(&r));
        self.edit.replace_and_mark(range, text, selected);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.field_layout.as_ref()?;
        let range = self.edit.bytes_of_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(layout.x_for(range.start), layout.bounds.top()),
            point(layout.x_for(range.end), layout.bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.field_layout.as_ref()?;
        layout.bounds.contains(&point).then(|| self.edit.utf16_of(layout.index_for(point)))
    }
}

/// A masked field's input handler: typed text reaches the line, but an input method can neither read
/// the text around the caret nor compose in it, as GTK keeps them out of a password entry.
struct Masked(ElementInputHandler<GuesthouseView>);

impl InputHandler for Masked {
    fn selected_text_range(
        &mut self,
        ignore_disabled_input: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        self.0.selected_text_range(ignore_disabled_input, window, cx)
    }

    fn marked_text_range(&mut self, _window: &mut Window, _cx: &mut App) -> Option<Range<usize>> {
        None
    }

    fn text_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(
        &mut self,
        replacement_range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.0.replace_text_in_range(replacement_range, text, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        _new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        self.0.unmark_text(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        self.0.bounds_for_range(range_utf16, window, cx)
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<usize> {
        self.0.character_index_for_point(point, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_masked_line_maps_each_character_to_its_dot() {
        let text = "pä€x";
        assert_eq!(dots(text), "••••");
        let layout =
            FieldLayout { bounds: Bounds::default(), line: None, scroll: px(0.), starts: Some(starts(text)) };
        // p is one byte, ä two, € three; each dot is three.
        assert_eq!([0, 1, 3, 6, 7].map(|at| layout.drawn(at)), [0, 3, 6, 9, 12]);
    }
}
