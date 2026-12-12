//! Collapsible 244px sidebar listing machines with their icons and running status, New Machine,
//! Settings, and Report.

use crate::components::{DivWhenExt, pill_badge};
use crate::icon_tiles;
use crate::model::{AppModel, MachineStatus, MachineVm, ServiceView, UiAction};
use crate::theme::Palette;
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, img, px,
};

const SIDEBAR_WIDTH: f32 = 244.0;
/// The machine's tile, and what holds it with room for the ring round it.
const TILE: f32 = 28.0;
const TILE_HOLDER: f32 = 34.0;
/// How much of a tile shows while its machine is off.
const OFF_OPACITY: f32 = 0.72;

/// The machine's tile: its glyph on its colour. A ring of the running colour goes round it while the
/// machine runs or starts, and a machine that is off is a little faded, so the live ones stand out.
/// The holder keeps one size whether the ring shows or not, so nothing moves when it comes.
fn icon_tile(m: &MachineVm, p: &Palette) -> Div {
    let ring = if m.status.is_active() { p.green } else { gpui::rgba(0x00000000) };
    div()
        .size(px(TILE_HOLDER))
        .flex_shrink_0()
        .rounded(px(11.0))
        .border_2()
        .border_color(ring)
        .flex()
        .items_center()
        .justify_center()
        .when(m.status == MachineStatus::Off, |d| d.opacity(OFF_OPACITY))
        .child(img(icon_tiles::tile(m.icon)).size(px(TILE)))
}

/// Renders the left navigation sidebar when open.
pub fn render_sidebar(
    model: &AppModel,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let running = model.running_count();
    let e_new = emit_clone();
    let host_menu = model.areas.dialogs.menu;
    let e_settings = emit_clone();
    let e_report = emit_clone();

    let header = div()
        .w_full()
        .px(px(14.0))
        .pt(px(12.0))
        .pb(px(8.0))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div().text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).child("MACHINES"),
        )
        .when(running > 0, |d| {
            d.child(pill_badge(&format!("{running} running"), p.green, p.green_bg, false))
        });

    let selected_key = model.current_machine().map(|m| m.key());
    let mut list = div()
        .id("sidebar-vm-list")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .px(px(10.0))
        .py(px(4.0))
        .flex()
        .flex_col()
        .gap(px(4.0));

    for m in &model.machines {
        let selected = selected_key == Some(m.key());
        let key = m.key().to_owned();
        let e_pick = emit_clone();

        let dot_color = if m.status.is_active() {
            p.green
        } else if m.status.is_busy_or_warning() {
            p.amber
        } else {
            p.muted
        };

        let row_bg = if selected { p.accent_bg } else { gpui::rgba(0x00000000) };
        let row_border = if selected { p.accent } else { gpui::rgba(0x00000000) };

        let mut title_row = div().flex().items_center().gap(px(6.0)).child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(m.name.clone()),
        );

        if m.is_drive {
            title_row = title_row.child(
                div()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(p.surface0)
                    .border_1()
                    .border_color(p.border)
                    .text_size(px(10.0))
                    .text_color(p.subtext)
                    .child("Drive"),
            );
        }

        let item = div()
            .id(SharedString::from(format!("vm-row-{}", m.name)))
            .flex_shrink_0()
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(9.0))
            .bg(row_bg)
            .border_1()
            .border_color(row_border)
            .cursor(CursorStyle::PointingHand)
            .when(!selected, |d| d.hover(|s| s.bg(p.hover_bg)))
            .on_click(move |_, w, cx| e_pick(UiAction::SelectMachine(key.clone()), w, cx))
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(icon_tile(m, p))
            .child(
                div().flex_1().flex().flex_col().gap(px(2.0)).child(title_row).child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot_color))
                        .child(div().text_size(px(11.5)).text_color(p.subtext).child(m.status.label())),
                ),
            );

        list = list.child(item);
    }

    if model.machines.is_empty() {
        list = list.child(
            div().px(px(10.0)).py(px(14.0)).text_size(px(12.0)).text_color(p.muted).child("No machines yet."),
        );
    }

    // A host with no service of its own names none, and shows no dot when all is well.
    let service = match &model.service {
        ServiceView::Ready => model.host.service_pill.as_deref().map(|word| (p.green, word)),
        ServiceView::Connecting => Some((p.amber, "Connecting")),
        ServiceView::NeedsOwner { .. } => Some((p.amber, "Needs setup")),
        ServiceView::ServiceAway { .. } => Some((p.red, "Away")),
    };

    let footer = div()
        .w_full()
        .p(px(10.0))
        .border_t_1()
        .border_color(p.border)
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .id("sidebar-new-machine")
                .w_full()
                .h(px(34.0))
                .px(px(12.0))
                .rounded(px(8.0))
                .bg(p.surface0)
                .border_1()
                .border_color(p.border_strong)
                .cursor(CursorStyle::PointingHand)
                .hover(|s| s.opacity(0.9))
                .flex()
                .items_center()
                .gap(px(8.0))
                .on_click(move |_, w, cx| e_new(UiAction::OpenNewMachine, w, cx))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text)
                        .child("+ New Machine"),
                ),
        )
        .child(
            div()
                .w_full()
                .px(px(4.0))
                .flex()
                .items_center()
                .justify_between()
                // The host's main menu (the Linux app's) has both, and it is there with the sidebar
                // folded too: one place for them, and the pill keeps its side.
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .children((!host_menu).then(|| {
                            div()
                                .id("sidebar-settings")
                                .cursor(CursorStyle::PointingHand)
                                .text_size(px(11.5))
                                .text_color(p.subtext)
                                .hover(|s| s.text_color(p.text))
                                .on_click(move |_, w, cx| e_settings(UiAction::OpenSettings, w, cx))
                                .child("Settings")
                        }))
                        .children((!host_menu).then(|| {
                            div()
                                .id("sidebar-report")
                                .cursor(CursorStyle::PointingHand)
                                .text_size(px(11.5))
                                .text_color(p.subtext)
                                .hover(|s| s.text_color(p.text))
                                .on_click(move |_, w, cx| e_report(UiAction::OpenReport, w, cx))
                                .child("Report")
                        })),
                )
                .children(service.map(|(svc_color, svc_text)| {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(svc_color))
                        .child(div().text_size(px(11.0)).text_color(p.subtext).child(svc_text.to_owned()))
                })),
        );

    div()
        .w(px(SIDEBAR_WIDTH))
        .flex_shrink_0()
        .h_full()
        .bg(p.sidebar_bg)
        .border_r_1()
        .border_color(p.border)
        .flex()
        .flex_col()
        .child(header)
        .child(list)
        .child(footer)
}
