//! Command palette, Settings, Problem Report, Confirmation Dialog, and More menu overlays.

use crate::components::{
    BtnKind, DivWhenExt, clickable_btn, notice_banner, setting_row, text_field_box, toggle_switch,
};
use crate::model::{AppModel, DialogVm, PaletteVm, ReportVm, SettingsVm, UiAction};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::{AccentColor, BackdropMode, Palette, ThemeFlavor};
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

/// Renders the Ctrl+K command palette overlay.
pub fn render_palette_modal(
    pal: &PaletteVm,
    focus: FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let e_close = emit_clone();
    let mut rows = div()
        .id("pal-rows")
        .w_full()
        .max_h(px(320.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(4.0));

    for (idx, entry) in pal.entries.iter().take(12).enumerate() {
        let selected = idx == pal.selected;
        let key = entry.key.clone();
        let e_run = emit_clone();
        let mut item = div()
            .id(SharedString::from(format!("pal-item-{idx}")))
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .border_1()
            .flex()
            .items_center()
            .justify_between()
            .when(selected, |d| d.bg(p.accent_bg).border_color(p.accent))
            .when(!selected, |d| d.bg(gpui::rgba(0x00000000)).border_color(gpui::rgba(0x00000000)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if entry.enabled { p.text } else { p.muted })
                            .child(format!("{} · {}", entry.group, entry.title)),
                    )
                    .when(!entry.subtitle.is_empty(), |col| {
                        col.child(
                            div()
                                .text_size(px(11.0))
                                .text_color(p.subtext)
                                .child(entry.subtitle.clone()),
                        )
                    }),
            );

        if !entry.shortcut.is_empty() {
            item = item.child(
                div()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(5.0))
                    .bg(p.surface0)
                    .text_size(px(10.5))
                    .text_color(p.muted)
                    .child(entry.shortcut.clone()),
            );
        }
        if entry.enabled {
            item = item
                .cursor(CursorStyle::PointingHand)
                .hover(|s| s.bg(p.hover_bg))
                .on_click(move |_, w, cx| e_run(UiAction::PaletteRunKey(key.clone()), w, cx));
        }
        rows = rows.child(item);
    }

    if pal.entries.is_empty() {
        rows = rows.child(
            div()
                .py(px(18.0))
                .text_center()
                .text_size(px(12.5))
                .text_color(p.muted)
                .child("No matching actions."),
        );
    }

    let box_el = div()
        .id("modal-palette")
        .w(px(540.0))
        .rounded(px(14.0))
        .bg(p.modal_bg)
        .shadow_xl()
        .border_1()
        .border_color(p.border_strong)
        .p(px(14.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div().flex_1().child(text_field_box(
                        "pal-query",
                        TextFieldId::PaletteSearch,
                        &pal.query,
                        "Type a command or machine name...",
                        focus,
                        p,
                        on_focus_field,
                    )),
                )
                .child(clickable_btn("pal-esc", "Esc", BtnKind::Secondary, true, p, move |_, w, cx| {
                    e_close(UiAction::CloseModal, w, cx)
                })),
        )
        .child(rows);

    div().child(box_el)
}

