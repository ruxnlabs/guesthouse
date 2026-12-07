//! Overview tab showing theme/backdrop strip, hero card, 4 summary tiles, and activity log.

use crate::components::{
    BtnKind, DivWhenExt, card, card_header, clickable_btn, notice_banner, pill_badge, setting_row,
    toggle_switch,
};
use crate::model::{AppModel, MachineVm, UiAction};
use crate::theme::{AccentColor, BackdropMode, Palette, ThemeFlavor};
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

fn stat_tile(label: &str, value: &str, detail: &str, p: &Palette) -> Div {
    div()
        .flex_1()
        .rounded(px(10.0))
        .bg(p.card_bg)
        .border_1()
        .border_color(p.border)
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(p.muted)
                .child(label.to_string()),
        )
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(value.to_string()),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(p.subtext)
                .child(detail.to_string()),
        )
}

fn theme_bar(
    model: &AppModel,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let mut flavors = div().flex().items_center().gap(px(4.0)).child(
        div()
            .text_size(px(11.0))
            .text_color(p.muted)
            .mr(px(4.0))
            .child("Theme"),
    );
    for flavor in [
        ThemeFlavor::Mocha,
        ThemeFlavor::Macchiato,
        ThemeFlavor::Latte,
        ThemeFlavor::System,
    ] {
        let active = model.theme == flavor;
        let e = emit_clone();
        flavors = flavors.child(
            div()
                .id(SharedString::from(format!("ov-th-{}", flavor.label())))
                .px(px(9.0))
                .py(px(3.5))
                .rounded(px(6.0))
                .cursor(CursorStyle::PointingHand)
                .border_1()
                .text_size(px(11.5))
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                .when(active, |d| {
                    d.bg(p.accent_bg).border_color(p.accent).text_color(p.text)
                })
                .when(!active, |d| {
                    d.border_color(gpui::rgba(0x00000000))
                        .text_color(p.subtext)
                        .hover(|s| s.bg(p.hover_bg).text_color(p.text))
                })
                .on_click(move |_, w, cx| e(UiAction::SetTheme(flavor), w, cx))
                .child(flavor.label()),
        );
    }

    let mut accents = div().flex().items_center().gap(px(4.0)).child(
        div()
            .text_size(px(11.0))
            .text_color(p.muted)
            .mr(px(4.0))
            .child("Accent"),
    );
    for accent in [AccentColor::Blue, AccentColor::Mauve, AccentColor::Lavender] {
        let active = model.accent == accent;
        let e = emit_clone();
        accents = accents.child(
            div()
                .id(SharedString::from(format!("ov-ac-{}", accent.label())))
                .px(px(9.0))
                .py(px(3.5))
                .rounded(px(6.0))
                .cursor(CursorStyle::PointingHand)
                .border_1()
                .text_size(px(11.5))
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                .when(active, |d| {
                    d.bg(p.accent_bg).border_color(p.accent).text_color(p.text)
                })
                .when(!active, |d| {
                    d.border_color(gpui::rgba(0x00000000))
                        .text_color(p.subtext)
                        .hover(|s| s.bg(p.hover_bg).text_color(p.text))
                })
                .on_click(move |_, w, cx| e(UiAction::SetAccent(accent), w, cx))
                .child(accent.label()),
        );
    }

    let mut backdrops = div().flex().items_center().gap(px(4.0)).child(
        div()
            .text_size(px(11.0))
            .text_color(p.muted)
            .mr(px(4.0))
            .child("Backdrop"),
    );
    for mode in [
        BackdropMode::FrostedGlass,
        BackdropMode::Subtle,
        BackdropMode::Solid,
    ] {
        let active = model.backdrop == mode;
        let e = emit_clone();
        backdrops = backdrops.child(
            div()
                .id(SharedString::from(format!("ov-bd-{}", mode.label())))
                .px(px(9.0))
                .py(px(3.5))
                .rounded(px(6.0))
                .cursor(CursorStyle::PointingHand)
                .border_1()
                .text_size(px(11.5))
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                .when(active, |d| {
                    d.bg(p.accent_bg).border_color(p.accent).text_color(p.text)
                })
                .when(!active, |d| {
                    d.border_color(gpui::rgba(0x00000000))
                        .text_color(p.subtext)
                        .hover(|s| s.bg(p.hover_bg).text_color(p.text))
                })
                .on_click(move |_, w, cx| e(UiAction::SetBackdrop(mode), w, cx))
                .child(mode.label()),
        );
    }

    div()
        .w_full()
        .rounded(px(10.0))
        .bg(p.card_bg)
        .border_1()
        .border_color(p.border)
        .px(px(14.0))
        .py(px(8.0))
        .flex()
        .items_center()
        .justify_between()
        .child(flavors)
        .child(accents)
        .child(backdrops)
}

