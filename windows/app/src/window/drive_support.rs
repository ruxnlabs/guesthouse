//! Whether the system on a drive's partitions can be set up to draw with the host's card, as a badge
//! and a line, in New machine's list of drives and on a drive machine's Storage; the buttons that set
//! it up or take the setup out; and the dialog that lists every change before it's made.

use guesthouse_control::{DriveCheck, HostDrive, Machine, State, Support};
use windows_reactor::*;

use super::parts::*;
use crate::app::{DriveChecks, DriveMessage, Main, Message, SetupAsk, drive_candidate};

/// A short word for where it stands, in a pill: green when it can be set up, amber when it isn't
/// known, red when it can't.
fn badge(check: &DriveCheck) -> Border {
    let brush = match check.support {
        Support::Supported => ThemeBrush::SystemSuccess,
        Support::Unknown => ThemeBrush::SystemCaution,
        Support::NotSupported => ThemeBrush::SystemCritical,
    };
    Border::new()
        .background(ThemeBrush::CardBackground)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(1.0)
        .corner_radius(12.0)
        .padding(Thickness::new(10.0, 3.0, 12.0, 4.0))
        .horizontal_alignment(HorizontalAlignment::Left)
        .vertical_alignment(VerticalAlignment::Center)
        .content(side_by_side((
            Ellipse::new().width(8.0).height(8.0).fill(brush).vertical_alignment(VerticalAlignment::Center),
            TextBlock::new().text(check.badge()).font_size(12.0).font_weight(FontWeight::SEMI_BOLD),
        )))
}

/// What was said of a set of partitions: being looked at, the badge and its line, or why it couldn't
/// be looked at.
fn said(found: Option<&crate::app::DriveSaid>) -> Option<View> {
    Some(match found? {
        None => side_by_side((ring(14.0), caption("Looking at what's installed on it…"))).into(),
        Some(Ok(check)) => StackPanel::new()
            .spacing(4.0)
            .children((badge(check), caption(&check.line())))
            .automation_name(check.line())
            .into(),
        Some(Err(why)) => caption(&format!("What's installed on it couldn't be looked at: {why}")).into(),
    })
}

/// Under a drive's heading in New machine's list: what is on its EFI and Linux partitions.
pub fn drive_line(checks: &DriveChecks, drive: &HostDrive) -> Option<View> {
    said(checks.of(&drive_candidate(drive)?))
}

/// On a drive machine's Storage: what is on its partitions, and setting it up or taking that out.
pub fn machine_rows(main: &Main, machine: &Machine, context: &ViewContext<Main>) -> Vec<View> {
    let Some(source) = machine.drive.clone() else { return Vec::new() };
    let off = machine.state == State::Off && machine.working.is_none();
    let found = main.form.drive_checks.of(&source);
    let supported = matches!(found, Some(Some(Ok(check))) if check.support == Support::Supported);
    let name = machine.name.clone();
    let set_up = button(
        "Set up for Guesthouse…",
        context.message(Message::Drive(DriveMessage::Ask(name.clone(), false))),
        true,
    )
    .is_enabled(off && supported);
    let remove = button(
        "Remove Guesthouse from this system…",
        context.message(Message::Drive(DriveMessage::Ask(name, true))),
        false,
    )
    .is_enabled(off && matches!(found, Some(Some(Ok(_)))));
    let again =
        button("Look again", context.message(Message::Drive(DriveMessage::CheckAgain(source))), false)
            .is_enabled(off);
    let mut lines: Vec<View> = said(found).into_iter().collect();
    if !off {
        lines.push(caption("Its partitions are looked at, set up or set back only while it's off.").into());
    }
    lines.push(caption("Setting it up adds Guesthouse's drivers and Mesa to the system, used only when it runs as a guest; the bare machine starts as before. Every change is listed before it's made, and kept in a list the removal undoes exactly.").into());
    vec![row_with_views("Guesthouse in its system", lines), side_by_side((set_up, remove, again)).into()]
}

fn row_with_views(heading: &str, lines: Vec<View>) -> View {
    StackPanel::new()
        .spacing(6.0)
        .children((strong(heading), StackPanel::new().spacing(6.0).children(lines)))
        .into()
}

/// The setup's dialog: how its one boot is made (the EFI partition only read) and every change in
/// the system, before it's made.
pub fn setup_dialog(ask: &SetupAsk, context: &ViewContext<Main>) -> ContentDialog {
    let title = if ask.remove {
        format!("Take Guesthouse out of {}'s system?", ask.name)
    } else {
        format!("Set up {}'s system for Guesthouse?", ask.name)
    };
    let mut parts: Vec<View> = Vec::new();
    match &ask.plan {
        None => {
            parts.push(side_by_side((ring(16.0), quiet("Asking the service what it would change…"))).into())
        }
        Some(Err(why)) => parts.push(bad(why).into()),
        Some(Ok(plan)) => {
            parts.push(quiet(&plan.check.line()).into());
            parts.push(strong("Its boot: the EFI partition isn't changed").into());
            parts.extend(plan.boot_changes.iter().map(|line| caption(&format!("• {line}")).into()));
            parts.push(
                strong(if plan.remove { "In the system, last change first" } else { "In the system" }).into(),
            );
            parts.extend(plan.system_changes.iter().map(|line| caption(&format!("• {line}")).into()));
            parts.push(quiet("Its next start runs this as root inside the system, then turns the machine off. Start it from here once this says it's ready.").into());
        }
    }
    let ready = matches!(ask.plan, Some(Ok(_)));
    ContentDialog::new()
        .title(title)
        .content(
            ScrollViewer::new().max_height(420.0).content(StackPanel::new().spacing(8.0).children(parts)),
        )
        .primary_button_text(if ask.remove { "Remove it" } else { "Set it up" })
        .is_primary_button_enabled(ready)
        .close_button_text("Cancel")
        .default_button(ContentDialogButton::Close)
        .is_open(true)
        .on_closed(context.callback(|result| Message::Drive(DriveMessage::Answered(result))))
}
