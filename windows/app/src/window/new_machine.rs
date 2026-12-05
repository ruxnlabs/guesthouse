//! New machine: what to make, as tiles; for a Linux, its desktop, as tiles; then its details,
//! grouped. Beside them on a wide window, under them on a narrow one, what will happen in plain
//! words and what's still missing, with Make it. Once it's pressed, the making shows in place at
//! the top: the service's log, and a bar while it says how far a download has got.

use std::rc::Rc;

use guesthouse_control::Desktop;
use guesthouse_control::report::stage::size_words;
use windows_reactor::*;

use super::forms::{FORM_WIDTH, heading, titled};
use super::parts::*;
use super::settings::{CARD_NOTE, card_box, tpm_words};
use crate::app::{
    CHOICES, Choice, DESKTOPS, EDITIONS, FolderFor, Form, Main, Making, Message, downloading, plan,
};

/// The summary's column on a wide window, its margin at the right in it.
const SUMMARY_WIDTH: f64 = 380.0;
/// The least a tile is wide, which says how many go in a row.
const TILE_LEAST: f64 = 150.0;

/// The experimental words a machine from a drive has, under the page's heading.
const DRIVE_WORDS: &str = "Experimental. It starts the system installed on partitions of this PC's own, as a guest, \
     with no disk of its own. The drive's other partitions stay this PC's. Guesthouse has to run as administrator \
     to make or start one, as it reads and writes the partitions themselves.";

pub fn page(main: &Main, context: &ViewContext<Main>) -> View {
    let form = &main.form;
    let line = if form.starts_from_drive() {
        DRIVE_WORDS
    } else {
        "Choose what to make, then its details. Nothing is made until you press Make it."
    };
    let mut parts: Vec<View> = vec![heading("New machine", line)];
    if let Some(making) = &main.making {
        parts.push(making_view(making, form.starts_from_drive()));
    }
    parts.push(choices(main, context));
    if let Some(choice) = form.choice {
        if choice.linux() {
            parts.push(desktops(main, context));
        }
        details(main, choice, context, &mut parts);
    }
    if !main.layout.wide {
        parts.push(summary(main, context));
        return scrolled(parts, FORM_WIDTH);
    }
    let side = ScrollViewer::new().horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled).content(
        Border::new()
            .margin(Thickness::new(0.0, 20.0, SIDE, 32.0))
            .vertical_alignment(VerticalAlignment::Top)
            .content(summary(main, context)),
    );
    Grid::new()
        // The summary beside the form however wide the window is, and the room past it empty.
        .columns([
            GridLength::STAR.max(FORM_WIDTH + 2.0 * SIDE),
            GridLength::Pixel(SUMMARY_WIDTH),
            GridLength::Auto,
        ])
        .children((Border::new().content(scrolled(parts, FORM_WIDTH)), side.grid_column(1)))
        .into()
}

/// How many tiles of `count` go in a row, by the room the form has.
fn columns(main: &Main, count: usize) -> usize {
    let room = match (main.layout.wide, main.layout.narrow) {
        (true, _) => 760.0,
        (false, false) => 820.0,
        (false, true) => 640.0,
    };
    ((room / TILE_LEAST) as usize).clamp(1, count.max(1))
}

/// The tile of a choice.
fn choice_tile(choice: Choice) -> (&'static str, Option<&'static str>) {
    match choice {
        Choice::Distro(_) => (glyph::DOWNLOAD, None),
        Choice::Windows => (glyph::WINDOWS, None),
        Choice::LinuxIso => (glyph::DISC, None),
        Choice::Drive => (glyph::DRIVE, Some("experimental")),
    }
}

