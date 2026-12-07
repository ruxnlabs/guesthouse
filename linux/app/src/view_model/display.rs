//! What the Display area shows for one machine: the Screen Size row (GTK: `settings/display.rs`), for
//! Windows machines, which only can't be changed while a task runs. Its actions are
//! `actions/display.rs`; the window's side is `shared/ui/src/areas/display.rs`.

use crate::app::{App, Entry};
use guesthouse_app_core::machine::{Kind, SCREENS};
use guesthouse_ui::areas::display::{DisplayArea, ScreenSizeVm};

pub fn fill(_app: &App, entry: &Entry, area: &mut DisplayArea) {
    let machine = &entry.machine;
    area.screen = (machine.kind == Kind::Windows).then(|| ScreenSizeVm {
        sizes: SCREENS.iter().map(|size| (*size).to_owned()).collect(),
        chosen: SCREENS.iter().position(|size| *size == machine.screen).unwrap_or(0),
        can_edit: !entry.status.busy,
    });
}
