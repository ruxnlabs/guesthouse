//! Detail tabs for a selected machine: Sharing, Hardware, Network, and Storage.

use crate::components::{
    BtnKind, DivWhenExt, card, card_header, clickable_btn, notice_banner, pill_badge, setting_row,
    stepper, text_field_box, toggle_switch,
};
use crate::model::{AppModel, MachineVm, UiAction};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

/// Renders the Sharing tab (Remote View pairing + MCP access).
pub fn render_sharing(
    m: &MachineVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let sh = &m.sharing;
    let name_rv = m.name.clone();
    let name_pin = m.name.clone();
    let name_unpair = m.name.clone();
    let name_mcp = m.name.clone();
    let addr_copy = sh.rv_address.clone();
    let mcp_cfg = sh.mcp_config_snippet.clone();

    let e_rv = emit_clone();
    let e_pin = emit_clone();
    let e_unpair = emit_clone();
    let e_addr = emit_clone();
    let e_mcp = emit_clone();
    let e_copy_mcp = emit_clone();

    let mut rv_card = card(p)
        .child(card_header("Remote View", Some(&sh.rv_status), p))
        .child(setting_row(
            "Allow Remote View connections",
            "Stream this machine's screen to a paired device on your network.",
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

    if let Some(pin) = &sh.rv_pin_code {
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
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(p.subtext)
                                .child("One-time pairing PIN"),
                        )
                        .child(
                            div()
                                .text_size(px(22.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.accent)
                                .child(pin.clone()),
                        ),
                )
                .child(clickable_btn(
                    "sh-rv-new-pin",
                    if sh.rv_pin_busy { "Generating..." } else { "New PIN" },
                    BtnKind::Secondary,
                    !sh.rv_pin_busy,
                    p,
                    move |_, w, cx| e_pin(UiAction::RequestRemotePin(name_pin.clone()), w, cx),
                )),
        );
    } else if sh.rv_enabled {
        rv_card = rv_card.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(clickable_btn(
                    "sh-rv-gen-pin",
                    if sh.rv_pin_busy { "Generating..." } else { "Pair Device (Get PIN)" },
                    BtnKind::Secondary,
                    !sh.rv_pin_busy,
                    p,
                    move |_, w, cx| e_pin(UiAction::RequestRemotePin(name_pin.clone()), w, cx),
                ))
                .when(sh.rv_can_unpair, |d| {
                    d.child(clickable_btn(
                        "sh-rv-unpair",
                        "Unpair Device",
                        BtnKind::Danger,
                        true,
                        p,
                        move |_, w, cx| e_unpair(UiAction::UnpairRemoteView(name_unpair.clone()), w, cx),
                    ))
                }),
        );
    }

    if let Some(dev) = &sh.rv_device_name {
        rv_card = rv_card.child(
            div()
                .text_size(px(12.0))
                .text_color(p.subtext)
                .child(format!("Paired device: {dev}")),
        );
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
    if let Some(note) = &sh.rv_note {
        rv_card = rv_card.child(notice_banner(note, false, p));
    }

    let mut mcp_card = card(p)
        .child(card_header("Model Context Protocol (MCP)", Some(&sh.mcp_status), p))
        .child(setting_row(
            "Allow local AI assistants to inspect and control",
            "Exposes this machine over the local named pipe with host pinning.",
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

/// Renders the Hardware tab (Memory, CPUs, Disk size, GPU mode).
pub fn render_hardware(
    m: &MachineVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let hw = &m.hardware;
    let e_mem_dec = emit_clone();
    let e_mem_inc = emit_clone();
    let e_cpu_dec = emit_clone();
    let e_cpu_inc = emit_clone();
    let e_disk_dec = emit_clone();
    let e_disk_inc = emit_clone();
    let e_save = emit_clone();

    let mut gpu_row = div().flex().flex_wrap().items_center().gap(px(6.0));
    for mode in &hw.gpu_modes {
        let active = *mode == hw.gpu_mode;
        let m_val = mode.clone();
        let e_gpu = emit_clone();
        let mut chip = div()
            .id(SharedString::from(format!("hw-gpu-{}", mode)))
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(6.0))
            .border_1()
            .text_size(px(12.0))
            .when(active, |d| {
                d.bg(p.accent_bg).border_color(p.accent).text_color(p.text)
            })
            .when(!active, |d| {
                d.bg(p.surface0).border_color(p.border).text_color(p.subtext)
            })
            .child(mode.clone());
        if hw.can_edit {
            chip = chip
                .cursor(CursorStyle::PointingHand)
                .on_click(move |_, w, cx| e_gpu(UiAction::HardwareSelectGpuMode(m_val.clone()), w, cx));
        }
        gpu_row = gpu_row.child(chip);
    }

    let mut main_card = card(p)
        .child(card_header(
            "Compute & Graphics",
            Some(if hw.dirty { "Unsaved changes" } else { &hw.gpu_name }),
            p,
        ))
        .child(setting_row(
            "Memory",
            &format!("{} to {} GB allowed", hw.memory_min_gb, hw.memory_max_gb),
            stepper(
                "hw-mem",
                &format!("{} GB", hw.memory_gb),
                hw.can_edit && hw.memory_gb > hw.memory_min_gb,
                hw.can_edit && hw.memory_gb < hw.memory_max_gb,
                p,
                move |_, w, cx| e_mem_dec(UiAction::HardwareDeltaMemory(-1), w, cx),
                move |_, w, cx| e_mem_inc(UiAction::HardwareDeltaMemory(1), w, cx),
            )
            .into_any_element(),
            p,
        ))
        .child(setting_row(
            "Processors",
            &format!("{} to {} vCPUs allowed", hw.cpus_min, hw.cpus_max),
            stepper(
                "hw-cpu",
                &format!("{} vCPU", hw.cpus),
                hw.can_edit && hw.cpus > hw.cpus_min,
                hw.can_edit && hw.cpus < hw.cpus_max,
                p,
                move |_, w, cx| e_cpu_dec(UiAction::HardwareDeltaCpu(-1), w, cx),
                move |_, w, cx| e_cpu_inc(UiAction::HardwareDeltaCpu(1), w, cx),
            )
            .into_any_element(),
            p,
        ))
        .child(setting_row(
            "Disk capacity",
            &format!("{} to {} GB (grows on demand)", hw.disk_min_gb, hw.disk_max_gb),
            stepper(
                "hw-disk",
                &format!("{} GB", hw.disk_gb),
                hw.can_edit && hw.disk_gb > hw.disk_min_gb,
                hw.can_edit && hw.disk_gb < hw.disk_max_gb,
                p,
                move |_, w, cx| e_disk_dec(UiAction::HardwareDeltaDisk(-8), w, cx),
                move |_, w, cx| e_disk_inc(UiAction::HardwareDeltaDisk(8), w, cx),
            )
            .into_any_element(),
            p,
        ))
        .child(setting_row(
            "Graphics acceleration",
            &hw.gpu_name,
            gpu_row.into_any_element(),
            p,
        ));

    if let Some(hint) = &hw.apply_hint {
        main_card = main_card.child(notice_banner(hint, false, p));
    }

    main_card = main_card.child(
        div()
            .w_full()
            .pt(px(4.0))
            .flex()
            .justify_end()
            .child(clickable_btn(
                "hw-save",
                if hw.saving { "Applying..." } else { "Save Hardware" },
                BtnKind::Primary,
                hw.dirty && hw.can_edit && !hw.saving,
                p,
                move |_, w, cx| e_save(UiAction::SaveHardware, w, cx),
            )),
    );

    div().w_full().min_w_0().flex().flex_col().gap(px(12.0)).child(main_card)
}

/// Renders the Network tab (mode selection, Hyper-V prompt, and port forwards).
pub fn render_network(
    model: &AppModel,
    m: &MachineVm,
    focus: FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let _ = model;
    let net = &m.network;
    let e_hv = emit_clone();
    let e_proto = emit_clone();
    let e_add_fwd = emit_clone();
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
            .when(active, |d| {
                d.bg(p.accent_bg).border_color(p.accent).text_color(p.text)
            })
            .when(!active, |d| {
                d.bg(p.surface0).border_color(p.border).text_color(p.subtext)
            })
            .child(label.clone());
        if net.can_edit {
            chip = chip
                .cursor(CursorStyle::PointingHand)
                .on_click(move |_, w, cx| e_mode(UiAction::SelectNetworkMode(id_val.clone()), w, cx));
        }
        mode_chips = mode_chips.child(chip);
    }

    let mut mode_card = card(p)
        .child(card_header("Network Mode", Some(&m.network_detail), p))
        .child(mode_chips);

    if net.hyper_v_needed {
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

    let fwd_card = card(p)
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
        )
        .child(
            div()
                .w_full()
                .flex()
                .justify_end()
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

/// Renders the Storage tab (Shared Folders, Installer ISO, Snapshots, Reinstall/Delete).
pub fn render_storage(
    m: &MachineVm,
    focus: FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let st = &m.storage;
    let name_eject = m.name.clone();
    let name_reinstall = m.name.clone();
    let name_delete = m.name.clone();
    let e_add_share = emit_clone();
    let e_take_snap = emit_clone();
    let e_eject = emit_clone();
    let e_reinstall = emit_clone();
    let e_delete = emit_clone();

    let mut shares_card = card(p).child(
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .child(card_header("Shared Folders", Some("VirtioFS"), p))
            .child(clickable_btn(
                "st-add-share",
                "Add Folder...",
                BtnKind::Secondary,
                true,
                p,
                move |_, w, cx| e_add_share(UiAction::AddSharedFolder, w, cx),
            )),
    );

    if st.shares.is_empty() {
        shares_card = shares_card.child(
            div()
                .text_size(px(12.0))
                .text_color(p.muted)
                .child("No host folders shared with this machine."),
        );
    } else {
        for sh in &st.shares {
            let sh_name = sh.name.clone();
            let e_rm = emit_clone();
            shares_card = shares_card.child(setting_row(
                &sh.name,
                &sh.host_path,
                clickable_btn(
                    SharedString::from(format!("st-rm-share-{}", sh.name)),
                    "Remove",
                    BtnKind::Ghost,
                    true,
                    p,
                    move |_, w, cx| e_rm(UiAction::RemoveSharedFolder(sh_name.clone()), w, cx),
                )
                .into_any_element(),
                p,
            ));
        }
    }

    let mut snap_card = card(p).child(card_header("Snapshots", Some("Saved disk states"), p)).child(
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div().flex_1().child(text_field_box(
                    "st-snap-name",
                    TextFieldId::SnapshotName,
                    &st.snapshot_name_input,
                    "Snapshot label (e.g. Clean state)",
                    focus,
                    p,
                    on_focus_field,
                )),
            )
            .child(clickable_btn(
                "st-take-snap",
                if st.snapshot_busy { "Saving..." } else { "Save Snapshot" },
                BtnKind::Primary,
                st.can_snapshot && !st.snapshot_busy,
                p,
                move |_, w, cx| e_take_snap(UiAction::TakeSnapshot, w, cx),
            )),
    );

    for snap in &st.snapshots {
        let s_restore = snap.name.clone();
        let s_del = snap.name.clone();
        let e_res = emit_clone();
        let e_del = emit_clone();
        snap_card = snap_card.child(setting_row(
            &snap.name,
            &format!("{} · {}", snap.created_label, snap.size_label),
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(clickable_btn(
                    SharedString::from(format!("st-restore-{}", snap.name)),
                    "Restore",
                    BtnKind::Secondary,
                    st.can_rollback && !st.snapshot_busy,
                    p,
                    move |_, w, cx| e_res(UiAction::RestoreSnapshot(s_restore.clone()), w, cx),
                ))
                .child(clickable_btn(
                    SharedString::from(format!("st-del-snap-{}", snap.name)),
                    "Delete",
                    BtnKind::Danger,
                    !st.snapshot_busy,
                    p,
                    move |_, w, cx| e_del(UiAction::DeleteSnapshot(s_del.clone()), w, cx),
                ))
                .into_any_element(),
            p,
        ));
    }

    let mut media_card = card(p).child(card_header("Installer & Machine Actions", None, p));
    if let Some(iso) = &st.installer_iso {
        media_card = media_card.child(setting_row(
            "Attached installer media",
            iso,
            clickable_btn(
                "st-eject-iso",
                "Eject",
                BtnKind::Secondary,
                m.can_eject_installer,
                p,
                move |_, w, cx| e_eject(UiAction::EjectInstaller(name_eject.clone()), w, cx),
            )
            .into_any_element(),
            p,
        ));
    }
    media_card = media_card.child(
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .when(m.can_reinstall, |d| {
                d.child(clickable_btn(
                    "st-reinstall",
                    "Reinstall System",
                    BtnKind::Secondary,
                    true,
                    p,
                    move |_, w, cx| e_reinstall(UiAction::ReinstallMachine(name_reinstall.clone()), w, cx),
                ))
            })
            .when(m.can_delete, |d| {
                d.child(clickable_btn(
                    "st-delete",
                    "Delete Machine",
                    BtnKind::Danger,
                    true,
                    p,
                    move |_, w, cx| e_delete(UiAction::AskDeleteMachine(name_delete.clone()), w, cx),
                ))
            }),
    );

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(shares_card)
        .child(snap_card)
        .child(media_card)
}
