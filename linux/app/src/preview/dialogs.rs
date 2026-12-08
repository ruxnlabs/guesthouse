//! The Dialogs area's preview stages: each a name for `GUESTHOUSE_APP_PREVIEW` and what it does to
//! the app with the made-up machines (`preview/mod.rs`). A preview's jobs never run, so a stage
//! fills in what a job would have read.

use super::Stage;
use crate::actions::dialogs::{Open, open_report};
use crate::app::App;
use guesthouse_app_core::report::Collection;
use guesthouse_app_core::report::collect::{Item, Missing};
use guesthouse_ui::UiAction;
use guesthouse_ui::areas::dialogs::DialogsAction;

const LOG: &str = "12:00:01 app: guesthouse started\n12:00:02 app: read 3 machines\n12:00:05 start w11: \
                   the card is free\n12:00:09 start w11: QEMU started\n12:01:30 app: w11 is running";

pub const STAGES: &[Stage] = &[
    ("menu", |app| app.more_menu_open = true),
    ("about", |app| act(app, DialogsAction::OpenAbout)),
    ("shortcuts", |app| act(app, DialogsAction::OpenShortcuts)),
    ("log", |app| app.areas.dialogs.open = Some(Open::Log(Some(LOG.to_owned()), 1))),
    ("log-empty", |app| app.areas.dialogs.open = Some(Open::Log(Some(String::new()), 1))),
    ("report", |app| report(app, false)),
    ("report-gathering", |app| open_report(app)),
    ("report-saved", |app| report(app, true)),
];

fn act(app: &mut App, action: DialogsAction) {
    crate::actions::act(app, UiAction::Dialogs(action));
}

/// The report about the Windows machine, as gathered: thin, as it never ran.
fn report(app: &mut App, saved: bool) {
    open_report(app);
    let Some(Open::Report(report)) = &mut app.areas.dialogs.open else { return };
    report.machine = 0;
    let mut collection = Collection { machine: Some("w11".into()), ..Collection::default() };
    for name in ["guesthouse.log", "host/facts.txt", "host/checks.txt", "machine/w11.json"] {
        collection.items.push(Item { name: name.into(), text: String::new() });
    }
    collection.missing.push(Missing {
        name: "machine/last-run".into(),
        reason: "the machine hasn't run yet".into(),
        how: None,
    });
    report.collected = Some(collection);
    if saved {
        report.description = "The picture froze after a minute".into();
        report.saved = Some("/home/you/guesthouse-report-20261207-120000.tar.zst".into());
    }
}