/// Renders the Settings modal sheet.
pub fn render_settings_modal(
    model: &AppModel,
    st: &SettingsVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let e_close = emit_clone();
    let e_auto = emit_clone();
    let e_look = emit_clone();

    let mut theme_row = div().flex().items_center().justify_end().gap(px(4.0));
    for fl in [
        ThemeFlavor::System,
        ThemeFlavor::Espresso,
        ThemeFlavor::Mocha,
        ThemeFlavor::Macchiato,
        ThemeFlavor::Latte,
    ] {
        let active = model.theme == fl;
        let e = emit_clone();
        theme_row = theme_row.child(clickable_btn(
            SharedString::from(format!("st-th-{}", fl.label())),
            fl.label(),
            if active { BtnKind::Primary } else { BtnKind::Secondary },
            true,
            p,
            move |_, w, cx| e(UiAction::SetTheme(fl), w, cx),
        ));
    }

    let mut accent_row = div().flex().items_center().gap(px(4.0));
    for ac in [AccentColor::Blue, AccentColor::Mauve, AccentColor::Lavender] {
        let active = model.accent == ac;
        let e = emit_clone();
        accent_row = accent_row.child(clickable_btn(
            SharedString::from(format!("st-ac-{}", ac.label())),
            ac.label(),
            if active { BtnKind::Primary } else { BtnKind::Secondary },
            true,
            p,
            move |_, w, cx| e(UiAction::SetAccent(ac), w, cx),
        ));
    }

    let mut backdrop_row = div().flex().items_center().gap(px(4.0));
    for bd in [BackdropMode::FrostedGlass, BackdropMode::Subtle, BackdropMode::Solid] {
        let active = model.backdrop == bd;
        let e = emit_clone();
        backdrop_row = backdrop_row.child(clickable_btn(
            SharedString::from(format!("st-bd-{}", bd.label())),
            bd.label(),
            if active { BtnKind::Primary } else { BtnKind::Secondary },
            true,
            p,
            move |_, w, cx| e(UiAction::SetBackdrop(bd), w, cx),
        ));
    }

    let mut when_row = div().flex().items_center().gap(px(4.0));
    for (id, label) in &st.when_out_options {
        let active = *id == st.when_out;
        let id_val = id.clone();
        let e = emit_clone();
        when_row = when_row.child(clickable_btn(
            SharedString::from(format!("st-wo-{id}")),
            label,
            if active { BtnKind::Primary } else { BtnKind::Secondary },
            true,
            p,
            move |_, w, cx| e(UiAction::SetWhenOut(id_val.clone()), w, cx),
        ));
    }

    let update_btn = match st.update_action.as_deref() {
        Some("download") => clickable_btn("st-upd-dl", "Download Update", BtnKind::Primary, !st.update_busy, p, move |_, w, cx| {
            e_look(UiAction::DownloadUpdate, w, cx)
        }),
        Some("apply") => clickable_btn("st-upd-apply", "Install & Restart", BtnKind::Primary, !st.update_busy, p, move |_, w, cx| {
            e_look(UiAction::ApplyUpdate, w, cx)
        }),
        _ => clickable_btn("st-upd-check", "Check Now", BtnKind::Secondary, !st.update_busy, p, move |_, w, cx| {
            e_look(UiAction::LookForUpdate, w, cx)
        }),
    };

    let sheet = div()
        .id("modal-settings")
        .w(px(740.0))
        .rounded(px(14.0))
        .bg(p.modal_bg)
        .shadow_xl()
        .border_1()
        .border_color(p.border_strong)
        .p(px(20.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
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
                        .child("Settings"),
                )
                .child(clickable_btn("st-close", "×", BtnKind::Ghost, true, p, move |_, w, cx| {
                    e_close(UiAction::CloseModal, w, cx)
                })),
        )
        .child(setting_row("Theme", "Palette across sidebar and cards", theme_row.into_any_element(), p))
        .child(setting_row("Accent", "Active highlight color", accent_row.into_any_element(), p))
        .child(setting_row("Backdrop", "Desktop frosted glass translucency", backdrop_row.into_any_element(), p))
        .child(setting_row(
            "Launch with Windows",
            "Start Guesthouse automatically when signing in",
            toggle_switch("st-autostart", st.autostart, true, p, move |_, w, cx| {
                e_auto(UiAction::ToggleAppAutostart, w, cx)
            })
            .into_any_element(),
            p,
        ))
        .child(setting_row("When a machine stops unexpectedly", &st.app_version, when_row.into_any_element(), p))
        .child(setting_row("Updates", &st.update_status, update_btn.into_any_element(), p));

    div().child(sheet)
}

