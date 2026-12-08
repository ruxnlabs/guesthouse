//! Send Report, as the GTK app's dialog (`report_dialog/`): the machine and the kind of problem, the
//! guest's logs, what went wrong, and what the report holds. This one is never sent: it is saved to a
//! file, and then an issue can be opened for it.

use super::super::PageCx;
use super::super::dialogs::{DialogsAction, DialogsField, ReportSheetVm};
use super::{group_title, note, sheet};
use crate::components::{BtnKind, clickable_btn, copy_line, notice_banner, setting_row, toggle_switch};
use crate::model::UiAction;
use crate::text_input::TextFieldId;
use gpui::{
    Div, InteractiveElement, IntoElement, ParentElement, Stateful, StatefulInteractiveElement, Styled, div,
    px,
};

const SERIAL_NOTE: &str = "What Windows or Linux wrote to its serial port. Turned off, the app's log can still \
                           hold a few of the guest's answers to the app's own scripts.";
const GUEST_LOGS_NOTE: &str = "From a running Windows guest: Guesthouse's own guest logs, display events, the \
                               adapter and its driver, Windows' build, and whether a crash dump was written, by \
                               name, time and size. Never the dump itself, memory or your files. From Android: \
                               the errors and crashes its apps wrote to logcat in its last runs, with e-mail \
                               addresses taken out.";
const WHAT_IS_SAVED: &str = "A report holds the app's log, the chosen machine's logs from its last runs and its \
                             settings, and facts about this PC: its system, GPU, driver and the checks Guesthouse \
                             makes. Your user name, host name and home folder are taken out where they're found, \
                             but logs are free text, so something personal can still be in them.";
const AFTER_SAVING: &str = "Also open a GitHub issue? Your browser opens on one filled in with the report's facts, \
                            what you wrote and a few lines of the app's own log, for you to check before you post \
                            it. Attach the saved report to it.";

fn act(action: DialogsAction) -> UiAction {
    UiAction::Dialogs(action)
}

pub(super) fn report(report: &ReportSheetVm, cx: &PageCx) -> Stateful<Div> {
    let p = cx.p;
    let open = report.saved.is_none();
    let switch = |id: &'static str, on: bool, action: DialogsAction| {
        toggle_switch(id, on, open, p, cx.on(act(action))).into_any_element()
    };
    let field = |id: &'static str, field: DialogsField, value: &str, placeholder: &str| {
        cx.text_field(id, TextFieldId::Dialogs(field), value, placeholder)
    };
    let mut body = div()
        .id("rep-body")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .overflow_x_hidden()
        .pr(px(4.0))
        .flex()
        .flex_col()
        .gap(px(6.0));
    // Once saved, what comes next is said first; until then, whether the report would be thin.
    if let Some(path) = &report.saved {
        body = body
            .child(notice_banner(&format!("Saved to {path}"), false, p).flex_shrink_0())
            .child(note(AFTER_SAVING, p));
    } else if let Some(thin) = &report.thin {
        body = body.child(notice_banner(thin, false, p).flex_shrink_0());
    }
    let machines = cx.choices("rep-machine", &report.machines, report.machine, open, |n| {
        act(DialogsAction::ReportMachine(n))
    });
    let kinds =
        cx.choices("rep-kind", &report.kinds, report.kind, open, |n| act(DialogsAction::ReportKind(n)));
    body = body
        .child(chosen("Machine", machines))
        .child(chosen("Kind of Problem", kinds))
        .child(setting_row(
            "Guest's Serial Log",
            "What the guest wrote to its serial port",
            switch("rep-serial", report.guest_serial, DialogsAction::ToggleGuestSerial),
            p,
        ))
        .child(note(SERIAL_NOTE, p))
        .child(setting_row(
            "Logs From Inside the Guest",
            "From a running Windows guest, or Android's logcat",
            switch("rep-guest-logs", report.guest_logs, DialogsAction::ToggleGuestLogs),
            p,
        ))
        .child(note(GUEST_LOGS_NOTE, p))
        .child(group_title("What Went Wrong", p))
        .child(note("What you did, what you expected, and what happened instead", p).pb(px(0.0)))
        .child(field("rep-what", DialogsField::ReportDescription, &report.description, "What went wrong"))
        .child(group_title("How to Reach You (Optional)", p))
        .child(field("rep-contact", DialogsField::ReportContact, &report.contact, ""))
        .child(group_title("What It Holds", p))
        .child(note(WHAT_IS_SAVED, p).pb(px(0.0)))
        .child(div().flex().justify_end().child(clickable_btn(
            "rep-copy",
            "Copy",
            BtnKind::Secondary,
            !report.contents.is_empty(),
            p,
            cx.on(UiAction::CopyText(report.contents.clone())),
        )))
        .child(
            div()
                .rounded(px(8.0))
                .bg(p.surface0)
                .p(px(10.0))
                .font_family(crate::theme::monospace_family())
                .text_size(px(11.5))
                .text_color(p.subtext)
                .children(report.contents.lines().enumerate().map(|(n, line)| {
                    copy_line(("report-line", n), line, p, cx.on(UiAction::CopyText(line.to_owned())))
                })),
        );
    let mut footer = div().w_full().flex().flex_wrap().justify_end().gap(px(8.0));
    match &report.saved {
        None => {
            footer = footer
                .child(clickable_btn(
                    "rep-cancel",
                    "Cancel",
                    BtnKind::Ghost,
                    true,
                    p,
                    cx.on(UiAction::CloseModal),
                ))
                .child(clickable_btn(
                    "rep-save",
                    "Save to File…",
                    BtnKind::Primary,
                    report.ready,
                    p,
                    cx.on(act(DialogsAction::SaveReport)),
                ));
        }
        Some(_) => {
            footer = footer
                .child(clickable_btn(
                    "rep-close",
                    "Close",
                    BtnKind::Ghost,
                    true,
                    p,
                    cx.on(UiAction::CloseModal),
                ))
                .child(clickable_btn(
                    "rep-issue",
                    "Open an Issue",
                    BtnKind::Primary,
                    true,
                    p,
                    cx.on(act(DialogsAction::OpenReportIssue)),
                ));
        }
    }
    sheet("dlg-report", "Send Report", 580.0, cx).child(body).child(footer)
}

/// A choice's title over its chips.
fn chosen(title: &str, chips: Div) -> Div {
    div()
        .w_full()
        .py(px(6.0))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(div().text_size(px(13.0)).child(title.to_owned()))
        .child(chips)
}
