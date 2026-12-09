//! Send Report, as the GTK app's dialog (`report_dialog/`): the machine and the kind of problem, the
//! guest's logs, what went wrong, and what the report holds. It is sent for an ID where the host sends
//! reports (`ReportSheetVm::send`), or saved to a file; then an issue can be opened for it.

use super::super::PageCx;
use super::super::dialogs::{DialogsAction, DialogsField, ReportSheetVm};
use super::{group_title, note, sheet};
use crate::components::{BtnKind, clickable_btn, copy_line, notice_banner, setting_row, toggle_switch};
use crate::model::UiAction;
use crate::text_input::TextFieldId;
use gpui::{
    AnyElement, Div, InteractiveElement, IntoElement, ListAlignment, ListState, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, div, list, px,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// Reports longer than this render inside a virtualized viewport so scrolling the modal stays fast.
const VIRTUAL_REPORT_LINES: usize = 24;

#[derive(Default)]
struct ReportLinesCache {
    text: String,
    lines: Arc<Vec<String>>,
}

thread_local! {
    static REPORT_CACHE: RefCell<ReportLinesCache> = RefCell::new(ReportLinesCache::default());
    static REPORT_LIST: RefCell<ListState> = RefCell::new(ListState::new(0, ListAlignment::Top, px(80.0)));
}

fn cached_report_lines(text: &str) -> (Arc<Vec<String>>, bool) {
    REPORT_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.text == text {
            return (Arc::clone(&cache.lines), false);
        }
        cache.text.clear();
        cache.text.push_str(text);
        cache.lines = Arc::new(text.lines().map(str::to_owned).collect());
        (Arc::clone(&cache.lines), true)
    })
}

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
const AFTER_SENDING: &str = "Also open a GitHub issue? Your browser opens on one filled in with the report's ID, \
                             what you wrote and a few lines of the app's own log, for you to check before you \
                             post it.";

fn act(action: DialogsAction) -> UiAction {
    UiAction::Dialogs(action)
}

pub(super) fn report(report: &ReportSheetVm, cx: &PageCx) -> Stateful<Div> {
    let p = cx.p;
    let sending = report.send.as_ref().is_some_and(|send| send.sending);
    let sent = report.send.as_ref().and_then(|send| send.id.clone());
    let open = report.saved.is_none() && sent.is_none() && !sending;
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
    let problem = report.send.as_ref().and_then(|send| send.problem.clone());
    if let Some(id) = &sent {
        let said = format!("Sent. The report's ID is {id}. Mention it wherever you talk about this problem.");
        body = body
            .child(notice_banner(&said, false, p).flex_shrink_0())
            .child(copy_line("rep-id", id, p, cx.on(UiAction::CopyText(id.clone()))))
            .child(note(AFTER_SENDING, p));
    } else if let Some(path) = &report.saved {
        body = body
            .child(notice_banner(&format!("Saved to {path}"), false, p).flex_shrink_0())
            .child(note(AFTER_SAVING, p));
    } else if let Some(problem) = &problem {
        body = body.child(notice_banner(problem, true, p).flex_shrink_0());
    } else if let Some(thin) = &report.thin {
        body = body.child(notice_banner(thin, false, p).flex_shrink_0());
    }
    let machines = cx.choices("rep-machine", &report.machines, report.machine, open, |n| {
        act(DialogsAction::ReportMachine(n))
    });
    let kinds =
        cx.choices("rep-kind", &report.kinds, report.kind, open, |n| act(DialogsAction::ReportKind(n)));
    let (report_lines, changed) = cached_report_lines(&report.contents);
    let preview: AnyElement = if report_lines.len() > VIRTUAL_REPORT_LINES {
        if changed {
            REPORT_LIST.with(|state| state.borrow().reset(report_lines.len()));
        } else {
            REPORT_LIST.with(|state| {
                let state = state.borrow();
                if state.item_count() != report_lines.len() {
                    state.reset(report_lines.len());
                }
            });
        }
        let list_state = REPORT_LIST.with(|state| state.borrow().clone());
        let list_lines = Arc::clone(&report_lines);
        let emit = cx.emitter();
        let palette = *p;
        div()
            .id("rep-contents-scroll")
            .h(px(220.0))
            .w_full()
            .overflow_hidden()
            .rounded(px(8.0))
            .bg(p.surface0)
            .p(px(10.0))
            .font_family(crate::theme::monospace_family())
            .text_size(px(11.5))
            .text_color(p.subtext)
            .child(
                list(list_state, move |ix, _, _| {
                    let line = &list_lines[ix];
                    let copied = line.clone();
                    let emit_line = Rc::clone(&emit);
                    copy_line(("report-line", ix), line, &palette, move |_, w, cx| {
                        emit_line(UiAction::CopyText(copied.clone()), w, cx)
                    })
                    .into_any_element()
                })
                .size_full(),
            )
            .into_any_element()
    } else {
        div()
            .rounded(px(8.0))
            .bg(p.surface0)
            .p(px(10.0))
            .font_family(crate::theme::monospace_family())
            .text_size(px(11.5))
            .text_color(p.subtext)
            .children(report_lines.iter().enumerate().map(|(n, line)| {
                copy_line(("report-line", n), line, p, cx.on(UiAction::CopyText(line.clone())))
            }))
            .into_any_element()
    };
    let copy_lines = Arc::clone(&report_lines);
    let emit_copy = cx.emitter();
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
            move |_, w, cx| emit_copy(UiAction::CopyText(copy_lines.join("\n")), w, cx),
        )))
        .child(preview);
    let mut footer = div().w_full().flex().flex_wrap().justify_end().gap(px(8.0));
    match (&report.saved, &sent) {
        (None, None) => {
            let save_kind = if report.send.is_some() { BtnKind::Secondary } else { BtnKind::Primary };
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
                    save_kind,
                    report.ready && !sending,
                    p,
                    cx.on(act(DialogsAction::SaveReport)),
                ));
            if report.send.is_some() {
                footer = footer.child(clickable_btn(
                    "rep-send",
                    if sending { "Sending…" } else { "Send" },
                    BtnKind::Primary,
                    report.ready && !sending,
                    p,
                    cx.on(act(DialogsAction::SendReport)),
                ));
            }
        }
        _ => {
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