/// Renders the Problem Report modal sheet.
pub fn render_report_modal(
    rep: &ReportVm,
    focus: FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let e_close = emit_clone();
    let e_submit = emit_clone();

    let mut sheet = div()
        .id("modal-report")
        .w(px(540.0))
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
                        .child("Send Problem Report"),
                )
                .child(clickable_btn("rep-close", "×", BtnKind::Ghost, true, p, move |_, w, cx| {
                    e_close(UiAction::CloseModal, w, cx)
                })),
        )
        .child(
            div()
                .text_size(px(12.5))
                .text_color(p.subtext)
                .child(format!("Diagnostics bundle · {}", rep.stage_label)),
        )
        .child(text_field_box(
            "rep-note",
            TextFieldId::ReportNote,
            &rep.note,
            "Briefly describe what happened...",
            focus,
            p,
            on_focus_field,
        ));

    if !rep.logs_preview.is_empty() {
        sheet = sheet.child(
            div()
                .rounded(px(8.0))
                .bg(p.surface0)
                .p(px(10.0))
                .text_size(px(11.5))
                .text_color(p.subtext)
                .child(rep.logs_preview.clone()),
        );
    }
    if let Some(done) = &rep.done_message {
        sheet = sheet.child(notice_banner(done, false, p));
    }
    if let Some(err) = &rep.error {
        sheet = sheet.child(notice_banner(err, true, p));
    }

    let sheet = sheet.child(
        div()
            .w_full()
            .flex()
            .justify_end()
            .child(clickable_btn(
                "rep-submit",
                if rep.busy { "Saving..." } else { "Save Report Bundle" },
                BtnKind::Primary,
                !rep.busy,
                p,
                move |_, w, cx| e_submit(UiAction::SubmitReport, w, cx),
            )),
    );

    div().child(sheet)
}

/// Renders a confirmation prompt modal dialog.
pub fn render_confirm_dialog(
    dlg: &DialogVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let e_cancel = emit_clone();
    let e_confirm = emit_clone();

    let box_el = div()
        .id("modal-confirm")
        .w(px(440.0))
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
                .text_size(px(16.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .child(dlg.title.clone()),
        )
        .child(
            div()
                .text_size(px(13.0))
                .text_color(p.subtext)
                .child(dlg.body.clone()),
        )
        .child(
            div()
                .w_full()
                .pt(px(6.0))
                .flex()
                .justify_end()
                .gap(px(8.0))
                .child(clickable_btn(
                    "dlg-cancel",
                    &dlg.cancel_label,
                    BtnKind::Secondary,
                    true,
                    p,
                    move |_, w, cx| e_cancel(UiAction::CancelDialog, w, cx),
                ))
                .child(clickable_btn(
                    "dlg-confirm",
                    &dlg.confirm_label,
                    if dlg.destructive { BtnKind::Danger } else { BtnKind::Primary },
                    dlg.confirm_enabled,
                    p,
                    move |_, w, cx| e_confirm(UiAction::ConfirmDialog, w, cx),
                )),
        );

    div().child(box_el)
}

/// Renders the anchored More (`···`) menu popover near the top-right titlebar.
pub fn render_more_menu(
    model: &AppModel,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let Some(m) = model.current_machine() else {
        return div();
    };
    let name_re = m.name.clone();
    let name_ej = m.name.clone();
    let name_del = m.name.clone();
    let e_re = emit_clone();
    let e_ej = emit_clone();
    let e_del = emit_clone();
    let e_rep = emit_clone();
    let e_set = emit_clone();

    let mut menu = div()
        .id("more-popover")
        .w(px(200.0))
        .rounded(px(10.0))
        .bg(p.modal_bg)
        .shadow_lg()
        .border_1()
        .border_color(p.border_strong)
        .p(px(6.0))
        .flex()
        .flex_col()
        .gap(px(3.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation());

    if m.can_eject_installer {
        menu = menu.child(clickable_btn("more-eject", "Eject Installer ISO", BtnKind::Ghost, true, p, move |_, w, cx| {
            e_ej(UiAction::EjectInstaller(name_ej.clone()), w, cx)
        }));
    }
    if m.can_reinstall {
        menu = menu.child(clickable_btn("more-reinstall", "Reinstall System...", BtnKind::Ghost, true, p, move |_, w, cx| {
            e_re(UiAction::ReinstallMachine(name_re.clone()), w, cx)
        }));
    }
    if m.can_delete {
        menu = menu.child(clickable_btn("more-delete", "Delete Machine...", BtnKind::Danger, true, p, move |_, w, cx| {
            e_del(UiAction::AskDeleteMachine(name_del.clone()), w, cx)
        }));
    }
    menu = menu
        .child(clickable_btn("more-settings", "Settings...", BtnKind::Ghost, true, p, move |_, w, cx| {
            e_set(UiAction::OpenSettings, w, cx)
        }))
        .child(clickable_btn("more-report", "Send Report...", BtnKind::Ghost, true, p, move |_, w, cx| {
            e_rep(UiAction::OpenReport, w, cx)
        }));

    div().child(menu)
}
