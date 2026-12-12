//! Overview's card for what a running machine takes of this PC now: a line each for its processor,
//! memory, storage and card, as the host has read them. A figure that is a share has a bar.

use crate::components::{card, card_header, setting_row};
use crate::model::UseRowVm;
use crate::theme::Palette;
use gpui::{Div, IntoElement, ParentElement, Styled, div, px, relative};

const BAR_WIDTH: f32 = 150.0;
const BAR_HEIGHT: f32 = 4.0;

/// One colour whatever it reads: a guest that holds all its memory, as most do, is not a fault.
fn bar(percent: u8, p: &Palette) -> Div {
    let full = percent.min(100);
    let colour = p.accent;
    div()
        .w(px(BAR_WIDTH))
        .h(px(BAR_HEIGHT))
        .rounded_full()
        .bg(p.well_bg)
        .overflow_hidden()
        .child(div().h_full().w(relative(f32::from(full) / 100.0)).rounded_full().bg(colour))
}

fn figure(row: &UseRowVm, p: &Palette) -> Div {
    let mut column = div()
        .flex()
        .flex_col()
        .items_end()
        .gap(px(5.0))
        .child(div().text_size(px(12.5)).text_color(p.subtext).child(row.value.clone()));
    if let Some(percent) = row.percent {
        column = column.child(bar(percent, p));
    }
    column
}

pub fn render_use(rows: &[UseRowVm], p: &Palette) -> Div {
    let mut shown = card(p).child(card_header("Resources", Some("What this machine takes now"), p));
    for row in rows {
        shown = shown.child(setting_row(&row.label, &row.note, figure(row, p).into_any_element(), p));
    }
    shown
}
