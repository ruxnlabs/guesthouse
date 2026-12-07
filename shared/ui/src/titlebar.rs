//! Unified draggable 44px titlebar with tabs, search trigger, machine actions, and caption buttons.

use crate::components::{BtnKind, DivWhenExt, clickable_btn};
use crate::model::{AppModel, TabId, UiAction};
use crate::theme::Palette;
use gpui::{
    ClickEvent, CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, WindowControlArea, div, px,
};

const SIDEBAR_WIDTH: f32 = 244.0;
const TITLEBAR_HEIGHT: f32 = 44.0;

fn win_caption_btn(
    id: &'static str,
    label: &'static str,
    area: WindowControlArea,
    is_close: bool,
    p: &Palette,
    on_click: impl Fn(&ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    let hover_bg = if is_close { p.red } else { p.hover_bg };
    let hover_fg = if is_close { p.on_accent } else { p.text };

    div()
        .id(id)
        .window_control_area(area)
        .w(px(36.0))
        .h(px(TITLEBAR_HEIGHT - 1.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor(CursorStyle::PointingHand)
        .text_size(px(12.0))
        .text_color(p.subtext)
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .on_click(on_click)
        .child(label)
}

/// Builds the full-width top titlebar without creating an unfilled acrylic seam.
pub fn render_titlebar(
    model: &AppModel,
    p: &Palette,
    emit: &impl Fn(UiAction, &mut gpui::Window, &mut gpui::App),
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let current = model.current_machine();
    let e_toggle = emit_clone();
    let e_min = emit_clone();
    let e_max = emit_clone();
    let e_close = emit_clone();
    let e_search = emit_clone();
    let e_more = emit_clone();

    let mut left_pane = div()
        .h_full()
        .bg(if model.sidebar_open { p.sidebar_bg } else { p.main_bg })
        .border_b_1()
        .border_color(p.border)
        .px(px(12.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .window_control_area(WindowControlArea::Drag)
        .when(model.sidebar_open, |d| d.w(px(SIDEBAR_WIDTH)).flex_shrink_0().border_r_1())
        .child(
            div()
                .id("toggle-sidebar")
                .w(px(26.0))
                .h(px(26.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor(CursorStyle::PointingHand)
                .text_size(px(13.0))
                .text_color(p.subtext)
                .hover(|s| s.bg(p.hover_bg).text_color(p.text))
                .on_click(move |_, w, cx| e_toggle(UiAction::ToggleSidebar, w, cx))
                .child("◧"),
        )
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child("Guesthouse"),
        );

    if !model.title_version.is_empty() {
        left_pane = left_pane.child(
            div()
                .px(px(6.0))
                .py(px(1.5))
                .rounded(px(5.0))
                .bg(p.surface0)
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.subtext)
                .child(model.title_version.clone()),
        );
    }

    let mut tabs_strip = div()
        .h(px(30.0))
        .p(px(3.0))
        .rounded(px(8.0))
        .bg(p.surface0)
        .border_1()
        .border_color(p.border)
        .flex()
        .items_center()
        .gap(px(2.0));

    for tab in TabId::ALL {
        let active = model.active_tab == tab;
        let e_tab = emit_clone();
        tabs_strip = tabs_strip.child(
            div()
                .id(SharedString::from(format!("tab-{}", tab.label())))
                .h(px(22.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .cursor(CursorStyle::PointingHand)
                .text_size(px(12.0))
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .when(active, |d| d.bg(p.card_bg).text_color(p.text))
                .when(!active, |d| {
                    d.text_color(p.subtext)
                        .hover(|s| s.bg(p.hover_bg).text_color(p.text))
                })
                .on_click(move |_, w, cx| e_tab(UiAction::SelectTab(tab), w, cx))
                .child(tab.label()),
        );
    }

    let search_pill = div()
        .id("ctrl-k-pill")
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(7.0))
        .bg(p.surface0)
        .border_1()
        .border_color(p.border)
        .cursor(CursorStyle::PointingHand)
        .flex()
        .items_center()
        .gap(px(8.0))
        .hover(|s| s.opacity(0.9))
        .on_click(move |_, w, cx| e_search(UiAction::OpenPalette, w, cx))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(p.subtext)
                .child("Search"),
        )
        .child(
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(p.card_bg)
                .text_size(px(10.5))
                .text_color(p.muted)
                .child("Ctrl+K"),
        );

    let mut right_actions = div().flex().items_center().gap(px(6.0)).child(search_pill);
    if let Some(m) = current {
        let name_stop = m.name.clone();
        let name_start = m.name.clone();
        let name_screen = m.name.clone();
        let e_power = emit_clone();
        let e_screen = emit_clone();

        if m.can_stop {
            right_actions = right_actions.child(clickable_btn(
                "tb-stop",
                &m.stop_label,
                BtnKind::Secondary,
                true,
                p,
                move |_, w, cx| e_power(UiAction::StopMachine(name_stop.clone()), w, cx),
            ));
        } else {
            right_actions = right_actions.child(clickable_btn(
                "tb-start",
                "Start",
                BtnKind::Secondary,
                m.can_start,
                p,
                move |_, w, cx| e_power(UiAction::StartMachine(name_start.clone()), w, cx),
            ));
        }

        right_actions = right_actions.child(clickable_btn(
            "tb-screen",
            "Open Screen",
            BtnKind::Primary,
            m.can_screen,
            p,
            move |_, w, cx| e_screen(UiAction::OpenScreen(name_screen.clone()), w, cx),
        ));

        right_actions = right_actions.child(
            div()
                .id("tb-more")
                .w(px(28.0))
                .h(px(28.0))
                .rounded(px(7.0))
                .bg(if model.more_menu_open { p.surface1 } else { p.surface0 })
                .border_1()
                .border_color(p.border)
                .cursor(CursorStyle::PointingHand)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(p.text)
                .on_click(move |_, w, cx| e_more(UiAction::ToggleMoreMenu, w, cx))
                .child("···"),
        );
    }

    let _ = emit;

    let caption_group = div()
        .flex()
        .items_center()
        .ml(px(6.0))
        .child(win_caption_btn(
            "win-min",
            "—",
            WindowControlArea::Min,
            false,
            p,
            move |_, w, cx| e_min(UiAction::MinimizeWindow, w, cx),
        ))
        .child(win_caption_btn(
            "win-max",
            "□",
            WindowControlArea::Max,
            false,
            p,
            move |_, w, cx| e_max(UiAction::MaximizeOrRestoreWindow, w, cx),
        ))
        .child(win_caption_btn(
            "win-close",
            "×",
            WindowControlArea::Close,
            true,
            p,
            move |_, w, cx| e_close(UiAction::CloseWindow, w, cx),
        ));

    let main_pane = div()
        .flex_1()
        .min_w_0()
        .h_full()
        .bg(p.main_bg)
        .border_b_1()
        .border_color(p.border)
        .pl(px(14.0))
        .flex()
        .items_center()
        .justify_between()
        .window_control_area(WindowControlArea::Drag)
        .child(tabs_strip)
        .child(
            div()
                .flex()
                .items_center()
                .child(right_actions)
                .child(caption_group),
        );

    div()
        .w_full()
        .h(px(TITLEBAR_HEIGHT))
        .flex()
        .items_center()
        .child(left_pane)
        .child(main_pane)
}