/// What to make: the distributions Guesthouse downloads, then what's made from the person's own.
fn choices(main: &Main, context: &ViewContext<Main>) -> View {
    let form = &main.form;
    let enabled = !main.busy();
    // The page's focus starts on the tile chosen, or the first.
    let focused = form.choice.unwrap_or(CHOICES[0]);
    let tile = |choice: Choice| -> Border {
        let (glyph, badge) = choice_tile(choice);
        let name = match choice {
            // The experimental word is the badge's.
            Choice::Drive => "Start from a drive",
            choice => choice.title(),
        };
        Tile { glyph, name, line: choice.line(), badge, chosen: form.choice == Some(choice) }.view(
            enabled,
            context.message(Message::Choose(choice)),
            (choice == focused).then_some(&main.focus),
        )
    };
    let (fetched, own): (Vec<Choice>, Vec<Choice>) =
        CHOICES.iter().partition(|choice| matches!(choice, Choice::Distro(_)));
    let fetched: Vec<Border> = fetched.into_iter().map(tile).collect();
    let own: Vec<Border> = own.into_iter().map(tile).collect();
    let (fetched_columns, own_columns) = (columns(main, fetched.len()), columns(main, own.len()));
    StackPanel::new()
        .spacing(8.0)
        .children((
            strong("What to make"),
            caption("Guesthouse downloads these itself, checks each against its distribution's signed list, and installs it with no questions."),
            tiles(fetched, fetched_columns),
            caption("Or from what you have.").margin(Thickness::new(0.0, 6.0, 0.0, 0.0)),
            tiles(own, own_columns),
        ))
        .into()
}

/// A desktop's tile: its glyph, the line under its name, and whether it's new.
fn desktop_tile(
    desktop: Option<Desktop>,
) -> (&'static str, &'static str, &'static str, Option<&'static str>) {
    match desktop {
        None => (glyph::TERMINAL, "None", "A server, reached by SSH", None),
        Some(Desktop::Gnome) => (glyph::MONITOR, "GNOME", "A full desktop", None),
        Some(Desktop::Plasma) => (glyph::MONITOR, "KDE Plasma", "A full desktop", None),
        Some(Desktop::Sway) => (glyph::TILES, "Sway", "A tiling desktop, on wlroots", Some("new")),
        Some(Desktop::Hyprland) => (glyph::TILES, "Hyprland", "A tiling desktop", Some("new")),
    }
}

fn desktops(main: &Main, context: &ViewContext<Main>) -> View {
    let form = &main.form;
    let enabled = !main.busy();
    let shown: Vec<Border> = DESKTOPS
        .iter()
        .enumerate()
        .map(|(index, (_, desktop))| {
            let (glyph, name, line, badge) = desktop_tile(*desktop);
            Tile { glyph, name, line, badge, chosen: form.desktop == index }.view(
                enabled,
                context.message(Message::Desktop(Some(index))),
                None,
            )
        })
        .collect();
    let packages = match form.choice {
        Some(Choice::Distro(distro)) => format!("{}'s own packages", distro.name()),
        _ => "the distribution's own packages".to_owned(),
    };
    let columns = columns(main, shown.len());
    StackPanel::new()
        .spacing(8.0)
        .children((
            strong("Desktop"),
            caption(&format!("From {packages}, drawn by this PC's card and shown by Open screen.")),
            tiles(shown, columns),
        ))
        .into()
}

/// The details of a machine of `choice`, grouped: the machine, its partitions for a drive, its
/// size, its card and its devices.
fn details(main: &Main, choice: Choice, context: &ViewContext<Main>, parts: &mut Vec<View>) {
    let form = &main.form;
    let busy = main.busy();
    let drive = choice == Choice::Drive;
    let taken = main.machine_names();
    let mut machine = vec![name_row(form, &taken, busy, context)];
    if choice.takes_image() {
        machine.push(image_row(form, choice, busy, context));
    }
    if choice == Choice::Windows {
        machine.push(edition_row(form, busy, context));
    }
    if !drive {
        machine.push(user_row(form, busy, context));
        machine.push(location_row(form, busy, context));
    }
    parts.push(titled("Machine", machine));
    if drive {
        parts.push(titled("Partitions", drive_rows(form, busy, context)));
    }
    parts.push(titled("Size", vec![sizes(form, drive, busy, context)]));
    let cards = card_box(main, &main.card_choices(), &form.card, !busy, context.callback(Message::Card));
    let card_words = if drive {
        "Given to it by GPU-PV once it runs. The system on the partitions draws with it only if it has Guesthouse's guest drivers; without them it shows its desktop as before, drawn by the processor."
    } else {
        CARD_NOTE
    };
    parts.push(titled("Graphics", vec![row("Card", &[card_words], Some(cards))]));
    let mut devices = Vec::new();
    if choice == Choice::Windows {
        devices.push(row(
            "TPM",
            &[tpm_words(None)],
            Some(toggle("TPM", form.tpm, !busy, context.callback(Message::Tpm))),
        ));
    }
    devices.push(row(
        "Network",
        &[if drive {
            "Through Windows' own network for its machines."
        } else {
            "Through Windows' own network for its machines. Without it the guest has no address to reach it on."
        }],
        Some(toggle("Network", form.network, !busy, context.callback(Message::Network))),
    ));
    if !drive {
        devices.push(share_row(form, choice, busy, context));
    }
    parts.push(titled("Devices", devices));
}

