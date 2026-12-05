//! Report a problem, a page of its own with Back in the title bar to where it was opened from, and
//! what it and New machine (`new_machine.rs`) are both made of.

use std::rc::Rc;

use guesthouse_control::report::{KEPT_DAYS, ProblemKind, stage::size_words};
use windows_reactor::*;

use super::parts::*;
use crate::app::{Main, Message, Ready, ReportStage};

/// The widest a form is.
pub(super) const FORM_WIDTH: f64 = 900.0;

/// A form's heading and the line under it.
pub(super) fn heading(text: &str, line: &str) -> View {
    StackPanel::new()
        .spacing(2.0)
        .margin(Thickness::new(0.0, 12.0, 0.0, 0.0))
        .children((title(text), quiet(line)))
        .into()
}

/// A section of a form: its heading over a card of its rows.
pub(super) fn titled(heading: &str, rows: Vec<View>) -> View {
    StackPanel::new().spacing(8.0).children((strong(heading), group(rows))).into()
}

// ---- Report a problem ----

/// What goes in a report, and what never does, said before it's made.
const REPORT_ABOUT: &str = "A report is what the developer needs to see what went wrong: the service's log, this PC's \
     Windows version and whether the services Guesthouse needs are running, the Hyper-V events about \
     Guesthouse's machines, and for a machine you pick, its settings, its snapshots' list and its events. \
     Never a guest's password or screen key, its disks, or what it holds.";

/// The report page, which can be reached when the service can't be, too.
pub fn report_page(main: &Main, context: &ViewContext<Main>) -> View {
    let report = &main.report;
    let mut sections: Vec<View> = vec![heading(
        "Report a problem",
        "Prepare makes the report and shows you what's in it. Nothing is sent until you press Send.",
    )];
    match &report.stage {
        ReportStage::Writing { problem } => report_form(main, problem.as_deref(), context, &mut sections),
        ReportStage::Preparing => sections.push(
            StackPanel::new()
                .spacing(8.0)
                .children((
                    strong("Making the report"),
                    ProgressBar::new().is_indeterminate(true),
                    caption("Asking the service for its files, taking out names, and packing them."),
                ))
                .into(),
        ),
        ReportStage::Ready(ready) => report_ready(ready, context, &mut sections),
    }
    scrolled(sections, FORM_WIDTH)
}

fn report_form(main: &Main, problem: Option<&str>, context: &ViewContext<Main>, sections: &mut Vec<View>) {
    let report = &main.report;
    let names: Vec<&str> = main
        .status()
        .map(|status| crate::app::reportable(&status.machines).map(|machine| machine.name.as_str()).collect())
        .unwrap_or_default();
    let mut machines: Vec<String> = vec!["None, the PC itself".to_owned()];
    machines.extend(names.iter().map(|name| (*name).to_owned()));
    let chosen = report
        .machine
        .as_deref()
        .and_then(|machine| names.iter().position(|name| *name == machine))
        .map_or(0, |at| at + 1);
    let machine = ComboBox::new()
        .items_source(machines)
        .selected_index(Some(chosen))
        .width(280.0)
        .automation_name("Machine")
        .on_selection_changed(context.callback(Message::ReportMachine));
    let kinds: Vec<String> = ProblemKind::ALL.iter().map(|kind| kind.label().to_owned()).collect();
    let kind = ComboBox::new()
        .items_source(kinds)
        .selected_index(ProblemKind::ALL.iter().position(|kind| *kind == report.kind))
        .width(280.0)
        .automation_name("Kind of problem")
        .on_selection_changed(context.callback(Message::ReportKind));
    let what = TextBox::new()
        .placeholder_text("What you did, what you expected, and what happened instead")
        .text(report.what.as_str())
        .accepts_return(true)
        .text_wrapping(TextWrapping::Wrap)
        .height(140.0)
        .automation_name("What went wrong")
        .element_ref(&main.focus)
        .on_text_changed(context.callback(|text: Rc<str>| Message::ReportWhat(text.to_string())));
    let contact = TextBox::new()
        .placeholder_text("An email or a name, if you'd like an answer")
        .text(report.contact.as_str())
        .width(280.0)
        .automation_name("Contact")
        .on_text_changed(context.callback(|text: Rc<str>| Message::ReportContact(text.to_string())));
    sections.push(titled(
        "The problem",
        vec![
            row(
                "Machine",
                &["The machine it's about, if it's about one. Its settings and events go in the report."],
                Some(machine.into()),
            ),
            row("Kind", &[], Some(kind.into())),
            row_under("What went wrong", "In your own words.", what.into()),
            row(
                "Contact",
                &["Optional. It goes to the developer with the report, and not in a public issue."],
                Some(contact.into()),
            ),
        ],
    ));
    sections.push(caption(&format!("{REPORT_ABOUT} It's kept {KEPT_DAYS} days.")).into());
    if let Some(problem) = problem {
        sections.push(
            InfoBar::new()
                .is_open(true)
                .is_closable(false)
                .severity(InfoBarSeverity::Error)
                .title("The report wasn't made")
                .message(problem)
                .into(),
        );
    }
    sections.push(
        button("Prepare", context.message(Message::ReportPrepare), true)
            .horizontal_alignment(HorizontalAlignment::Left)
            .into(),
    );
}

