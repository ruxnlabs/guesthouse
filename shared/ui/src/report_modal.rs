//! Problem Report modal with machine selector, problem kind, contact, prepare/send/save, and issue link.

use crate::components::{BtnKind, clickable_btn, notice_banner, text_field_box};
use crate::model::{ReportVm, UiAction};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{
    Div, FontWeight, InteractiveElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

/// Renders the Problem Report modal sheet.
pub fn render_report_modal(
    rep: &ReportVm,
    focus: &FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let e_close = emit_clone();
    let e_prep = emit_clone();
    let e_reset = emit_clone();
    let e_save = emit_clone();
    let e_send = emit_clone();
    let e_issue = emit_clone();

    let locked = rep.busy || rep.is_ready;
    let mut machine_chips = div().w_full().flex().flex_wrap().gap(px(6.0));
    for (idx, label) in rep.machines.iter().enumerate() {
        let active = rep.machine_index == idx;
        let e_m = emit_clone();
        machine_chips = machine_chips.child(clickable_btn(
            SharedString::from(format!("rep-mach-{idx}")),
            label,
            if active { BtnKind::Primary } else { BtnKind::Secondary },
            !locked,
            p,
            move |_, w, cx| e_m(UiAction::SelectReportMachine(idx), w, cx),
        ));
    }

    let mut kind_chips = div().w_full().flex().flex_wrap().gap(px(6.0));
    for (idx, label) in rep.kinds.iter().enumerate() {
        let active = rep.kind_index == idx;
        let e_k = emit_clone();
        kind_chips = kind_chips.child(clickable_btn(
            SharedString::from(format!("rep-kind-{idx}")),
            label,
            if active { BtnKind::Primary } else { BtnKind::Secondary },
            !locked,
            p,
            move |_, w, cx| e_k(UiAction::SelectReportKind(idx), w, cx),
        ));
    }

    let mut body = div()
        .id("rep-scroll")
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
                .text_size(px(12.5))
                .text_color(p.subtext)
                .child(format!("Diagnostics bundle · {}", rep.stage_label)),
        );

    if !rep.machines.is_empty() {
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(div().text_size(px(12.0)).text_color(p.subtext).child("Machine"))
                .child(machine_chips),
        );
    }

    if !rep.kinds.is_empty() {
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(div().text_size(px(12.0)).text_color(p.subtext).child("What happened"))
                .child(kind_chips),
        );
    }

    body = body
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(div().text_size(px(12.0)).text_color(p.subtext).child("Description"))
                .child(text_field_box(
                    "rep-note",
                    TextFieldId::ReportNote,
                    &rep.note,
                    "Briefly describe what went wrong...",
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
                .child(div().text_size(px(12.0)).text_color(p.subtext).child("Contact (optional)"))
                .child(text_field_box(
                    "rep-contact",
                    TextFieldId::ReportContact,
                    &rep.contact,
                    "Email or GitHub handle (optional)",
                    focus,
                    p,
                    on_focus_field,
                )),
        );

    if !rep.logs_preview.is_empty() {
        body = body.child(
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
        body = body.child(notice_banner(done, false, p));
    }
    if let Some(err) = &rep.error {
        body = body.child(notice_banner(err, true, p));
    }

    let mut footer = div().w_full().flex().flex_wrap().justify_end().gap(px(8.0));
    if rep.is_ready {
        footer = footer
            .child(clickable_btn("rep-reset", "Start Over", BtnKind::Ghost, !rep.busy, p, move |_, w, cx| {
                e_reset(UiAction::ResetReport, w, cx)
            }))
            .child(clickable_btn(
                "rep-save",
                "Save to File...",
                BtnKind::Secondary,
                !rep.busy,
                p,
                move |_, w, cx| e_save(UiAction::SaveReportFile, w, cx),
            ))
            .child(clickable_btn(
                "rep-send",
                if rep.busy { "Sending..." } else { "Send Report" },
                BtnKind::Primary,
                !rep.busy && rep.sent_id.is_none(),
                p,
                move |_, w, cx| e_send(UiAction::SendReport, w, cx),
            ));
        if let Some(id) = &rep.sent_id {
            let id_cp = id.clone();
            let e_cp = emit_clone();
            footer = footer
                .child(clickable_btn(
                    "rep-copy-id",
                    "Copy ID",
                    BtnKind::Secondary,
                    true,
                    p,
                    move |_, w, cx| e_cp(UiAction::CopyText(id_cp.clone()), w, cx),
                ))
                .child(clickable_btn(
                    "rep-issue",
                    "Open GitHub Issue",
                    BtnKind::Primary,
                    true,
                    p,
                    move |_, w, cx| e_issue(UiAction::OpenReportIssue, w, cx),
                ));
        }
    } else {
        footer = footer.child(clickable_btn(
            "rep-prepare",
            if rep.busy { "Preparing..." } else { "Prepare Report" },
            BtnKind::Primary,
            !rep.busy,
            p,
            move |_, w, cx| e_prep(UiAction::PrepareReport, w, cx),
        ));
    }

    let sheet = div()
        .id("modal-report")
        .w(px(620.0))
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
        .child(body)
        .child(footer);

    div().child(sheet)
}
