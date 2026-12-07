//! Full-featured New Machine creation modal (Windows, Linux distros, ISOs, and physical drives).

use crate::components::{BtnKind, DivWhenExt, clickable_btn, setting_row, stepper, text_field_box};
use crate::model::{NewMachineVm, UiAction};
use crate::new_machine_sections::{
    render_drive_section, render_graphics_and_devices, render_plan_and_progress,
};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

/// Renders the centered, scrollable New Machine creation modal.
pub fn render_new_machine_modal(
    nm: &NewMachineVm,
    focus: FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let e_close = emit_clone();
    let e_browse_iso = emit_clone();
    let e_browse_loc = emit_clone();
    let e_mem_dec = emit_clone();
    let e_mem_inc = emit_clone();
    let e_cpu_dec = emit_clone();
    let e_cpu_inc = emit_clone();
    let e_disk_dec = emit_clone();
    let e_disk_inc = emit_clone();
    let e_create = emit_clone();

    let mut sys_row = div().w_full().flex().flex_wrap().gap(px(6.0));
    for (idx, opt) in nm.systems.iter().enumerate() {
        let active = nm.system_index == idx;
        let e_sys = emit_clone();
        let mut chip = div()
            .id(SharedString::from(format!("nm-sys-{idx}")))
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
            .child(opt.label.clone());
        if !nm.creating {
            chip = chip
                .cursor(CursorStyle::PointingHand)
                .on_click(move |_, w, cx| e_sys(UiAction::SelectNewSystem(idx), w, cx));
        }
        sys_row = sys_row.child(chip);
    }

    let selected_sys = nm.systems.get(nm.system_index);
    let mut body = div()
        .id("nm-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .overflow_x_hidden()
        .pr(px(4.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(div().text_size(px(12.0)).text_color(p.subtext).child("What to make"))
                .child(sys_row),
        );

    if nm.is_linux && !nm.desktops.is_empty() {
        let mut d_row = div().w_full().flex().flex_wrap().gap(px(6.0));
        for (idx, label) in nm.desktops.iter().enumerate() {
            let active = nm.desktop_index == idx;
            let e_d = emit_clone();
            d_row = d_row.child(clickable_btn(
                SharedString::from(format!("nm-desk-{idx}")),
                label,
                if active { BtnKind::Primary } else { BtnKind::Secondary },
                !nm.creating,
                p,
                move |_, w, cx| e_d(UiAction::SelectNewDesktop(idx), w, cx),
            ));
        }
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(div().text_size(px(12.0)).text_color(p.subtext).child("Desktop"))
                .child(d_row),
        );
    }

    if nm.is_windows && !nm.editions.is_empty() {
        let mut ed_row = div().w_full().flex().flex_wrap().gap(px(6.0));
        for (idx, label) in nm.editions.iter().enumerate() {
            let active = nm.edition_index == idx;
            let e_ed = emit_clone();
            ed_row = ed_row.child(clickable_btn(
                SharedString::from(format!("nm-ed-{idx}")),
                label,
                if active { BtnKind::Primary } else { BtnKind::Secondary },
                !nm.creating,
                p,
                move |_, w, cx| e_ed(UiAction::SelectNewEdition(idx), w, cx),
            ));
        }
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(div().text_size(px(12.0)).text_color(p.subtext).child("Windows edition"))
                .child(ed_row),
        );
    }

    body = body.child(
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(div().text_size(px(12.0)).text_color(p.subtext).child("Machine name"))
            .child(text_field_box(
                "nm-name-input",
                TextFieldId::NewMachineName,
                &nm.name,
                "e.g. win-dev or ubuntu-lab",
                focus,
                p,
                on_focus_field.clone(),
            )),
    );

    if nm.drive_mode {
        body = body.child(render_drive_section(nm, p, emit_clone));
    } else {
        if selected_sys.is_some_and(|s| s.needs_installer) {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(div().text_size(px(12.0)).text_color(p.subtext).child("Installer ISO / image"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().flex_1().child(text_field_box(
                                "nm-iso-input",
                                TextFieldId::NewMachineInstaller,
                                &nm.installer_path,
                                "Select an .iso, .wim, or .esd file...",
                                focus,
                                p,
                                on_focus_field.clone(),
                            )))
                            .child(clickable_btn(
                                "nm-browse-iso",
                                "Browse...",
                                BtnKind::Secondary,
                                !nm.creating,
                                p,
                                move |_, w, cx| e_browse_iso(UiAction::BrowseInstallerIso, w, cx),
                            )),
                    ),
            );
        }

        body = body
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(p.subtext)
                            .child("Guest administrator (leave empty for default)"),
                    )
                    .child(text_field_box(
                        "nm-user-input",
                        TextFieldId::NewMachineUser,
                        &nm.user,
                        "Default user account",
                        focus,
                        p,
                        on_focus_field.clone(),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(p.subtext)
                            .child("Disk location (leave empty for service default)"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().flex_1().child(text_field_box(
                                "nm-loc-input",
                                TextFieldId::NewMachineLocation,
                                &nm.location,
                                "Service default folder",
                                focus,
                                p,
                                on_focus_field.clone(),
                            )))
                            .child(clickable_btn(
                                "nm-browse-loc",
                                "Browse...",
                                BtnKind::Secondary,
                                !nm.creating,
                                p,
                                move |_, w, cx| e_browse_loc(UiAction::BrowseNewLocation, w, cx),
                            )),
                    ),
            );
    }

    body = body
        .child(setting_row(
            "Memory",
            "RAM allocated to this machine",
            stepper(
                "nm-mem",
                &format!("{} GB", nm.memory_gb),
                !nm.creating && nm.memory_gb > 2,
                !nm.creating && nm.memory_gb < 128,
                p,
                move |_, w, cx| e_mem_dec(UiAction::DeltaNewMemory(-2), w, cx),
                move |_, w, cx| e_mem_inc(UiAction::DeltaNewMemory(2), w, cx),
            )
            .into_any_element(),
            p,
        ))
        .child(setting_row(
            "Processors",
            "Virtual CPU cores",
            stepper(
                "nm-cpu",
                &format!("{} vCPU", nm.cpus),
                !nm.creating && nm.cpus > 1,
                !nm.creating && nm.cpus < 32,
                p,
                move |_, w, cx| e_cpu_dec(UiAction::DeltaNewCpu(-1), w, cx),
                move |_, w, cx| e_cpu_inc(UiAction::DeltaNewCpu(1), w, cx),
            )
            .into_any_element(),
            p,
        ));

    if !nm.drive_mode {
        body = body.child(setting_row(
            "Disk capacity",
            "Sparse virtual disk upper limit",
            stepper(
                "nm-disk",
                &format!("{} GB", nm.disk_gb),
                !nm.creating && nm.disk_gb > 24,
                !nm.creating && nm.disk_gb < 1024,
                p,
                move |_, w, cx| e_disk_dec(UiAction::DeltaNewDisk(-16), w, cx),
                move |_, w, cx| e_disk_inc(UiAction::DeltaNewDisk(16), w, cx),
            )
            .into_any_element(),
            p,
        ));
    }

    body = body
        .child(render_graphics_and_devices(nm, focus, p, on_focus_field, emit_clone))
        .child(render_plan_and_progress(nm, p));

    let sheet = div()
        .id("modal-new-machine")
        .w(px(720.0))
        .max_h(px(640.0))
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
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(16.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text)
                        .child("New Machine"),
                )
                .child(clickable_btn("nm-close", "×", BtnKind::Ghost, true, p, move |_, w, cx| {
                    e_close(UiAction::CloseModal, w, cx)
                })),
        )
        .child(body)
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .pt(px(6.0))
                .border_t_1()
                .border_color(p.border)
                .flex()
                .justify_end()
                .gap(px(8.0))
                .child(clickable_btn(
                    "nm-create",
                    if nm.creating { "Creating..." } else { "Create Machine" },
                    BtnKind::Primary,
                    !nm.creating && nm.missing_lines.is_empty(),
                    p,
                    move |_, w, cx| e_create(UiAction::SubmitNewMachine, w, cx),
                )),
        );

    div().child(sheet)
}
