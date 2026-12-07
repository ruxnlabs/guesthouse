//! Subsections for the full New Machine creation modal (drives, graphics/devices, plan, and log).

use crate::components::{
    BtnKind, DivWhenExt, clickable_btn, notice_banner, setting_row, text_field_box, toggle_switch,
};
use crate::model::{NewMachineVm, UiAction};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

/// Renders physical drive & partition selection when Drive mode is chosen.
pub fn render_drive_section(
    nm: &NewMachineVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let mut wrap = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(notice_banner(
            "Experimental: boots partitions on a physical drive in place (unmounted only). Run Guesthouse as administrator to start drive machines.",
            false,
            p,
        ));

    if nm.drives_loading {
        return wrap.child(
            div()
                .text_size(px(12.5))
                .text_color(p.subtext)
                .child("Looking at this PC's drives..."),
        );
    }
    if let Some(err) = &nm.drives_error {
        return wrap.child(notice_banner(err, true, p));
    }
    if nm.drive_options.is_empty() {
        return wrap.child(
            div()
                .text_size(px(12.5))
                .text_color(p.muted)
                .child("No eligible physical drives detected."),
        );
    }

    for drv in &nm.drive_options {
        let mut box_el = div()
            .w_full()
            .rounded(px(9.0))
            .bg(p.surface0)
            .border_1()
            .border_color(p.border)
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text)
                    .child(drv.label.clone()),
            );

        if let Some(note) = &drv.checked_note {
            box_el = box_el.child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.subtext)
                    .child(note.clone()),
            );
        }

        if drv.is_windows_drive {
            box_el = box_el.child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted)
                    .child("Windows runs from this drive, so none of its partitions can be chosen."),
            );
        } else {
            let mut part_row = div().w_full().flex().flex_wrap().gap(px(6.0));
            for part in &drv.partitions {
                let d_num = drv.drive;
                let p_num = part.number;
                let next_sel = !part.selected;
                let e_part = emit_clone();
                let mut chip = div()
                    .id(SharedString::from(format!("nm-part-{d_num}-{p_num}")))
                    .px(px(9.0))
                    .py(px(4.5))
                    .rounded(px(6.0))
                    .border_1()
                    .text_size(px(11.5))
                    .when(part.selected, |d| {
                        d.bg(p.accent_bg).border_color(p.accent).text_color(p.text)
                    })
                    .when(!part.selected, |d| {
                        d.bg(p.card_bg)
                            .border_color(p.border)
                            .text_color(if part.mounted { p.muted } else { p.subtext })
                    })
                    .child(part.label.clone());
                if !part.mounted && !nm.creating {
                    chip = chip
                        .cursor(CursorStyle::PointingHand)
                        .on_click(move |_, w, cx| {
                            e_part(
                                UiAction::ToggleNewDrivePartition {
                                    drive: d_num,
                                    partition: p_num,
                                    selected: next_sel,
                                },
                                w,
                                cx,
                            )
                        });
                }
                part_row = part_row.child(chip);
            }
            box_el = box_el.child(part_row);
        }
        wrap = wrap.child(box_el);
    }
    wrap
}

