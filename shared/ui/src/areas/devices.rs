//! The Devices, apps and advanced area: USB, processors and memory, app windows, the recipe, the jail, lean machines, Defender exclusions, macOS, Android, the account, starting with the PC, and removing a machine.
//!
//! GTK source to match: `linux/app-gtk/src/settings/` usb, hardware, apps, recipe, jail, lean, scan_exclusions, macos, android, account, starting, remove. The view is `devices_view.rs`; `shared/ui/README.md` says how to add to
//! both.

use crate::model::{AppModel, UiAction};

/// What the area shows for one machine, in `MachineVm::areas.devices`. Each section is an `Option`: a host that
/// leaves it `None` (the Windows app leaves all of them) shows nothing of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DevicesArea {}

/// What the area's controls ask of the host, as `UiAction::Devices`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevicesAction {}

/// The area's text fields, as `TextFieldId::Devices`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DevicesField {}

/// The value a field shows.
pub(crate) fn read_field(_model: &AppModel, field: DevicesField) -> String {
    match field {}
}

/// Keeps what was typed in a field until the host's next model says it too.
pub(crate) fn write_field(_model: &mut AppModel, field: DevicesField, _value: String) {
    match field {}
}

/// What Enter in a field asks for, if anything.
pub(crate) fn submit(field: DevicesField) -> Option<UiAction> {
    match field {}
}
