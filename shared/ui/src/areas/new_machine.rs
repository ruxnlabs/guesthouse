//! The New Machine and first run area: New Machine's kinds, recipes, macOS and Android, and first-run setup with its checks and the NVIDIA driver.
//!
//! GTK source to match: `linux/app-gtk/src/` new_machine/, wizard/, recipe_dialog.rs, driver_row.rs, disk_place_row.rs. The view is `new_machine_view.rs`; `shared/ui/README.md` says how to add to
//! both.

use crate::model::{AppModel, UiAction};

/// What the area shows for the whole app, in `AppModel::areas.new_machine`. Each section is an `Option`: a host that
/// leaves it `None` (the Windows app leaves all of them) shows nothing of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewMachineArea {}

/// What the area's controls ask of the host, as `UiAction::NewMachine`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewMachineAction {}

/// The area's text fields, as `TextFieldId::NewMachine`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NewMachineField {}

/// The value a field shows.
pub(crate) fn read_field(_model: &AppModel, field: NewMachineField) -> String {
    match field {}
}

/// Keeps what was typed in a field until the host's next model says it too.
pub(crate) fn write_field(_model: &mut AppModel, field: NewMachineField, _value: String) {
    match field {}
}

/// What Enter in a field asks for, if anything.
pub(crate) fn submit(field: NewMachineField) -> Option<UiAction> {
    match field {}
}
