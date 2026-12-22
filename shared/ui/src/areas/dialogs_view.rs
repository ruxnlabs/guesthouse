//! The Dialogs area, drawn: its modal (`dialogs_sheets.rs`, `dialogs_report.rs`).

#[path = "dialogs_report.rs"]
mod report;
#[path = "dialogs_sheets.rs"]
mod sheets;

use super::PageCx;
use super::dialogs::{DialogsArea, DialogsSheet};
use crate::components::{BtnKind, clickable_btn};
use crate::model::UiAction;
use crate::theme::Palette;
use gpui::{
    Div, FontWeight, InteractiveElement, MouseButton, ParentElement, Stateful, StatefulInteractiveElement,
    Styled, div, px,
};

/// The area's modal, when one of its sections is open.
pub(crate) fn modal(area: &DialogsArea, cx: &PageCx) -> Option<Div> {
    let sheet = match area.open.as_ref()? {
        DialogsSheet::About(about) => sheets::about(about, cx),
        DialogsSheet::Log(log) => sheets::log(log, cx),
        DialogsSheet::PluginDetails(details) => sheets::plugin_details(details, cx),
        DialogsSheet::Shortcuts(keys) => sheets::shortcuts(keys, cx),
        DialogsSheet::Report(report) => report::report(report, cx),
    };
    Some(div().child(sheet))
}

/// A sheet as the window's others are: `title` and a close button over what the caller adds.
pub(super) fn sheet(id: &'static str, title: &str, width: f32, cx: &PageCx) -> Stateful<Div> {
    let p = cx.p;
    div()
        .id(id)
        .w(px(width))
        .max_h(px(640.0))
        .rounded(px(14.0))
        .bg(p.modal_bg)
        .shadow_xl()
        .border_1()
        .border_color(p.border_strong)
        .p(px(20.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(16.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text)
                        .child(title.to_owned()),
                )
                .child(clickable_btn(
                    format!("{id}-close"),
                    "×",
                    BtnKind::Ghost,
                    true,
                    p,
                    cx.on(UiAction::CloseModal),
                )),
        )
}

/// A group's title over its rows, as the GTK app's preference groups have.
pub(super) fn group_title(title: &str, p: &Palette) -> Div {
    div()
        .pt(px(6.0))
        .text_size(px(12.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.subtext)
        .child(title.to_owned())
}

/// Words under a row that say more about it.
pub(super) fn note(text: &str, p: &Palette) -> Div {
    div().pb(px(8.0)).text_size(px(11.5)).text_color(p.muted).child(text.to_owned())
}
