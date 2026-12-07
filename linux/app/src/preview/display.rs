//! The Display area's preview stages: each a name for `GUESTHOUSE_APP_PREVIEW` and what it does to
//! the app with the made-up machines (`preview/mod.rs`).

use super::Stage;
use guesthouse_ui::TabId;

pub const STAGES: &[Stage] = &[
    ("display", |app| app.tab = TabId::Display),
    ("display-busy", |app| {
        app.tab = TabId::Display;
        if let Some(entry) = app.entry_mut("w11") {
            entry.status.busy = true;
        }
    }),
];