/// Renders GPU card selection, TPM/Network toggles, and initial Shared Folder configuration.
pub fn render_graphics_and_devices(
    nm: &NewMachineVm,
    focus: FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let e_tpm = emit_clone();
    let e_net = emit_clone();
    let e_browse_share = emit_clone();
    let e_ro = emit_clone();

    let mut card_row = div().w_full().flex().flex_wrap().items_center().gap(px(6.0));
    for (idx, card_name) in nm.cards.iter().enumerate() {
        let active = nm.card_index == idx;
        let e_c = emit_clone();
        card_row = card_row.child(clickable_btn(
            SharedString::from(format!("nm-card-{idx}")),
            card_name,
            if active { BtnKind::Primary } else { BtnKind::Secondary },
            !nm.creating,
            p,
            move |_, w, cx| e_c(UiAction::SelectNewCard(idx), w, cx),
        ));
    }

    let mut col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .w_full()
                .py(px(8.0))
                .border_t_1()
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text)
                                .child("Graphics card"),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.subtext)
                                .child("GPU-PV device shared when starting"),
                        ),
                )
                .child(card_row),
        );

    if nm.is_windows && !nm.drive_mode {
        col = col.child(setting_row(
            "TPM 2.0",
            "Virtual Trusted Platform Module for Windows 11",
            toggle_switch("nm-tpm", nm.tpm, !nm.creating, p, move |_, w, cx| {
                e_tpm(UiAction::ToggleNewTpm, w, cx)
            })
            .into_any_element(),
            p,
        ));
    }

    col = col.child(setting_row(
        "Network",
        "Connect the guest to networking at boot",
        toggle_switch("nm-net", nm.network, !nm.creating, p, move |_, w, cx| {
            e_net(UiAction::ToggleNewNetwork, w, cx)
        })
        .into_any_element(),
        p,
    ));

    if !nm.drive_mode {
        col = col.child(
            div()
                .w_full()
                .pt(px(6.0))
                .border_t_1()
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text)
                        .child("Shared folder (optional)"),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div().flex_1().child(text_field_box(
                                "nm-share-input",
                                TextFieldId::NewMachineShareFolder,
                                &nm.share_folder,
                                "Host folder to share into the guest...",
                                focus,
                                p,
                                on_focus_field,
                            )),
                        )
                        .child(clickable_btn(
                            "nm-browse-share",
                            "Browse...",
                            BtnKind::Secondary,
                            !nm.creating,
                            p,
                            move |_, w, cx| e_browse_share(UiAction::BrowseNewShareFolder, w, cx),
                        )),
                )
                .child(setting_row(
                    "Read-only share",
                    "Prevent guest writes into the shared host folder",
                    toggle_switch(
                        "nm-share-ro",
                        nm.share_read_only,
                        !nm.creating,
                        p,
                        move |_, w, cx| e_ro(UiAction::ToggleNewShareReadOnly, w, cx),
                    )
                    .into_any_element(),
                    p,
                )),
        );
    }
    col
}

/// Renders the plain-word creation plan, validation checklist, and creation output log.
pub fn render_plan_and_progress(nm: &NewMachineVm, p: &Palette) -> Div {
    let mut col = div().w_full().flex().flex_col().gap(px(8.0));

    if !nm.plan_lines.is_empty() {
        let mut plan_box = div()
            .w_full()
            .rounded(px(8.0))
            .bg(p.surface0)
            .border_1()
            .border_color(p.border)
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(3.0))
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.subtext)
                    .child("What happens"),
            );
        for line in &nm.plan_lines {
            plan_box = plan_box.child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.text)
                    .child(format!("• {line}")),
            );
        }
        col = col.child(plan_box);
    }

    if !nm.missing_lines.is_empty() && nm.making_lines.is_empty() {
        col = col.child(
            div()
                .text_size(px(11.5))
                .text_color(p.amber)
                .child(format!("Needed: {}", nm.missing_lines.join(" "))),
        );
    }

    if let Some(dl) = &nm.download_label {
        let pct_suffix = nm.download_pct.map(|pct| format!(" ({pct}%)")).unwrap_or_default();
        col = col.child(notice_banner(&format!("{dl}{pct_suffix}"), false, p));
    }

    if !nm.making_lines.is_empty() {
        let mut log_box = div()
            .id("nm-making-log")
            .w_full()
            .h(px(130.0))
            .overflow_y_scroll()
            .overflow_x_hidden()
            .rounded(px(8.0))
            .bg(gpui::rgba(0x050507cc))
            .border_1()
            .border_color(p.border)
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(3.0));
        for line in &nm.making_lines {
            log_box = log_box.child(
                div()
                    .flex_shrink_0()
                    .w_full()
                    .min_w_0()
                    .text_size(px(11.5))
                    .text_color(p.text)
                    .child(line.clone()),
            );
        }
        col = col.child(log_box);
    }

    if let Some(err) = &nm.error {
        col = col.child(notice_banner(err, true, p));
    }

    col
}
