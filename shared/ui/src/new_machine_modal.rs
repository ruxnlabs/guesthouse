//! New Machine wizard modal supporting ISO creation and host-drive passthrough.

use crate::components::{
    BtnKind, DivWhenExt, clickable_btn, notice_banner, setting_row, stepper, text_field_box,
};
use crate::model::{NewMachineVm, UiAction};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

/// Renders the centered New Machine creation sheet.
pub fn render_new_machine_modal(
    nm: &NewMachineVm,
    focus: FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let e_close = emit_clone();
    let e_browse = emit_clone();
    let e_drive_off = emit_clone();
    let e_drive_on = emit_clone();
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
        sys_row = sys_row.child(
            div()
                .id(SharedString::from(format!("nm-sys-{idx}")))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(7.0))
                .border_1()
                .cursor(CursorStyle::PointingHand)
                .text_size(px(12.0))
                .when(active, |d| {
                    d.bg(p.accent_bg).border_color(p.accent).text_color(p.text)
                })
                .when(!active, |d| {
                    d.bg(p.surface0).border_color(p.border).text_color(p.subtext)
                })
                .on_click(move |_, w, cx| e_sys(UiAction::SelectNewSystem(idx), w, cx))
                .child(opt.label.clone()),
        );
    }

    let selected_sys = nm.systems.get(nm.system_index);
    let mut sheet = div()
        .id("modal-new-machine")
        .w(px(560.0))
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
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(p.subtext)
                        .child("Machine name"),
                )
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

    if !nm.drive_options.is_empty() {
        sheet = sheet.child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(clickable_btn(
                    "nm-kind-image",
                    "New Virtual Disk",
                    if !nm.drive_mode { BtnKind::Primary } else { BtnKind::Secondary },
                    true,
                    p,
                    move |_, w, cx| e_drive_off(UiAction::SetNewDriveMode(false), w, cx),
                ))
                .child(clickable_btn(
                    "nm-kind-drive",
                    "Use Physical Drive",
                    if nm.drive_mode { BtnKind::Primary } else { BtnKind::Secondary },
                    true,
                    p,
                    move |_, w, cx| e_drive_on(UiAction::SetNewDriveMode(true), w, cx),
                )),
        );
    }

    sheet = sheet
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(div().text_size(px(12.0)).text_color(p.subtext).child("Operating system"))
                .child(sys_row),
        );

    if nm.drive_mode {
        let mut drives = div().flex().flex_col().gap(px(6.0));
        for drv in &nm.drive_options {
            let active = nm.selected_drive_id.as_deref() == Some(drv.id.as_str());
            let id_val = drv.id.clone();
            let e_drv = emit_clone();
            drives = drives.child(
                div()
                    .id(SharedString::from(format!("nm-drv-{}", drv.id)))
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .border_1()
                    .cursor(CursorStyle::PointingHand)
                    .when(active, |d| d.bg(p.accent_bg).border_color(p.accent))
                    .when(!active, |d| d.bg(p.surface0).border_color(p.border))
                    .on_click(move |_, w, cx| e_drv(UiAction::SelectNewDrive(id_val.clone()), w, cx))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child(drv.label.clone()),
                    )
                    .when(drv.checked_note.is_some(), |d| {
                        d.child(
                            div()
                                .text_size(px(11.0))
                                .text_color(p.subtext)
                                .child(drv.checked_note.clone().unwrap_or_default()),
                        )
                    }),
            );
        }
        sheet = sheet.child(drives);
    } else if selected_sys.is_some_and(|s| s.needs_installer) {
        sheet = sheet.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(p.subtext)
                        .child("Installer ISO image"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div().flex_1().child(text_field_box(
                                "nm-iso-input",
                                TextFieldId::NewMachineInstaller,
                                &nm.installer_path,
                                "Select an .iso file...",
                                focus,
                                p,
                                on_focus_field,
                            )),
                        )
                        .child(clickable_btn(
                            "nm-browse-iso",
                            "Browse...",
                            BtnKind::Secondary,
                            true,
                            p,
                            move |_, w, cx| e_browse(UiAction::BrowseInstallerIso, w, cx),
                        )),
                ),
        );
    }

    sheet = sheet
        .child(setting_row(
            "Memory",
            "RAM allocated to this machine",
            stepper(
                "nm-mem",
                &format!("{} GB", nm.memory_gb),
                nm.memory_gb > 2,
                nm.memory_gb < 128,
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
                nm.cpus > 1,
                nm.cpus < 32,
                p,
                move |_, w, cx| e_cpu_dec(UiAction::DeltaNewCpu(-1), w, cx),
                move |_, w, cx| e_cpu_inc(UiAction::DeltaNewCpu(1), w, cx),
            )
            .into_any_element(),
            p,
        ));

    if !nm.drive_mode {
        sheet = sheet.child(setting_row(
            "Disk capacity",
            "Sparse virtual disk upper limit",
            stepper(
                "nm-disk",
                &format!("{} GB", nm.disk_gb),
                nm.disk_gb > 24,
                nm.disk_gb < 1024,
                p,
                move |_, w, cx| e_disk_dec(UiAction::DeltaNewDisk(-16), w, cx),
                move |_, w, cx| e_disk_inc(UiAction::DeltaNewDisk(16), w, cx),
            )
            .into_any_element(),
            p,
        ));
    }

    if let Some(err) = &nm.error {
        sheet = sheet.child(notice_banner(err, true, p));
    }

    let sheet = sheet.child(
        div()
            .w_full()
            .pt(px(6.0))
            .flex()
            .justify_end()
            .gap(px(8.0))
            .child(clickable_btn(
                "nm-create",
                if nm.creating { "Creating..." } else { "Create Machine" },
                BtnKind::Primary,
                !nm.creating && !nm.name.trim().is_empty(),
                p,
                move |_, w, cx| e_create(UiAction::SubmitNewMachine, w, cx),
            )),
    );

    div().child(sheet)
}
