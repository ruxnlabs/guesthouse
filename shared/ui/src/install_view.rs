//! Full-pane in-machine install view (progress steps, failure recovery choices, and ready sign-in).

use crate::areas::dialogs::{DialogsAction, MacUiAction};
use crate::components::{BtnKind, DivWhenExt, card, clickable_btn, pill_badge, setting_row};
use crate::model::{InstallProgressPhase, InstallProgressVm, MachineVm, UiAction};
use crate::theme::Palette;
use gpui::{Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString, Styled, div, px};

fn mac_act(action: MacUiAction) -> UiAction {
    UiAction::Dialogs(DialogsAction::Mac(action))
}

/// Renders the in-machine install progress, failure recovery, or post-install ready view.
pub fn render_install_view(
    m: &MachineVm,
    install: &InstallProgressVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let mut root = div().w_full().max_w(px(760.0)).mx_auto().flex().flex_col().gap(px(14.0));

    match &install.phase {
        InstallProgressPhase::Running => {
            let pct = install.percent.unwrap_or(15).clamp(4, 100);
            let mut header_btns = div().flex().items_center().gap(px(8.0));
            if install.can_watch_screen {
                let id = m.key().to_owned();
                let e_watch = emit_clone();
                header_btns = header_btns.child(clickable_btn(
                    "inst-watch-screen",
                    "Watch It Install",
                    BtnKind::Secondary,
                    true,
                    p,
                    move |_, w, cx| e_watch(UiAction::OpenScreen(id.clone()), w, cx),
                ));
            }
            if install.can_cancel {
                let id = m.key().to_owned();
                let e_cancel = emit_clone();
                header_btns = header_btns.child(clickable_btn(
                    "inst-cancel",
                    "Cancel Install",
                    BtnKind::Danger,
                    true,
                    p,
                    move |_, w, cx| e_cancel(UiAction::CancelInstall(id.clone()), w, cx),
                ));
            }
            root = root.child(
                card(p)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_size(px(20.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(p.text)
                                            .child(install.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(p.subtext)
                                            .child(install.subtitle.clone()),
                                    ),
                            )
                            .child(header_btns),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(7.0))
                            .rounded_full()
                            .bg(p.surface1)
                            .overflow_hidden()
                            .child(div().h_full().w(gpui::relative(f32::from(pct) / 100.0)).bg(p.accent)),
                    ),
            );
        }
        InstallProgressPhase::Failed { code, choices } => {
            let mut actions_row = div().flex().flex_wrap().items_center().gap(px(8.0));
            for (idx, (choice_id, label)) in choices.iter().enumerate() {
                let cid = choice_id.clone();
                let e = emit_clone();
                actions_row = actions_row.child(clickable_btn(
                    SharedString::from(format!("inst-fail-{idx}")),
                    label,
                    if idx == 0 { BtnKind::Primary } else { BtnKind::Secondary },
                    true,
                    p,
                    move |_, w, cx| e(mac_act(MacUiAction::InstallChoice(cid.clone())), w, cx),
                ));
            }
            let mut fail_card = card(p)
                .child(pill_badge("Install Failed", p.red, p.red_bg, true))
                .child(
                    div()
                        .text_size(px(20.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text)
                        .child(install.title.clone()),
                )
                .child(div().text_size(px(13.0)).text_color(p.subtext).child(install.subtitle.clone()));
            if let Some(code) = code {
                fail_card = fail_card
                    .child(div().text_size(px(11.5)).text_color(p.muted).child(format!("Error {code}")));
            }
            root = root.child(fail_card.child(actions_row));
        }
        InstallProgressPhase::Done { account, password, test_mode_note } => {
            let id = m.key().to_owned();
            let e_open = emit_clone();
            let e_done = emit_clone();
            let e_user = emit_clone();
            let e_pass = emit_clone();
            let user_copy = account.clone();
            let pass_copy = password.clone().unwrap_or_default();

            let mut ready = card(p)
                .child(pill_badge("Ready", p.green, p.green_bg, true))
                .child(
                    div()
                        .text_size(px(22.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text)
                        .child(install.title.clone()),
                )
                .child(div().text_size(px(13.0)).text_color(p.subtext).child(install.subtitle.clone()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(clickable_btn(
                            "inst-open-screen",
                            "Open Screen",
                            BtnKind::Primary,
                            true,
                            p,
                            move |_, w, cx| {
                                e_open(UiAction::OpenScreen(id.clone()), w, cx);
                                e_open(mac_act(MacUiAction::MarkInstallSeen), w, cx);
                            },
                        ))
                        .child(clickable_btn(
                            "inst-show-machine",
                            "Show the Machine",
                            BtnKind::Secondary,
                            true,
                            p,
                            move |_, w, cx| e_done(mac_act(MacUiAction::MarkInstallSeen), w, cx),
                        )),
                );

            if !account.is_empty() {
                ready = ready.child(setting_row(
                    "Account",
                    account,
                    clickable_btn("inst-copy-user", "Copy", BtnKind::Secondary, true, p, move |_, w, cx| {
                        e_user(UiAction::CopyText(user_copy.clone()), w, cx)
                    })
                    .into_any_element(),
                    p,
                ));
            }
            if !pass_copy.is_empty() {
                ready = ready.child(setting_row(
                    "Password",
                    "Stored in your Keychain",
                    clickable_btn("inst-copy-pass", "Copy", BtnKind::Secondary, true, p, move |_, w, cx| {
                        e_pass(UiAction::CopyText(pass_copy.clone()), w, cx)
                    })
                    .into_any_element(),
                    p,
                ));
            }
            if *test_mode_note {
                ready = ready.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted)
                        .child("This copy of Windows runs in test mode so it can load the Guesthouse graphics driver. Windows says \"Test Mode\" in the corner of its desktop."),
                );
            }
            root = root.child(ready);
            return root;
        }
    }

    if !install.steps.is_empty() {
        let mut steps_card = card(p);
        for (i, step) in install.steps.iter().enumerate() {
            let (badge, fg, bg) = match step.state.as_str() {
                "done" => ("Done", p.green, p.green_bg),
                "active" => ("Active", p.accent, p.accent_bg),
                "failed" => ("Failed", p.red, p.red_bg),
                _ => ("Waiting", p.muted, p.surface0),
            };
            steps_card = steps_card.child(
                div()
                    .id(SharedString::from(format!("inst-step-{i}")))
                    .w_full()
                    .py(px(4.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(13.0)).text_color(p.text).child(step.label.clone()))
                            .when(!step.detail.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(p.subtext)
                                        .child(step.detail.clone()),
                                )
                            }),
                    )
                    .child(pill_badge(badge, fg, bg, step.state == "active")),
            );
        }
        root = root.child(steps_card);
    }

    root
}
