//! The Network and access area: the network, port forwards, Remote Desktop and SSH, Remote View pairing, MCP, the token, shared folders, and the card-share panel.
//!
//! GTK source to match: `linux/app-gtk/src/settings/` network, forwards, remote_access, remote_view, mcp, token, sharing; `window/share_panel.rs`. The view is `network_view.rs`; `shared/ui/README.md` says how to add to
//! both.

use crate::model::{AppModel, UiAction};

/// What the area shows for one machine, in `MachineVm::areas.network`. Each section is an `Option`: a host that
/// leaves it `None` (the Windows app leaves all of them) shows nothing of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NetworkArea {}

/// What the area's controls ask of the host, as `UiAction::Network`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkAction {}

/// The area's text fields, as `TextFieldId::Network`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NetworkField {}

/// The value a field shows.
pub(crate) fn read_field(_model: &AppModel, field: NetworkField) -> String {
    match field {}
}

/// Keeps what was typed in a field until the host's next model says it too.
pub(crate) fn write_field(_model: &mut AppModel, field: NetworkField, _value: String) {
    match field {}
}

/// What Enter in a field asks for, if anything.
pub(crate) fn submit(field: NetworkField) -> Option<UiAction> {
    match field {}
}
