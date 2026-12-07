//! The Dialogs area: the problem report, the log, About, Preferences, keyboard shortcuts, and the main menu's entries.
//!
//! GTK source to match: `linux/app-gtk/src/` report_dialog/, log_dialog.rs, about.rs, preferences.rs; `window/actions.rs`, `window/library_page.rs`'s menu. The view is `dialogs_view.rs`; `shared/ui/README.md` says how to add to
//! both.

use crate::model::{AppModel, UiAction};

/// What the area shows for the whole app, in `AppModel::areas.dialogs`. Each section is an `Option`: a host that
/// leaves it `None` (the Windows app leaves all of them) shows nothing of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DialogsArea {}

/// What the area's controls ask of the host, as `UiAction::Dialogs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogsAction {}

/// The area's text fields, as `TextFieldId::Dialogs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DialogsField {}

/// The value a field shows.
pub(crate) fn read_field(_model: &AppModel, field: DialogsField) -> String {
    match field {}
}

/// Keeps what was typed in a field until the host's next model says it too.
pub(crate) fn write_field(_model: &mut AppModel, field: DialogsField, _value: String) {
    match field {}
}

/// What Enter in a field asks for, if anything.
pub(crate) fn submit(field: DialogsField) -> Option<UiAction> {
    match field {}
}
