//! Sharing tab: Remote View pairing/device permissions and MCP access.

use crate::components::{
    BtnKind, card, card_header, clickable_btn, notice_banner, pill_badge, setting_row,
    toggle_switch,
};
use crate::model::{MachineVm, UiAction};
use crate::theme::Palette;
use gpui::{Div, FontWeight, IntoElement, ParentElement, SharedString, Styled, div, px};

/// Renders the Sharing tab (Remote View pairing + per-device permissions + MCP access).
pub fn render_sharing(
    m: &MachineVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let sh = &m.sharing;
    let name_rv = m.name.clone();
    let name_pin = m.name.clone();
    let name_mcp = m.name.clone();
    let addr_copy = sh.rv_address.clone();
    let fp_copy = sh.rv_fingerprint.clone();
    let mcp_cfg = sh.mcp_config_snippet.clone();

    let e_rv = emit_clone();
    let e_pin = emit_clone();
    let e_stop_pair = emit_clone();
    let e_accept = emit_clone();
    let e_decline = emit_clone();
    let e_addr = emit_clone();
    let e_fp = emit_clone();
    let e_mcp = emit_clone();
    let e_copy_mcp = emit_clone();

    let mut rv_card = card(p)
        .child(card_header("Remote View", Some(&sh.rv_status), p))
        .child(setting_row(
            "Allow Remote View connections",
            "Stream this machine's screen to paired devices on your network.",
            toggle_switch(
                "sh-rv-toggle",
                sh.rv_enabled,
                sh.rv_toggle_enabled,
                p,
                move |_, w, cx| e_rv(UiAction::ToggleRemoteView(name_rv.clone()), w, cx),
            )
            .into_any_element(),
            p,
        ));

    if let Some(viewer_note) = &sh.rv_viewer_note {
        rv_card = rv_card.child(notice_banner(viewer_note, false, p));
    }
    if let Some(held) = &sh.rv_held_note {
        rv_card = rv_card.child(notice_banner(held, false, p));
    }

    if let Some((dev_name, code)) = &sh.rv_pending_device {
        rv_card = rv_card.child(
            div()
                .rounded(px(8.0))
                .bg(p.surface0)
                .border_1()
                .border_color(p.accent)
                .p(px(12.0))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(p.subtext)
                                .child(format!("{dev_name} wants to pair — compare code")),
                        )
                        .child(
                            div()
                                .text_size(px(22.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.accent)
                                .child(code.clone()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(clickable_btn(
                            "sh-rv-accept",
                            "Accept",
                            BtnKind::Primary,
                            true,
                            p,
                            move |_, w, cx| e_accept(UiAction::AcceptRemotePairing, w, cx),
                        ))
                        .child(clickable_btn(
                            "sh-rv-decline",
                            "Decline",
                            BtnKind::Danger,
                            true,
                            p,
                            move |_, w, cx| e_decline(UiAction::DeclineRemotePairing, w, cx),
                        )),
                ),
        );
    } else if sh.rv_pairing_open {
        let status = sh
            .rv_pairing_status
            .as_deref()
            .unwrap_or("Pairing is open — enter the PIN on the viewing device.");
        rv_card = rv_card.child(
            div()
                .rounded(px(8.0))
                .bg(p.surface0)
                .border_1()
                .border_color(p.accent)
                .p(px(12.0))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(p.text)
                        .child(status.to_string()),
                )
                .child(clickable_btn(
                    "sh-rv-stop-pair",
                    "Stop Pairing",
                    BtnKind::Secondary,
                    true,
                    p,
                    move |_, w, cx| e_stop_pair(UiAction::StopRemotePairing, w, cx),
                )),
        );
    } else if sh.rv_enabled && sh.rv_can_open_pairing {
        rv_card = rv_card.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(clickable_btn(
                    "sh-rv-gen-pin",
                    if sh.rv_pin_busy { "Opening..." } else { "Pair Device" },
                    BtnKind::Secondary,
                    !sh.rv_pin_busy,
                    p,
                    move |_, w, cx| e_pin(UiAction::RequestRemotePin(name_pin.clone()), w, cx),
                )),
        );
    }

    if !sh.rv_pairing_open
        && let Some(ps) = &sh.rv_pairing_status
    {
        rv_card = rv_card.child(div().text_size(px(11.5)).text_color(p.muted).child(ps.clone()));
    }

    if let Some(addr) = addr_copy {
        let addr_display = addr.clone();
        rv_card = rv_card.child(setting_row(
            "Connection address",
            &addr_display,
            clickable_btn("sh-copy-addr", "Copy", BtnKind::Secondary, true, p, move |_, w, cx| {
                e_addr(UiAction::CopyText(addr.clone()), w, cx)
            })
            .into_any_element(),
            p,
        ));
    }
    if let Some(fp) = fp_copy {
        let fp_display = fp.clone();
        rv_card = rv_card.child(setting_row(
            "Host fingerprint",
            &fp_display,
            clickable_btn("sh-copy-fp", "Copy", BtnKind::Secondary, true, p, move |_, w, cx| {
                e_fp(UiAction::CopyText(fp.clone()), w, cx)
            })
            .into_any_element(),
            p,
        ));
    }

    if !sh.rv_devices.is_empty() {
        rv_card = rv_card.child(
            div()
                .pt(px(4.0))
                .border_t_1()
                .border_color(p.border)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child("Paired Devices"),
        );
        for (d_idx, dev) in sh.rv_devices.iter().enumerate() {
            let fp_rm = dev.fingerprint.clone();
            let e_rm = emit_clone();
            let mut dev_box = div()
                .rounded(px(8.0))
                .bg(p.surface0)
                .border_1()
                .border_color(p.border)
                .p(px(10.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .child(dev.name.clone()),
                                )
                                .child(div().text_size(px(11.5)).text_color(p.subtext).child(dev.line.clone())),
                        )
                        .child(clickable_btn(
                            SharedString::from(format!("sh-dev-rm-{d_idx}")),
                            "Remove",
                            BtnKind::Danger,
                            true,
                            p,
                            move |_, w, cx| e_rm(UiAction::RemoveRemoteDevice(fp_rm.clone()), w, cx),
                        )),
                );

            for (p_idx, (what, label, on)) in dev.permissions.iter().enumerate() {
                let fp_p = dev.fingerprint.clone();
                let what_s = what.clone();
                let next_on = !*on;
                let e_perm = emit_clone();
                dev_box = dev_box.child(setting_row(
                    label,
                    "",
                    toggle_switch(
                        SharedString::from(format!("sh-dev-{d_idx}-perm-{p_idx}")),
                        *on,
                        true,
                        p,
                        move |_, w, cx| {
                            e_perm(
                                UiAction::ToggleRemotePermission {
                                    fingerprint: fp_p.clone(),
                                    what: what_s.clone(),
                                    on: next_on,
                                },
                                w,
                                cx,
                            )
                        },
                    )
                    .into_any_element(),
                    p,
                ));
            }
            rv_card = rv_card.child(dev_box);
        }
    }

    if let Some(note) = &sh.rv_note {
        rv_card = rv_card.child(notice_banner(note, false, p));
    }

    let mut mcp_card = card(p)
        .child(card_header("Model Context Protocol (MCP)", Some(&sh.mcp_status), p))
        .child(setting_row(
            "Allow MCP control",
            "Lets local MCP clients inspect and control this machine over the local named pipe.",
            toggle_switch(
                "sh-mcp-toggle",
                sh.mcp_enabled,
                sh.mcp_can_toggle,
                p,
                move |_, w, cx| e_mcp(UiAction::ToggleMcp(name_mcp.clone()), w, cx),
            )
            .into_any_element(),
            p,
        ));

    if !sh.mcp_clients.is_empty() {
        let mut pills = div().flex().flex_wrap().items_center().gap(px(6.0));
        for (client_name, installed) in &sh.mcp_clients {
            pills = pills.child(pill_badge(
                &format!("{client_name}: {}", if *installed { "Detected" } else { "Not found" }),
                if *installed { p.green } else { p.muted },
                if *installed { p.green_bg } else { p.surface0 },
                *installed,
            ));
        }
        mcp_card = mcp_card.child(pills);
    }

    if !mcp_cfg.is_empty() {
        let cfg_text = mcp_cfg.clone();
        mcp_card = mcp_card.child(
            div()
                .rounded(px(8.0))
                .bg(p.surface0)
                .border_1()
                .border_color(p.border)
                .p(px(10.0))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(p.subtext)
                        .overflow_hidden()
                        .child(cfg_text),
                )
                .child(clickable_btn(
                    "sh-copy-mcp",
                    "Copy Config",
                    BtnKind::Secondary,
                    true,
                    p,
                    move |_, w, cx| e_copy_mcp(UiAction::CopyText(mcp_cfg.clone()), w, cx),
                )),
        );
    }

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(rv_card)
        .child(mcp_card)
}
