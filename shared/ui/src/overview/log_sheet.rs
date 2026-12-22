//! A machine's Activity Log, as a sheet: each line copies on a click.

use crate::areas::dialogs::{DialogsAction, MacUiAction};
use crate::areas::{PageCx, SharedEmit};
use crate::components::{BtnKind, copy_line, large_btn};
use crate::model::{MachineVm, UiAction};
use crate::sheet::{foot, sheet};
use crate::theme::monospace_family;
use gpui::{
    AnyElement, Div, InteractiveElement, IntoElement, ListAlignment, ListState, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, div, list, px,
};
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

/// Logs longer than this are drawn line by line as they scroll into sight.
const LONG: usize = 12;
const TALL: f32 = 340.0;

/// The lines last shown and where they are scrolled to, kept from one frame to the next.
struct Shown {
    machine: String,
    lines: Arc<Vec<String>>,
    list: ListState,
}

thread_local! {
    static SHOWN: RefCell<Shown> = RefCell::new(Shown {
        machine: String::new(),
        lines: Arc::new(Vec::new()),
        list: ListState::new(0, ListAlignment::Bottom, px(80.0)),
    });
}

/// The log opens at its end, wherever it was left the last time.
pub(crate) fn log_opened() {
    SHOWN.with_borrow_mut(|shown| shown.list.reset(shown.lines.len()));
}

fn kept(m: &MachineVm) -> (Arc<Vec<String>>, ListState) {
    SHOWN.with_borrow_mut(|shown| {
        let same = shown.machine == m.key();
        if !same || *shown.lines != m.activity_lines {
            let new = m.activity_lines.len();
            match gone(&shown.lines, &m.activity_lines).filter(|_| same) {
                // The lines still there keep their place, so that a new one doesn't take the reader
                // away from them.
                Some(gone) => {
                    let left = shown.lines.len() - gone.len();
                    shown.list.splice(gone, 0);
                    shown.list.splice(left..left, new - left);
                }
                None => shown.list.reset(new),
            }
            m.key().clone_into(&mut shown.machine);
            shown.lines = Arc::new(m.activity_lines.clone());
        }
        (Arc::clone(&shown.lines), shown.list.clone())
    })
}

/// Which of the lines `before` are gone from `now`, where the others are still its first ones. A host
/// sends the end of a long log, so a new line drops an old one, but not those it puts over the log
/// itself. `None` where nothing is left of them.
fn gone(before: &[String], now: &[String]) -> Option<Range<usize>> {
    let start = before.iter().zip(now).take_while(|(a, b)| a == b).count();
    let end = (start..=before.len()).find(|&end| now[start..].starts_with(&before[end..]))?;
    (end - start < before.len()).then_some(start..end)
}

pub(crate) fn render_log(m: &MachineVm, cx: &PageCx) -> Stateful<Div> {
    let p = cx.p;
    let (lines, state) = kept(m);
    let well = div()
        .id("activity-log-scroll")
        .w_full()
        .min_h_0()
        .overflow_hidden()
        .rounded(px(14.0))
        .bg(p.surface0)
        .px(px(15.0))
        .py(px(12.0))
        .font_family(monospace_family())
        .text_size(px(12.0))
        .line_height(px(20.0))
        .text_color(p.subtext);
    let well = if lines.is_empty() {
        well.child("Nothing yet.")
    } else if lines.len() > LONG {
        let emit = cx.emitter();
        let palette = *p;
        let lines = Arc::clone(&lines);
        let draw =
            move |n: usize, _: &mut gpui::Window, _: &mut gpui::App| line(n, &lines[n], &emit, &palette);
        well.h(px(TALL)).child(list(state, draw).size_full())
    } else {
        let emit = cx.emitter();
        well.overflow_y_scroll().children(lines.iter().enumerate().map(|(n, text)| line(n, text, &emit, p)))
    };

    let mut buttons = foot();
    for (n, (label, id)) in m.activity_buttons.iter().enumerate() {
        let action = UiAction::Dialogs(DialogsAction::Mac(MacUiAction::OverviewBanner(id.clone())));
        buttons = buttons.child(large_btn(
            format!("log-btn-{n}"),
            label,
            BtnKind::Secondary,
            true,
            p,
            cx.on(action),
        ));
    }
    if m.can_watch_again {
        let watch = cx.on(UiAction::WatchAgainLog);
        buttons = buttons.child(large_btn("log-watch", "Watch Again", BtnKind::Secondary, true, p, watch));
    }
    let copy = cx.on(UiAction::CopyText(lines.join("\n")));
    let buttons = buttons
        .child(large_btn("log-copy", "Copy", BtnKind::Secondary, !lines.is_empty(), p, copy))
        .child(large_btn("log-done", "Done", BtnKind::Primary, true, p, cx.on(UiAction::CloseModal)));
    sheet("activity-log", "Activity Log", 620.0, cx).child(well).child(buttons)
}

fn line(n: usize, text: &str, emit: &SharedEmit, p: &crate::theme::Palette) -> AnyElement {
    let copied = text.to_owned();
    let emit = Rc::clone(emit);
    copy_line(("activity-line", n), text, p, move |_, window, cx| {
        emit(UiAction::CopyText(copied.clone()), window, cx);
    })
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(words: &str) -> Vec<String> {
        words.split(' ').filter(|word| !word.is_empty()).map(str::to_owned).collect()
    }

    #[test]
    fn a_new_line_leaves_the_others_where_they_are() {
        let gone = |before: &str, now: &str| gone(&lines(before), &lines(now));
        assert_eq!(gone("a b c", "a b c d"), Some(3..3));
        assert_eq!(gone("a b c", "b c d"), Some(0..1), "the log's first line fell away");
        assert_eq!(gone("top a b c", "top b c d e"), Some(1..2), "and not the host's own over it");
        assert_eq!(gone("top a b", "top x y"), Some(1..3));
        assert_eq!(gone("a b", "x y"), None);
        assert_eq!(gone("", "a"), None);
        assert_eq!(gone("a b", ""), None);
    }
}