fn name_row(form: &Form, taken: &[String], busy: bool, context: &ViewContext<Main>) -> View {
    let name = form.name.trim();
    let hint = if !name.is_empty() && !guesthouse_control::valid_name(name) {
        bad("Only letters, digits, - and _, up to 40.")
    } else if taken.iter().any(|other| other.eq_ignore_ascii_case(name)) {
        bad("Another machine has this name.")
    } else {
        caption("Letters, digits, - and _, up to 40.")
    };
    let box_ = TextBox::new()
        .placeholder_text("A name")
        .text(form.name.as_str())
        .width(260.0)
        .is_enabled(!busy)
        .automation_name("Name")
        .on_text_changed(context.callback(|text: Rc<str>| Message::Name(text.to_string())));
    row_with("Name", hint, None, Some(box_.into()))
}

fn image_row(form: &Form, choice: Choice, busy: bool, context: &ViewContext<Main>) -> View {
    let (placeholder, line) = if choice == Choice::Windows {
        (
            "A path to an ISO, install.wim or install.esd",
            "A Windows 11 ISO, or its install.wim or install.esd.",
        )
    } else {
        ("A path to an ISO", "An Ubuntu Server or Fedora Server installer ISO.")
    };
    let image = Grid::new().columns([GridLength::STAR, GridLength::Auto]).column_spacing(8.0).children((
        TextBox::new()
            .placeholder_text(placeholder)
            .text(form.image.as_str())
            .is_enabled(!busy)
            .automation_name("Image")
            .on_text_changed(context.callback(|text: Rc<str>| Message::Image(text.to_string()))),
        button("Browse…", context.message(Message::Browse), false)
            .automation_name("Browse for the image")
            .is_enabled(!busy)
            .grid_column(1),
    ));
    row_under("Image", line, image.into())
}

fn edition_row(form: &Form, busy: bool, context: &ViewContext<Main>) -> View {
    let editions: Vec<String> =
        EDITIONS
            .iter()
            .map(|edition| {
                if edition.is_empty() {
                    "Pro, or the image's first".to_owned()
                } else {
                    (*edition).to_owned()
                }
            })
            .collect();
    let edition = ComboBox::new()
        .items_source(editions)
        .selected_index(Some(form.edition))
        .is_enabled(!busy)
        .width(260.0)
        .automation_name("Edition")
        .on_selection_changed(context.callback(Message::Edition));
    row("Edition", &["Which of the image's editions to install."], Some(edition.into()))
}

fn user_row(form: &Form, busy: bool, context: &ViewContext<Main>) -> View {
    let problem = guesthouse_control::user_problem(form.user.trim());
    let user = TextBox::new()
        .placeholder_text(guesthouse_control::DEFAULT_USER)
        .text(form.user.as_str())
        .width(260.0)
        .is_enabled(!busy)
        .automation_name("User")
        .on_text_changed(context.callback(|text: Rc<str>| Message::User(text.to_string())));
    let under = match &problem {
        Some(problem) => bad(problem),
        None => caption("The guest's administrator. Its password is made for it."),
    };
    row_with("User", under, None, Some(user.into()))
}

fn location_row(form: &Form, busy: bool, context: &ViewContext<Main>) -> View {
    let location = Grid::new().columns([GridLength::STAR, GridLength::Auto]).column_spacing(8.0).children((
        TextBox::new()
            .placeholder_text("Empty keeps it where the service keeps machines")
            .text(form.location.as_str())
            .is_enabled(!busy)
            .automation_name("Location")
            .on_text_changed(context.callback(|text: Rc<str>| Message::Location(text.to_string()))),
        button("Browse…", context.message(Message::BrowseFolder(FolderFor::Location)), false)
            .automation_name("Browse for the location")
            .is_enabled(!busy)
            .grid_column(1),
    ));
    row_under(
        "Location",
        "A folder on one of this PC's own drives. Its disks go in a folder of the machine's name there, and can be moved later.",
        location.into(),
    )
}

