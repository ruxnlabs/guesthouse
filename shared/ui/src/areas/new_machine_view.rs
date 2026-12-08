//! The New Machine and first run area, drawn: its modal. One shows at a time: a recipe's text, then
//! first-run setup (`new_machine_view/setup.rs`), then New Machine, whose first step is the kinds and
//! whose second the details (`new_machine_view/details.rs`).

mod details;
mod setup;

use super::PageCx;
use super::new_machine::{KindVm, NewMachineAction, NewMachineArea, NewMachineDialogVm, RecipeViewerVm};
use crate::components::{BtnKind, card_header, clickable_btn};
use crate::model::UiAction;
use gpui::{
    AnyElement, CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

const SHEET_WIDTH: f32 = 600.0;
const SHEET_HEIGHT: f32 = 680.0;
/// GTK's recipe dialog is narrower than New Machine, and sits inside it.
const VIEWER_SIZE: (f32, f32) = (540.0, 560.0);
const KIND_WIDTH: f32 = 266.0;

/// The area's modal, when one of its sections is open.
pub(crate) fn modal(area: &NewMachineArea, cx: &PageCx) -> Option<Div> {
    if let Some(step) = &area.setup {
        return Some(setup::page(step, cx));
    }
    let viewer = area.viewer.as_ref().map(|viewer| recipe_viewer(viewer, cx));
    let Some(dialog) = &area.dialog else { return viewer };
    let under = new_machine(dialog, cx);
    let Some(viewer) = viewer else { return Some(under) };
    // Over New Machine, as GTK's dialog is presented over it: the sheet dimmed under it.
    let over = div()
        .id("nm-viewer-over")
        .absolute()
        .inset_0()
        .rounded(px(14.0))
        .bg(cx.p.modal_scrim)
        .flex()
        .items_center()
        .justify_center()
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(viewer);
    Some(div().relative().child(under).child(over))
}

fn act(action: NewMachineAction) -> UiAction {
    UiAction::NewMachine(action)
}

/// A button that sends `action`, greyed unless `enabled`.
fn button(
    cx: &PageCx,
    id: impl Into<SharedString>,
    label: &str,
    kind: BtnKind,
    enabled: bool,
    action: NewMachineAction,
) -> Div {
    div().child(clickable_btn(id, label, kind, enabled, cx.p, cx.on(act(action))))
}

/// `button`, sending first the monitor the window is on: the new machine takes its refresh rate.
fn on_monitor_button(
    cx: &PageCx,
    id: &'static str,
    label: &str,
    kind: BtnKind,
    enabled: bool,
    action: NewMachineAction,
) -> Div {
    let emit = (cx.emit)();
    div().child(clickable_btn(id, label, kind, enabled, cx.p, move |_, window, app| {
        if let Some(display) = window.display(app) {
            let place = display.bounds();
            let at = |pixels: gpui::Pixels| f32::from(pixels).round() as i32;
            let bounds =
                [at(place.origin.x), at(place.origin.y), at(place.size.width), at(place.size.height)];
            let uuid = display.uuid().map(|uuid| uuid.to_string()).unwrap_or_default();
            emit(act(NewMachineAction::OnMonitor { uuid, bounds }), window, app);
        }
        emit(act(action.clone()), window, app);
    }))
}

/// Buttons side by side, for a row's end.
fn buttons(items: impl IntoIterator<Item = Div>) -> AnyElement {
    div().flex().items_center().gap(px(6.0)).children(items).into_any_element()
}

fn dim(text: &str, cx: &PageCx) -> Div {
    div().text_size(px(12.0)).text_color(cx.p.subtext).child(text.to_owned())
}

/// The sheet every page of the area is drawn on: a heading, what scrolls, and the buttons under it.
fn sheet(id: &'static str, heading: Div, body: Div, bar: Div, cx: &PageCx) -> Div {
    sized_sheet(id, (SHEET_WIDTH, SHEET_HEIGHT), heading, body, bar, cx)
}

fn sized_sheet(
    id: &'static str,
    (width, height): (f32, f32),
    heading: Div,
    body: Div,
    bar: Div,
    cx: &PageCx,
) -> Div {
    let p = cx.p;
    let scroll = div()
        .id(SharedString::from(format!("{id}-scroll")))
        .w_full()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .overflow_x_hidden()
        .pr(px(4.0))
        .child(body);
    let sheet = div()
        .id(id)
        .w(px(width))
        .h(px(height))
        .max_h_full()
        .rounded(px(14.0))
        .bg(p.modal_bg)
        .shadow_xl()
        .border_1()
        .border_color(p.border_strong)
        .p(px(20.0))
        .flex()
        .flex_col()
        .gap(px(12.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(heading)
        .child(scroll)
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .pt(px(10.0))
                .border_t_1()
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(bar),
        );
    div().child(sheet)
}

/// A page's heading: a small line over a large title, and what it means under it.
fn heading(over: Option<&str>, title: &str, under: &str, cx: &PageCx) -> Div {
    let mut column = div().flex_shrink_0().flex().flex_col().gap(px(4.0));
    if let Some(over) = over {
        column = column.child(div().text_size(px(12.0)).text_color(cx.p.muted).child(over.to_owned()));
    }
    column = column.child(
        div().text_size(px(20.0)).font_weight(FontWeight::BOLD).text_color(cx.p.text).child(title.to_owned()),
    );
    if !under.is_empty() {
        column = column.child(dim(under, cx));
    }
    column
}

/// The buttons under a page, at its right.
fn bar(items: impl IntoIterator<Item = Div>) -> Div {
    div().w_full().flex().justify_end().gap(px(8.0)).children(items)
}

/// A group of rows, as the GTK app's preference groups: a title and a line over a card.
fn group(title: Option<&str>, line: &str, rows: Vec<Div>, cx: &PageCx) -> Div {
    let mut column = div().w_full().flex().flex_col().gap(px(6.0));
    if let Some(title) = title {
        column = column.child(card_header(title, None, cx.p));
    }
    if !line.is_empty() {
        column = column.child(dim(line, cx));
    }
    let mut inner = div()
        .w_full()
        .rounded(px(12.0))
        .bg(cx.p.card_bg)
        .border_1()
        .border_color(cx.p.border)
        .px(px(16.0))
        .py(px(4.0))
        .flex()
        .flex_col();
    for (n, row) in rows.into_iter().enumerate() {
        // The first row has no line over it.
        inner = inner.child(if n == 0 { row.border_t_0() } else { row });
    }
    column.child(inner)
}

fn new_machine(dialog: &NewMachineDialogVm, cx: &PageCx) -> Div {
    if let Some(details) = &dialog.details {
        return details::page(dialog, details, cx);
    }
    let kinds = dialog.kinds.as_deref().unwrap_or_default();
    let mut grid = div().w_full().flex().flex_wrap().gap(px(10.0));
    for (n, kind) in kinds.iter().enumerate() {
        grid = grid.child(kind_card(n, kind, cx));
    }
    let cancel = button(cx, "nm-cancel", "Cancel", BtnKind::Secondary, true, NewMachineAction::Cancel);
    sheet(
        "nm-kinds",
        heading(None, "New Machine", "Choose what it will run.", cx),
        div().pt(px(6.0)).child(grid),
        bar([cancel]),
        cx,
    )
}

/// One choice of the first step: its name and one line, with a mark for a preview.
fn kind_card(n: usize, kind: &KindVm, cx: &PageCx) -> impl IntoElement {
    let p = cx.p;
    let mut top = div().flex().items_center().gap(px(6.0)).child(
        div()
            .text_size(px(14.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.text)
            .child(kind.title.clone()),
    );
    if kind.preview {
        top = top.child(
            div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(5.0))
                .bg(p.accent_bg)
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.accent)
                .child("Preview"),
        );
    }
    div()
        .id(SharedString::from(format!("nm-kind-{n}")))
        .w(px(KIND_WIDTH))
        .p(px(14.0))
        .rounded(px(12.0))
        .bg(p.card_bg)
        .border_1()
        .border_color(p.border)
        .flex()
        .flex_col()
        .gap(px(4.0))
        .cursor(CursorStyle::PointingHand)
        .hover(|style| style.border_color(p.accent))
        .on_click(cx.on(act(NewMachineAction::Pick(n))))
        .child(top)
        .child(dim(&kind.note, cx))
}

/// What a recipe will run, in full, with the script as it is; for one of the user's own, the question.
fn recipe_viewer(viewer: &RecipeViewerVm, cx: &PageCx) -> Div {
    let p = cx.p;
    let text = div()
        .w_full()
        .rounded(px(9.0))
        .bg(p.surface0)
        .border_1()
        .border_color(p.border)
        .p(px(12.0))
        .text_size(px(12.0))
        .font_family(crate::theme::monospace_family())
        .text_color(p.text)
        .child(viewer.text.clone());
    let mut items = Vec::new();
    match &viewer.yes {
        Some(yes) => {
            items.push(button(
                cx,
                "nm-view-no",
                "Cancel",
                BtnKind::Secondary,
                true,
                NewMachineAction::ViewerClose,
            ));
            items.push(button(cx, "nm-view-yes", yes, BtnKind::Primary, true, NewMachineAction::ViewerYes));
        }
        None => items.push(button(
            cx,
            "nm-view-close",
            "Close",
            BtnKind::Secondary,
            true,
            NewMachineAction::ViewerClose,
        )),
    }
    sized_sheet("nm-viewer", VIEWER_SIZE, heading(None, &viewer.title, "", cx), text, bar(items), cx)
}