fn report_ready(ready: &Ready, context: &ViewContext<Main>, sections: &mut Vec<View>) {
    let prepared = &ready.prepared;
    let sent = ready.id.is_some();
    let file_words = format!("{} files, {} packed.", prepared.files.len(), size_words(prepared.bytes));
    let intro = if sent {
        "It's sent."
    } else {
        "This is everything in the report. Send posts it to the developer, who reads it and deletes it \
         after 30 days. Save puts a copy where you choose, to attach to an issue yourself."
    };
    sections.push(StackPanel::new().spacing(4.0).children((strong(&file_words), caption(intro))).into());
    let files: Vec<View> =
        prepared.files.iter().map(|(name, bytes)| row(name, &[&size_words(*bytes as u64)], None)).collect();
    sections.push(titled("In the report", files));
    if !prepared.missing.is_empty() {
        let missing: Vec<View> =
            prepared.missing.iter().map(|(name, reason)| row(name, &[reason], None)).collect();
        sections.push(titled("Not in it", missing));
    }
    if let Some(id) = &ready.id {
        sections.push(
            InfoBar::new()
                .is_open(true)
                .is_closable(false)
                .severity(InfoBarSeverity::Success)
                .title("Sent")
                .message(format!(
                    "The report's ID is {id}. Give it to the developer, or open an issue with it."
                ))
                .into(),
        );
        sections.push(
            side_by_side((
                TextBlock::new()
                    .text(id.as_str())
                    .font_family(MONO)
                    .is_text_selection_enabled(true)
                    .vertical_alignment(VerticalAlignment::Center),
                button("Copy", context.message(Message::Copy(id.clone())), false)
                    .automation_name("Copy the report's ID"),
                button("Open an issue", context.message(Message::ReportIssue), true),
            ))
            .into(),
        );
        sections.push(
            caption("The issue holds only the ID and what sorts the report, as an issue is public.").into(),
        );
    }
    if let Some(problem) = &ready.problem {
        sections.push(
            InfoBar::new()
                .is_open(true)
                .is_closable(false)
                .severity(InfoBarSeverity::Error)
                .title("That didn't work")
                .message(problem.as_str())
                .into(),
        );
    }
    if let Some(saved) = &ready.saved {
        sections.push(caption(&format!("A copy is saved as {saved}.")).into());
    }
    let mut buttons: Vec<View> = Vec::new();
    if !sent {
        buttons.push(
            button("Send", context.message(Message::ReportSend), true).is_enabled(!ready.sending).into(),
        );
    }
    buttons
        .push(button("Save…", context.message(Message::ReportSave), false).is_enabled(!ready.sending).into());
    buttons.push(
        button("Start over", context.message(Message::ReportStartOver), false)
            .is_enabled(!ready.sending)
            .into(),
    );
    if ready.sending {
        buttons.push(ring(20.0).into());
        buttons.push(caption("Sending.").vertical_alignment(VerticalAlignment::Center).into());
    }
    sections.push(side_by_side(buttons).into());
}
