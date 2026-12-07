//! Network tab: master network toggle, Shared/Bridged mode, Hyper-V/restart prompt, and port forwards.

use crate::components::{
    BtnKind, DivWhenExt, card, card_header, clickable_btn, notice_banner, setting_row,
    text_field_box, toggle_switch,
};
use crate::model::{AppModel, MachineVm, UiAction};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{
    CursorStyle, Div, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

/// Renders the Network tab.
pub fn render_network(
    _model: &AppModel,
    m: &MachineVm,
    focus: FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let net = &m.network;
    let e_toggle_net = emit_clone();
    let e_hv = emit_clone();
    let e_restart = emit_clone();
    let e_proto = emit_clone();
    let e_add_fwd = emit_clone();
    let e_undo = emit_clone();
    let e_save = emit_clone();

    let mut mode_chips = div().flex().flex_wrap().items_center().gap(px(6.0));
    for (id, label) in &net.modes {
        let active = *id == net.selected_mode;
        let id_val = id.clone();
        let e_mode = emit_clone();
        let mut chip = div()
            .id(SharedString::from(format!("net-mode-{}", id)))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .border_1()
            .text_size(px(12.0))
            .when(active, |d| d.bg(p.accent_bg).border_color(p.accent).text_color(p.text))
            .when(!active, |d| d.bg(p.surface0).border_color(p.border).text_color(p.subtext))
            .child(label.clone());
        if net.can_edit && net.enabled {
            chip = chip
                .cursor(CursorStyle::PointingHand)
                .on_click(move |_, w, cx| e_mode(UiAction::SelectNetworkMode(id_val.clone()), w, cx));
        }
        mode_chips = mode_chips.child(chip);
    }

    let mut mode_card = card(p)
        .child(card_header("Networking", Some(&m.network_detail), p))
        .child(setting_row(
            "Network adapter",
            "Connect this virtual machine to virtual networking.",
            toggle_switch(
                "net-master-toggle",
                net.enabled,
                net.can_edit,
                p,
                move |_, w, cx| e_toggle_net(UiAction::ToggleNetworkEnabled, w, cx),
            )
            .into_any_element(),
            p,
        ))
        .child(mode_chips);

    if net.restart_pending {
        let note = net
            .hyper_v_note
            .as_deref()
            .unwrap_or("Hyper-V was enabled. Restart Windows to finish setting up bridged networking.");
        mode_card = mode_card
            .child(notice_banner(note, false, p))
            .child(clickable_btn("net-restart-win", "Restart Windows", BtnKind::Primary, true, p, move |_, w, cx| {
                e_restart(UiAction::RestartWindows, w, cx)
            }));
    } else if net.hyper_v_needed {
        let note = net
            .hyper_v_note
            .as_deref()
            .unwrap_or("Direct / bridged networking requires enabling the Hyper-V virtual switch.");
        mode_card = mode_card
            .child(notice_banner(note, false, p))
            .child(clickable_btn(
                "net-enable-hv",
                if net.hyper_v_busy { "Enabling Hyper-V..." } else { "Turn on Hyper-V" },
                BtnKind::Primary,
                !net.hyper_v_busy,
                p,
                move |_, w, cx| e_hv(UiAction::EnableHyperV, w, cx),
            ));
    }

    let mut fwd_list = div().w_full().flex().flex_col().gap(px(6.0));
    if net.forwards.is_empty() {
        fwd_list = fwd_list.child(
            div()
                .text_size(px(12.0))
                .text_color(p.muted)
                .child("No port forwards configured."),
        );
    } else {
        for fwd in &net.forwards {
            let fwd_id = fwd.id.clone();
            let e_rm = emit_clone();
            fwd_list = fwd_list.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(7.0))
                    .bg(p.surface0)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(p.text)
                            .child(format!(
                                "{}  Host :{}  →  Guest :{}",
                                fwd.protocol.to_uppercase(),
                                fwd.host_port,
                                fwd.guest_port
                            )),
                    )
                    .child(clickable_btn(
                        SharedString::from(format!("net-rm-{}", fwd.id)),
                        "Remove",
                        BtnKind::Ghost,
                        net.can_edit,
                        p,
                        move |_, w, cx| e_rm(UiAction::RemovePortForward(fwd_id.clone()), w, cx),
                    )),
            );
        }
    }

    let mut fwd_card = card(p)
        .child(card_header("Port Forwards", Some("Host → Guest"), p))
        .child(fwd_list)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(clickable_btn(
                    "net-proto",
                    &net.new_protocol.to_uppercase(),
                    BtnKind::Secondary,
                    net.can_edit,
                    p,
                    move |_, w, cx| e_proto(UiAction::CycleForwardProtocol, w, cx),
                ))
                .child(
                    div().w(px(110.0)).child(text_field_box(
                        "net-host-port",
                        TextFieldId::PortForwardHost,
                        &net.new_host_port,
                        "Host port",
                        focus,
                        p,
                        on_focus_field.clone(),
                    )),
                )
                .child(
                    div().w(px(110.0)).child(text_field_box(
                        "net-guest-port",
                        TextFieldId::PortForwardGuest,
                        &net.new_guest_port,
                        "Guest port",
                        focus,
                        p,
                        on_focus_field,
                    )),
                )
                .child(clickable_btn(
                    "net-add-fwd",
                    "Add Rule",
                    BtnKind::Secondary,
                    net.can_edit && !net.new_host_port.is_empty() && !net.new_guest_port.is_empty(),
                    p,
                    move |_, w, cx| e_add_fwd(UiAction::AddPortForward, w, cx),
                )),
        );

    if let Some(prob) = &net.forwards_problem {
        fwd_card = fwd_card.child(notice_banner(prob, true, p));
    }

    fwd_card = fwd_card.child(
        div()
            .w_full()
            .flex()
            .justify_end()
            .gap(px(8.0))
            .child(clickable_btn(
                "net-undo",
                "Undo",
                BtnKind::Secondary,
                net.dirty && net.can_edit && !net.saving,
                p,
                move |_, w, cx| e_undo(UiAction::UndoMachineSettings, w, cx),
            ))
            .child(clickable_btn(
                "net-save",
                if net.saving { "Saving..." } else { "Save Network" },
                BtnKind::Primary,
                net.dirty && net.can_edit && !net.saving,
                p,
                move |_, w, cx| e_save(UiAction::SaveNetwork, w, cx),
            )),
    );

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(mode_card)
        .child(fwd_card)
}