/// Memory, processors and the disk, side by side, each box with its name over it.
fn sizes(form: &Form, drive: bool, busy: bool, context: &ViewContext<Main>) -> View {
    let number = |name: &str, value: Option<f64>, step: f64, changed: Callback<Option<f64>>| -> View {
        number_box(name, value, step, !busy, changed).width(170.0).header(caption(name)).into()
    };
    let mut boxes = vec![
        number("Memory (MB)", form.memory_mb, 1024.0, context.callback(Message::Memory)),
        number("Processors", form.processors, 1.0, context.callback(Message::Processors)),
    ];
    let mut line = "Memory is taken from this PC while the machine runs.";
    if !drive {
        boxes.push(number("Disk (GB)", form.size_gb, 16.0, context.callback(Message::Size)));
        line =
            "Memory is taken from this PC while the machine runs. The disk only takes what the guest writes.";
    }
    StackPanel::new()
        .spacing(10.0)
        .margin(Thickness::new(0.0, 14.0, 0.0, 16.0))
        .children((side_by_side(boxes).spacing(12.0), caption(line)))
        .into()
}

fn share_row(form: &Form, choice: Choice, busy: bool, context: &ViewContext<Main>) -> View {
    let share = StackPanel::new().spacing(8.0).children((
        Grid::new().columns([GridLength::STAR, GridLength::Auto]).column_spacing(8.0).children((
            TextBox::new()
                .placeholder_text("None. A folder of this PC's to share")
                .text(form.share_folder.as_str())
                .is_enabled(!busy)
                .automation_name("Shared folder")
                .on_text_changed(context.callback(|text: Rc<str>| Message::ShareFolder(text.to_string()))),
            button("Browse…", context.message(Message::BrowseFolder(FolderFor::Form)), false)
                .automation_name("Browse for the shared folder")
                .is_enabled(!busy)
                .grid_column(1),
        )),
        CheckBox::new()
            .content("Read-only")
            .automation_name("Read-only")
            .is_checked(form.share_read_only)
            .is_enabled(!busy)
            .on_is_checked_changed(context.callback(Message::ShareReadOnly)),
    ));
    let line = if choice == Choice::Windows {
        "On the guest's desktop as Shared folder. The machine's own account is let into the folder."
    } else {
        "At /mnt/shared in the guest. The machine's own account is let into the folder."
    };
    row_under("Shared folder", line, share.into())
}

/// The partitions of each of this PC's drives, to choose from: those Windows has mounted are shown
/// and can't be chosen.
fn drive_rows(form: &Form, busy: bool, context: &ViewContext<Main>) -> Vec<View> {
    let drives = match &form.drives {
        None => return vec![row("Looking at this PC's drives", &[], Some(ring(20.0).into()))],
        Some(Err(why)) => return vec![row("This PC's drives can't be listed", &[why], None)],
        Some(Ok(drives)) => drives,
    };
    let mut rows: Vec<View> = vec![
        caption("Choose its EFI partition and its system's partitions, all on one drive. The guest reads and writes them in place while it runs, and Windows can't use them meanwhile. Start it from Guesthouse run as administrator.")
            .margin(Thickness::new(0.0, 12.0, 0.0, 4.0))
            .into(),
    ];
    for drive in drives {
        rows.push(
            strong(&format!("{} (drive {}, {})", drive.name, drive.number, size_words(drive.size)))
                .margin(Thickness::new(0.0, 10.0, 0.0, 0.0))
                .into(),
        );
        rows.extend(super::drive_support::drive_line(&form.drive_checks, drive));
        if drive.windows {
            rows.push(
                caption("Windows runs from this drive, so none of its partitions can be chosen.").into(),
            );
        }
        for partition in &drive.partitions {
            let mounted = !partition.mounted.is_empty();
            let mut words = format!("{}, {}", partition.kind, size_words(partition.size));
            if !partition.name.is_empty() {
                words.push_str(&format!(", \"{}\"", partition.name));
            }
            if mounted {
                words.push_str(&format!(
                    ". Windows has it at {}, so it stays Windows'.",
                    partition.mounted.join(", ")
                ));
            }
            let chosen = form.drive == Some(drive.number) && form.partitions.contains(&partition.number);
            let (number, part) = (drive.number, partition.number);
            let check = CheckBox::new()
                .is_checked(chosen)
                .is_enabled(!busy && !mounted && !drive.windows)
                .automation_name(format!("Partition {part} of drive {number}"))
                .on_is_checked_changed(
                    context.callback(move |on: Option<bool>| Message::DrivePartition(number, part, on)),
                );
            rows.push(row(&format!("Partition {part}"), &[&words], Some(check.into())));
        }
    }
    rows
}

