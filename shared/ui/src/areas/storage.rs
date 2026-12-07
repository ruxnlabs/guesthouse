//! The Storage area: the disk, extra disks, host drives, snapshots, and copies (duplicate, throwaway, export), and import.
//!
//! GTK source to match: `linux/app-gtk/src/settings/` disk, extra_disks, drives, snapshots, copies; `import.rs`. The view is `storage_view.rs`; `shared/ui/README.md` says how to add to
//! both.

use crate::model::{AppModel, UiAction};

/// What the area shows for one machine, in `MachineVm::areas.storage`. Each section is an `Option`: a host that
/// leaves it `None` (the Windows app leaves all of them) shows nothing of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StorageArea {}

/// What the area's controls ask of the host, as `UiAction::Storage`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageAction {}

/// The area's text fields, as `TextFieldId::Storage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorageField {}

/// The value a field shows.
pub(crate) fn read_field(_model: &AppModel, field: StorageField) -> String {
    match field {}
}

/// Keeps what was typed in a field until the host's next model says it too.
pub(crate) fn write_field(_model: &mut AppModel, field: StorageField, _value: String) {
    match field {}
}

/// What Enter in a field asks for, if anything.
pub(crate) fn submit(field: StorageField) -> Option<UiAction> {
    match field {}
}
