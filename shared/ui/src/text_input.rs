//! The window's text fields: their names, and which one has the caret. Editing is `line_edit.rs`;
//! drawing the focused one and the platform's input handler are `text_field.rs`.

use crate::areas::{
    devices::DevicesField, dialogs::DialogsField, display::DisplayField, network::NetworkField,
    new_machine::NewMachineField, storage::StorageField,
};
use crate::line_edit::LineEdit;
use crate::view::GuesthouseView;
use gpui::Entity;

/// Stable identifier for every editable text field rendered by the shared UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextFieldId {
    PaletteSearch,
    NewMachineName,
    NewMachineInstaller,
    NewMachineUser,
    NewMachineLocation,
    NewMachineShareFolder,
    SnapshotName,
    PortForwardHost,
    PortForwardGuest,
    ReportNote,
    ReportContact,
    CustomBgColor,
    CustomSurfaceColor,
    CustomTextColor,
    CustomAccentColor,
    /// Each area's own fields (`areas/`): an area adds variants to its enum, never here.
    Display(DisplayField),
    Storage(StorageField),
    Network(NetworkField),
    Devices(DevicesField),
    NewMachine(NewMachineField),
    Dialogs(DialogsField),
}

/// Which field has the caret, passed to the views that draw text fields.
#[derive(Clone, Default)]
pub struct FieldFocus {
    pub active: Option<TextFieldId>,
    /// The focused field's line as it stands, and the view that edits it.
    pub(crate) edit: Option<(LineEdit, Entity<GuesthouseView>)>,
}