/// What will happen, a step a line, what's still missing, and Make it.
fn summary(main: &Main, context: &ViewContext<Main>) -> View {
    let form = &main.form;
    let busy = main.busy();
    let missing = form.missing(&main.machine_names());
    let steps: Vec<View> = plan(form)
        .iter()
        .enumerate()
        .map(|(n, step)| -> View {
            if form.choice.is_none() {
                return quiet(step).into();
            }
            Grid::new()
                .columns([GridLength::Pixel(20.0), GridLength::STAR])
                .children((
                    caption(&format!("{}.", n + 1)).foreground(ThemeBrush::AccentText),
                    TextBlock::new().text(step.as_str()).text_wrapping(TextWrapping::Wrap).grid_column(1),
                ))
                .into()
        })
        .collect();
    let title = match form.choice {
        Some(Choice::Distro(distro)) => format!("{} {}", crate::app::release(distro), desktop_words(form)),
        Some(Choice::Drive) => "From a drive".to_owned(),
        Some(choice) => format!("{} {}", choice.title(), desktop_words(form)),
        None => "Nothing chosen yet".to_owned(),
    };
    let mut body: Vec<View> = vec![StackPanel::new().spacing(8.0).children(steps).into()];
    let ready = !busy && missing.is_empty() && form.machine().is_some();
    if !missing.is_empty() && form.choice.is_some() {
        let mut needed: Vec<View> = vec![strong("Still needed").into()];
        needed.extend(missing.iter().map(|line| -> View {
            side_by_side((icon(glyph::WARNING, 12.0).foreground(ThemeBrush::SystemCaution), caption(line)))
                .into()
        }));
        body.push(StackPanel::new().spacing(4.0).children(needed).into());
    }
    let make = button("Make it", context.message(Message::Create), true)
        .is_enabled(ready)
        .horizontal_alignment(HorizontalAlignment::Stretch);
    body.push(make.into());
    if busy {
        body.push(caption("Making it. Its log is at the top of the form.").into());
    }
    panel(title.trim(), Some("What happens"), None, body)
}

/// How the summary's title says the desktop: "with Sway", "as a server", or nothing for Windows.
fn desktop_words(form: &Form) -> String {
    match (form.choice, form.desktop()) {
        (Some(choice), _) if !choice.linux() => String::new(),
        (_, None) => "as a server".to_owned(),
        (_, Some(desktop)) => format!("with {}", crate::app::desktop_name(desktop)),
    }
}

/// The making of the machine, in place: how it stands, a bar while the service says how far a
/// download has got, and its log.
fn making_view(making: &Making, from_drive: bool) -> View {
    let mut parts: Vec<View> = vec![strong(&format!("Making {}", making.name)).into()];
    match &making.ended {
        None => match downloading(&making.lines) {
            Some(download) => {
                parts.push(ProgressBar::new().maximum(100.0).value(download.done * 100.0).into());
                parts.push(caption(&download.words).into());
            }
            None => parts.push(ProgressBar::new().is_indeterminate(true).into()),
        },
        Some(ended) => parts.push(
            InfoBar::new()
                .is_open(true)
                .is_closable(false)
                .severity(if ended.is_none() { InfoBarSeverity::Success } else { InfoBarSeverity::Error })
                .title(if ended.is_none() { "Made" } else { "Not made" })
                .message(match ended {
                    None if from_drive => "It's on Home. Start it there, from Guesthouse run as administrator, and shut it down from inside the guest.",
                    None => "It's on Home. Start it there, and its first boot sets it up.",
                    Some(why) => why.as_str(),
                })
                .into(),
        ),
    }
    parts.push(
        card(log(&making.lines, "Waiting for the service."))
            .padding(Thickness::new(16.0, 12.0, 16.0, 8.0))
            .into(),
    );
    StackPanel::new().spacing(8.0).children(parts).into()
}