/// Renders the Overview tab for the selected machine.
pub fn render_overview(
    model: &AppModel,
    m: &MachineVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let status_fg = if m.status.is_active() {
        p.green
    } else if m.status.is_busy_or_warning() {
        p.amber
    } else {
        p.muted
    };
    let status_bg = if m.status.is_active() {
        p.green_bg
    } else if m.status.is_busy_or_warning() {
        p.amber_bg
    } else {
        p.surface0
    };

    let name_stop = m.name.clone();
    let name_start = m.name.clone();
    let name_auto = m.name.clone();
    let name_cancel = m.name.clone();
    let e_hero = emit_clone();
    let e_auto = emit_clone();
    let e_cancel = emit_clone();

    let hero_btn = if m.can_stop {
        clickable_btn("ov-stop", &m.stop_label, BtnKind::Primary, true, p, move |_, w, cx| {
            e_hero(UiAction::StopMachine(name_stop.clone()), w, cx)
        })
    } else {
        clickable_btn(
            "ov-start",
            "Start Machine",
            BtnKind::Primary,
            m.can_start,
            p,
            move |_, w, cx| e_hero(UiAction::StartMachine(name_start.clone()), w, cx),
        )
    };

    let hero = card(p)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(pill_badge(&m.status.label(), status_fg, status_bg, true))
                .when(m.can_cancel_install, |d| {
                    d.child(clickable_btn(
                        "ov-cancel-install",
                        "Cancel Install",
                        BtnKind::Danger,
                        true,
                        p,
                        move |_, w, cx| e_cancel(UiAction::CancelInstall(name_cancel.clone()), w, cx),
                    ))
                }),
        )
        .when(m.install_step.is_some(), |d| {
            let step = m.install_step.clone().unwrap_or_default();
            let detail = m.install_detail.clone().unwrap_or_default();
            d.child(
                div()
                    .rounded(px(8.0))
                    .bg(p.surface0)
                    .p(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child(step),
                    )
                    .when(!detail.is_empty(), |col| {
                        col.child(div().text_size(px(11.5)).text_color(p.subtext).child(detail))
                    }),
            )
        })
        .child(
            div()
                .w_full()
                .pt(px(8.0))
                .flex()
                .items_end()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(24.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.text)
                                .child(m.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(p.subtext)
                                .child(format!("{} · {}", m.system_label, m.graphics_summary)),
                        ),
                )
                .child(hero_btn),
        )
        .child(setting_row(
            "Start automatically with Windows",
            "Launch this machine in the background when Guesthouse starts.",
            toggle_switch(
                "ov-autostart",
                m.autostart,
                true,
                p,
                move |_, w, cx| e_auto(UiAction::ToggleMachineAutostart(name_auto.clone()), w, cx),
            )
            .into_any_element(),
            p,
        ));

    let grid = div()
        .w_full()
        .flex()
        .gap(px(10.0))
        .child(stat_tile("Graphics", &m.graphics_summary, &m.graphics_detail, p))
        .child(stat_tile("Compute", &m.compute_summary, &m.compute_detail, p))
        .child(stat_tile("Network", &m.network_summary, &m.network_detail, p))
        .child(stat_tile("Access", &m.access_summary, &m.access_detail, p));

    let mut log_body = div()
        .w_full()
        .rounded(px(8.0))
        .bg(gpui::rgba(0x090a10cc))
        .border_1()
        .border_color(p.border)
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(4.0));

    if m.activity_lines.is_empty() {
        log_body = log_body.child(
            div()
                .text_size(px(12.0))
                .text_color(p.muted)
                .child("No recent machine activity yet."),
        );
    } else {
        for line in m.activity_lines.iter().take(6) {
            log_body = log_body.child(
                div()
                    .text_size(px(12.0))
                    .text_color(p.text)
                    .child(line.clone()),
            );
        }
    }

    let activity = card(p)
        .child(card_header("Activity Log", Some("Live session state"), p))
        .child(log_body);

    let mut col = div().w_full().flex().flex_col().gap(px(12.0));
    if let Some(banner) = &m.needs_restart_banner {
        col = col.child(notice_banner(banner, false, p));
    }
    col.child(theme_bar(model, p, emit_clone))
        .child(hero)
        .child(grid)
        .child(activity)
}
