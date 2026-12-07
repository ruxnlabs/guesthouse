//! Overview tab showing the hero status card, 4 summary tiles, and live activity log.

use crate::components::{
    BtnKind, DivWhenExt, card, card_header, clickable_btn, notice_banner, pill_badge, setting_row,
};
use crate::model::{AppModel, MachineStatus, MachineVm, UiAction};
use crate::theme::{Palette, with_alpha};
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, MouseButton, ObjectFit,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledImage, div, img, px,
    rgba,
};

fn stat_tile(label: &str, value: &str, detail: &str, p: &Palette) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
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

/// Renders the Overview tab for the selected machine.
pub fn render_overview(
    _model: &AppModel,
    m: &MachineVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let hero = render_hero_preview(m, p, emit_clone);

    let grid = div()
        .w_full()
        .flex()
        .gap(px(10.0))
        .child(stat_tile("Graphics", &m.graphics_summary, &m.graphics_detail, p))
        .child(stat_tile("Compute", &m.compute_summary, &m.compute_detail, p))
        .child(stat_tile("Network", &m.network_summary, &m.network_detail, p))
        .child(stat_tile("Access", &m.access_summary, &m.access_detail, p));

    let e_console = emit_clone();
    let e_reconn = emit_clone();
    let e_close_con = emit_clone();
    let e_rdp = emit_clone();
    let e_signin = emit_clone();

    let console_ctrl = if m.console.open {
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(if m.console.ended {
                clickable_btn("ov-con-reconn", "Reconnect", BtnKind::Primary, true, p, move |_, w, cx| {
                    e_reconn(UiAction::ReconnectConsole, w, cx)
                })
            } else {
                clickable_btn("ov-con-show", "Show", BtnKind::Secondary, true, p, move |_, w, cx| {
                    e_console(UiAction::OpenConsole, w, cx)
                })
            })
            .child(clickable_btn("ov-con-close", "Close", BtnKind::Ghost, true, p, move |_, w, cx| {
                e_close_con(UiAction::CloseConsole, w, cx)
            }))
            .into_any_element()
    } else {
        clickable_btn(
            "ov-con-open",
            "Open Console",
            BtnKind::Secondary,
            m.console.can_open,
            p,
            move |_, w, cx| e_console(UiAction::OpenConsole, w, cx),
        )
        .into_any_element()
    };

    let console_sub = if m.console.open && !m.console.status.is_empty() {
        format!("{} · {}", m.console.status, m.console.about)
    } else {
        m.console.about.clone()
    };

    let mut connect_card = card(p)
        .child(card_header("Connect & Access", None, p))
        .child(setting_row("Console", &console_sub, console_ctrl, p));

    if m.is_windows {
        connect_card = connect_card.child(setting_row(
            "Remote Desktop",
            &m.rdp_note,
            clickable_btn(
                "ov-rdp",
                "Remote Desktop",
                BtnKind::Secondary,
                m.can_rdp,
                p,
                move |_, w, cx| e_rdp(UiAction::OpenRemoteDesktop, w, cx),
            )
            .into_any_element(),
            p,
        ));
    } else if !m.ssh_lines.is_empty() {
        for (idx, (heading, cmd)) in m.ssh_lines.iter().enumerate() {
            let cmd_copy = cmd.clone();
            let e_cp = emit_clone();
            connect_card = connect_card.child(setting_row(
                heading,
                cmd,
                clickable_btn(
                    SharedString::from(format!("ov-ssh-{idx}")),
                    "Copy",
                    BtnKind::Secondary,
                    true,
                    p,
                    move |_, w, cx| e_cp(UiAction::CopyText(cmd_copy.clone()), w, cx),
                )
                .into_any_element(),
                p,
            ));
        }
    }

    if let Some(creds) = &m.credentials {
        let user_cp = creds.user.clone();
        let pass_cp = creds.password.clone();
        let e_cu = emit_clone();
        let e_cp = emit_clone();
        connect_card = connect_card
            .child(setting_row(
                "Sign-in user",
                &creds.user,
                clickable_btn("ov-copy-user", "Copy", BtnKind::Secondary, true, p, move |_, w, cx| {
                    e_cu(UiAction::CopyText(user_cp.clone()), w, cx)
                })
                .into_any_element(),
                p,
            ))
            .child(setting_row(
                "Password",
                &creds.password,
                clickable_btn("ov-copy-pass", "Copy", BtnKind::Secondary, true, p, move |_, w, cx| {
                    e_cp(UiAction::CopyText(pass_cp.clone()), w, cx)
                })
                .into_any_element(),
                p,
            ));
    } else {
        connect_card = connect_card.child(setting_row(
            "User and password",
            "The guest administrator credentials generated for this machine.",
            clickable_btn("ov-show-creds", "Show", BtnKind::Secondary, true, p, move |_, w, cx| {
                e_signin(UiAction::ShowSignIn, w, cx)
            })
            .into_any_element(),
            p,
        ));
    }

    let mut log_body = div()
        .id("activity-log-scroll")
        .w_full()
        .min_w_0()
        .h(px(200.0))
        .overflow_y_scroll()
        .overflow_x_hidden()
        .rounded(px(8.0))
        .bg(gpui::rgba(0x050507cc))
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
        for line in &m.activity_lines {
            log_body = log_body.child(
                div()
                    .flex_shrink_0()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .text_size(px(12.0))
                    .text_color(p.text)
                    .child(line.clone()),
            );
        }
    }

    let e_watch = emit_clone();
    let mut act_right = div().flex().items_center().gap(px(8.0));
    if m.log_problem_count > 0 {
        let lbl = if m.log_problem_count == 1 {
            "1 problem".to_owned()
        } else {
            format!("{} problems", m.log_problem_count)
        };
        act_right = act_right.child(pill_badge(&lbl, p.red, p.red_bg, true));
    }
    if m.can_watch_again {
        act_right = act_right.child(clickable_btn(
            "ov-watch-again",
            "Watch Again",
            BtnKind::Secondary,
            true,
            p,
            move |_, w, cx| e_watch(UiAction::WatchAgainLog, w, cx),
        ));
    } else {
        act_right = act_right.child(
            div()
                .text_size(px(11.0))
                .text_color(p.muted)
                .child("Live session state"),
        );
    }

    let activity = card(p)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child("Activity Log"),
                )
                .child(act_right),
        )
        .child(log_body);

    let mut col = div().w_full().min_w_0().flex().flex_col().gap(px(12.0));
    if let Some(banner) = &m.needs_restart_banner {
        col = col.child(notice_banner(banner, false, p));
    }
    col.child(hero).child(grid).child(connect_card).child(activity)
}

