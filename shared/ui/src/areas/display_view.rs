//! The Display area, drawn: the cards it puts on a machine's tabs. The Display tab has the Display
//! and Viewer cards, the Overview the GPU card, the Advanced tab the Graphics card, as the GTK app's
//! settings put them.

pub(crate) mod rows;

use super::PageCx;
use super::display::{CardVm, DisplayAction, DisplayArea, DisplayRow};
use crate::areas::display::RateVm;
use crate::model::{TabId, UiAction};
use crate::text_input::TextFieldId;
use gpui::{AnyElement, Div, IntoElement, ParentElement, Styled, div, px};
use rows::{Explain, RowText, card_line, choice_row, note_row, row, switch_row, titled_card};

fn act(action: DisplayAction) -> UiAction {
    UiAction::Display(action)
}

fn explain_action(id: String) -> UiAction {
    act(DisplayAction::Explain(id))
}

/// Adds the area's cards for `tab` to `out`, below the tab's own.
pub(crate) fn sections(tab: TabId, area: &DisplayArea, cx: &PageCx, out: &mut Vec<AnyElement>) {
    let explain = Explain { open: area.explained.as_deref(), action: &explain_action };
    match tab {
        TabId::Display => {
            if area.screen.is_some() || area.rate.is_some() || !area.display_rows.is_empty() {
                out.push(display_card(area, cx, &explain).into_any_element());
            }
            if let Some(viewer) = &area.viewer {
                out.push(card_of(viewer, cx, &explain).into_any_element());
            }
        }
        TabId::Overview => {
            if let Some(gpu) = &area.gpu {
                out.push(card_of(gpu, cx, &explain).into_any_element());
            }
        }
        TabId::Advanced => {
            if let Some(graphics) = &area.graphics {
                out.push(card_of(graphics, cx, &explain).into_any_element());
            }
        }
        _ => {}
    }
}

/// The Display card: the screen's size and rate, HDR and the driver.
fn display_card(area: &DisplayArea, cx: &PageCx, explain: &Explain) -> Div {
    let mut out = titled_card(cx, "Display", "");
    if let Some(screen) = &area.screen {
        let sizes = cx.choices("display-screen", &screen.sizes, screen.chosen, screen.can_edit, |n| {
            act(DisplayAction::ChooseScreenSize(n))
        });
        let text = RowText { id: "screen-size", title: "Screen Size", subtitle: "", info: "" };
        out = out.child(row(cx, text, explain, Some(sizes.into_any_element()), None));
    }
    if let Some(rate) = &area.rate {
        out = out.child(rate_row(rate, cx, explain));
    }
    for each in &area.display_rows {
        out = out.child(display_row(each, cx, explain));
    }
    out
}

/// The rate's chips, and under them the custom rate's field with its Apply button.
fn rate_row(rate: &RateVm, cx: &PageCx, explain: &Explain) -> Div {
    let chips = cx.choices("display-rate", &rate.labels, rate.chosen, rate.can_edit, |n| {
        act(DisplayAction::ChooseRate(n))
    });
    let custom = rate.custom.as_ref().map(|value| {
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(div().text_size(px(12.5)).text_color(cx.p.subtext).child("Custom Rate"))
            .child(div().w(px(120.0)).child(cx.text_field(
                "display-custom-rate",
                TextFieldId::Display(super::display::DisplayField::CustomRate),
                value,
                "Hz",
            )))
            .child(crate::components::clickable_btn(
                "display-custom-apply",
                "Apply",
                crate::components::BtnKind::Secondary,
                rate.can_edit,
                cx.p,
                cx.on(act(DisplayAction::ApplyCustomRate)),
            ))
            .into_any_element()
    });
    let text =
        RowText { id: "refresh-rate", title: "Refresh Rate", subtitle: &rate.subtitle, info: &rate.info };
    let mut below = div().w_full().flex().flex_col().gap(px(8.0)).child(chips);
    if let Some(custom) = custom {
        below = below.child(custom);
    }
    // Under the field, where the person is looking: the range, or why a rate was refused.
    if let Some(note) = &rate.note {
        below = below.child(card_line(cx, note, rate.note_is_error));
    }
    row(cx, text, explain, None, Some(below.into_any_element()))
}

/// A card of rows, with its title and note.
fn card_of(vm: &CardVm<DisplayRow>, cx: &PageCx, explain: &Explain) -> Div {
    let mut out = titled_card(cx, &vm.title, &vm.note);
    for each in &vm.rows {
        out = out.child(display_row(each, cx, explain));
    }
    out
}

fn display_row(each: &DisplayRow, cx: &PageCx, explain: &Explain) -> Div {
    match each {
        DisplayRow::Switch(vm) => switch_row(cx, vm, explain, |key| act(DisplayAction::Toggle(key))),
        DisplayRow::Choice(vm) => choice_row(cx, vm, explain, |key, n| act(DisplayAction::Choose(key, n))),
        DisplayRow::Note(vm) => note_row(cx, vm, explain, act),
    }
}