fn render_hero_preview(
    m: &MachineVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let name_stop = m.name.clone();
    let name_start = m.name.clone();
    let name_screen = m.name.clone();
    let name_card = m.name.clone();
    let name_cancel = m.name.clone();
    let e_stop = emit_clone();
    let e_start = emit_clone();
    let e_screen = emit_clone();
    let e_card = emit_clone();
    let e_cancel = emit_clone();

    if m.status.is_active() {
        let preview_fg = rgba(0xf2f4f8ff);
        let preview_sub = rgba(0xb8bcc8ff);
        let glass_win = rgba(0x161824d8);
        let glass_bar = rgba(0x0d0f18e8);
        let glass_border = rgba(0xffffff22);
        let desktop_body = if m.is_windows {
            div()
                .flex_1()
                .w_full()
                .px(px(18.0))
                .py(px(8.0))
                .flex()
                .flex_col()
                .justify_between()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_start()
                        .gap(px(12.0))
                        .child(
                            div()
                                .w(px(240.0))
                                .rounded(px(8.0))
                                .bg(glass_win)
                                .border_1()
                                .border_color(glass_border)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h(px(20.0))
                                        .px(px(8.0))
                                        .bg(glass_bar)
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(p.green))
                                        .child(div().text_size(px(10.0)).text_color(preview_sub).child("GPU-PV Display")),
                                )
                                .child(
                                    div()
                                        .p(px(10.0))
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.0))
                                        .child(div().text_size(px(11.5)).font_weight(FontWeight::SEMIBOLD).text_color(preview_fg).child(m.graphics_summary.clone()))
                                        .child(div().text_size(px(10.5)).text_color(preview_sub).child(m.graphics_detail.clone())),
                                ),
                        )
                        .child(
                            div()
                                .w(px(210.0))
                                .rounded(px(8.0))
                                .bg(glass_win)
                                .border_1()
                                .border_color(glass_border)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h(px(20.0))
                                        .px(px(8.0))
                                        .bg(glass_bar)
                                        .flex()
                                        .items_center()
                                        .child(div().text_size(px(10.0)).text_color(preview_sub).child("Session")),
                                )
                                .child(
                                    div()
                                        .p(px(10.0))
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.0))
                                        .child(div().text_size(px(11.5)).font_weight(FontWeight::SEMIBOLD).text_color(preview_fg).child(m.compute_summary.clone()))
                                        .child(div().text_size(px(10.5)).text_color(preview_sub).child(m.network_detail.clone())),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .h(px(16.0))
                                .px(px(12.0))
                                .rounded_full()
                                .bg(rgba(0x11121acc))
                                .border_1()
                                .border_color(glass_border)
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(div().w(px(8.0)).h(px(8.0)).rounded(px(2.0)).bg(p.accent))
                                .child(div().w(px(8.0)).h(px(8.0)).rounded(px(2.0)).bg(rgba(0xffffff44)))
                                .child(div().w(px(8.0)).h(px(8.0)).rounded(px(2.0)).bg(rgba(0xffffff44))),
                        ),
                )
        } else {
            div()
                .flex_1()
                .w_full()
                .px(px(18.0))
                .py(px(8.0))
                .flex()
                .items_center()
                .child(
                    div()
                        .w(px(320.0))
                        .rounded(px(8.0))
                        .bg(glass_win)
                        .border_1()
                        .border_color(glass_border)
                        .overflow_hidden()
                        .child(
                            div()
                                .h(px(20.0))
                                .px(px(8.0))
                                .bg(glass_bar)
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(p.green))
                                .child(div().text_size(px(10.0)).text_color(preview_sub).child(format!("{} — Desktop", m.name))),
                        )
                        .child(
                            div()
                                .p(px(10.0))
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(div().text_size(px(11.5)).font_weight(FontWeight::SEMIBOLD).text_color(preview_fg).child(m.system_label.clone()))
                                .child(div().text_size(px(10.5)).text_color(preview_sub).child(format!("{} · {}", m.graphics_summary, m.compute_summary))),
                        ),
                )
        };

        let top_bar = {
            let mut left = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(pill_badge(&m.status.label(), p.green, rgba(0x111820dd), true));
            if let Some(age) = &m.preview_age {
                left = left.child(
                    div()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded_full()
                        .bg(rgba(0x11111bcc))
                        .border_1()
                        .border_color(glass_border)
                        .text_size(px(10.5))
                        .text_color(preview_sub)
                        .child(age.clone()),
                );
            }
            div()
                .w_full()
                .px(px(16.0))
                .pt(px(12.0))
                .flex()
                .items_center()
                .justify_between()
                .child(left)
                .when(m.can_screen, |d| {
                    d.child(
                        div()
                            .px(px(9.0))
                            .py(px(3.5))
                            .rounded_full()
                            .bg(rgba(0x11111bcc))
                            .border_1()
                            .border_color(glass_border)
                            .text_size(px(11.0))
                            .text_color(preview_fg)
                            .child("Click to open screen ↗"),
                    )
                })
        };

        let btns = div()
            .id("ov-hero-btns")
            .flex()
            .items_center()
            .gap(px(8.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .when(m.can_stop, |d| {
                d.child(clickable_btn("ov-stop", &m.stop_label, BtnKind::Secondary, true, p, move |_, w, cx| {
                    e_stop(UiAction::StopMachine(name_stop.clone()), w, cx)
                }))
            })
            .child(clickable_btn(
                "ov-open-screen",
                "Open Screen",
                BtnKind::Primary,
                m.can_screen,
                p,
                move |_, w, cx| e_screen(UiAction::OpenScreen(name_screen.clone()), w, cx),
            ));

        let bottom_bar = div()
            .w_full()
            .bg(rgba(0x08090fe6))
            .border_t_1()
            .border_color(glass_border)
            .px(px(16.0))
            .py(px(11.0))
            .flex()
            .items_end()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.5))
                    .child(div().text_size(px(22.0)).font_weight(FontWeight::BOLD).text_color(preview_fg).child(m.name.clone()))
                    .child(div().text_size(px(12.5)).text_color(preview_sub).child(format!("{} · {}", m.system_label, m.graphics_summary))),
            )
            .child(btns);

        let mut card_box = div()
            .id("hero-preview-card")
            .relative()
            .w_full()
            .h(px(244.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(p.border_strong)
            .overflow_hidden()
            .bg(if m.preview_image.is_some() {
                rgba(0x050608ff)
            } else if m.is_windows {
                rgba(0x0b1020ff)
            } else {
                rgba(0x0d1720ff)
            })
            .when(m.can_screen, |d| {
                d.cursor(CursorStyle::PointingHand)
                    .on_click(move |_, w, cx| e_card(UiAction::OpenScreen(name_card.clone()), w, cx))
            });

        if let Some(preview) = &m.preview_image {
            card_box = card_box
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(rgba(0x050608ff))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(img(preview.clone()).size_full().object_fit(ObjectFit::Contain)),
                )
                .child(
                    div()
                        .relative()
                        .size_full()
                        .flex()
                        .flex_col()
                        .justify_between()
                        .child(top_bar)
                        .child(bottom_bar),
                );
        } else {
            card_box = card_box.child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .justify_between()
                    .child(top_bar)
                    .child(desktop_body)
                    .child(bottom_bar),
            );
        }
        return div().child(card_box);
    }

    if let MachineStatus::Installing { percent, label } = &m.status {
        let pct = percent.unwrap_or(20).clamp(4, 100);
        let step = m.install_step.clone().unwrap_or_else(|| label.clone());
        return card(p)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(pill_badge(&m.status.label(), p.amber, p.amber_bg, true))
                    .when(m.can_cancel_install, |d| {
                        d.child(clickable_btn("ov-cancel-install", "Cancel Install", BtnKind::Danger, true, p, move |_, w, cx| {
                            e_cancel(UiAction::CancelInstall(name_cancel.clone()), w, cx)
                        }))
                    }),
            )
            .child(
                div()
                    .rounded(px(8.0))
                    .bg(p.surface0)
                    .p(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(step))
                    .child(
                        div()
                            .w_full()
                            .h(px(6.0))
                            .rounded_full()
                            .bg(p.surface1)
                            .overflow_hidden()
                            .child(div().h_full().w(gpui::relative(f32::from(pct) / 100.0)).bg(p.accent)),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_end()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(22.0)).font_weight(FontWeight::BOLD).text_color(p.text).child(m.name.clone()))
                            .child(div().text_size(px(12.5)).text_color(p.subtext).child(format!("{} · {}", m.system_label, m.graphics_summary))),
                    ),
            );
    }

    let status_fg = if m.status.is_busy_or_warning() { p.amber } else { p.muted };
    let status_bg = if m.status.is_busy_or_warning() { p.amber_bg } else { p.surface0 };
    let hero_btn = if m.can_stop {
        clickable_btn("ov-stop", &m.stop_label, BtnKind::Secondary, true, p, move |_, w, cx| {
            e_stop(UiAction::StopMachine(name_stop.clone()), w, cx)
        })
    } else {
        clickable_btn("ov-start", "Start Machine", BtnKind::Primary, m.can_start, p, move |_, w, cx| {
            e_start(UiAction::StartMachine(name_start.clone()), w, cx)
        })
    };

    card(p)
        .child(
            div()
                .w_full()
                .h(px(74.0))
                .rounded(px(9.0))
                .bg(with_alpha(if p.is_dark { 0x050507 } else { 0xdce0e8 }, 0.65))
                .border_1()
                .border_color(p.border)
                .px(px(14.0))
                .flex()
                .items_center()
                .justify_between()
                .child(pill_badge(&m.status.label(), status_fg, status_bg, false))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(p.muted)
                        .child("Start this machine to open its screen preview"),
                ),
        )
        .child(
            div()
                .w_full()
                .pt(px(4.0))
                .flex()
                .items_end()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(div().text_size(px(22.0)).font_weight(FontWeight::BOLD).text_color(p.text).child(m.name.clone()))
                        .child(div().text_size(px(12.5)).text_color(p.subtext).child(format!("{} · {}", m.system_label, m.graphics_summary))),
                )
                .child(hero_btn),
        )
}
