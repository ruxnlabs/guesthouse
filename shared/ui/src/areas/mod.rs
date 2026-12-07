//! The areas the Linux app's pages are built in, each owned by one person at a time: a model file
//! (`AREA.rs`: what it shows, its actions, its text fields) and a view file (`AREA_view.rs`). This
//! file registers each area once, in each place the window asks the areas for something; adding to
//! an area does not touch it. `shared/ui/README.md` says how to add a page.

pub mod devices;
pub mod devices_view;
pub mod dialogs;
pub mod dialogs_view;
pub mod display;
pub mod display_view;
pub mod network;
pub mod network_view;
pub mod new_machine;
pub mod new_machine_view;
pub mod storage;
pub mod storage_view;

use crate::components::text_field_box;
use crate::model::{AppModel, MachineVm, TabId, UiAction};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{AnyElement, App, ClickEvent, Div, SharedString, Stateful, Window};
use std::sync::Arc;

/// What the machine-level areas show for one machine, in `MachineVm::areas`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MachineAreas {
    pub display: display::DisplayArea,
    pub storage: storage::StorageArea,
    pub network: network::NetworkArea,
    pub devices: devices::DevicesArea,
}

/// What the app-level areas show, in `AppModel::areas`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppAreas {
    pub new_machine: new_machine::NewMachineArea,
    pub dialogs: dialogs::DialogsArea,
}

/// How a click reaches the window's handler.
pub(crate) type Emit = Box<dyn Fn(UiAction, &mut Window, &mut App)>;
/// What focusing a text field does.
pub(crate) type OnFocus = Arc<dyn Fn(TextFieldId, &mut Window, &mut App)>;

/// What an area's view draws with: the whole model, the colours, and the window's handlers.
pub struct PageCx<'a> {
    pub model: &'a AppModel,
    pub p: &'a Palette,
    pub(crate) focus: &'a FieldFocus,
    pub(crate) on_focus: OnFocus,
    pub(crate) emit: &'a dyn Fn() -> Emit,
}

impl PageCx<'_> {
    /// A click handler that sends `action` to the host.
    pub fn on(&self, action: UiAction) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let emit = (self.emit)();
        move |_, window, cx| emit(action.clone(), window, cx)
    }

    /// A one-line text field showing `value`, typed into through the window's input handler.
    pub fn text_field(
        &self,
        id: impl Into<SharedString>,
        field: TextFieldId,
        value: &str,
        placeholder: &str,
    ) -> Stateful<Div> {
        let on_focus = self.on_focus.clone();
        text_field_box(id, field, value, placeholder, *self.focus, self.p, move |field, window, cx| {
            on_focus(field, window, cx)
        })
    }
}

/// The cards the areas put on `tab` of machine `m`, in the areas' order.
pub(crate) fn machine_sections(tab: TabId, m: &MachineVm, cx: &PageCx) -> Vec<AnyElement> {
    let mut out = Vec::new();
    display_view::sections(tab, &m.areas.display, cx, &mut out);
    storage_view::sections(tab, &m.areas.storage, cx, &mut out);
    network_view::sections(tab, &m.areas.network, cx, &mut out);
    devices_view::sections(tab, &m.areas.devices, cx, &mut out);
    out
}

/// The first app-level area's modal that is open, if any.
pub(crate) fn modal(model: &AppModel, cx: &PageCx) -> Option<Div> {
    new_machine_view::modal(&model.areas.new_machine, cx)
        .or_else(|| dialogs_view::modal(&model.areas.dialogs, cx))
}

/// The value an area's text field shows. `None` for the window's own fields.
pub(crate) fn read_field(model: &AppModel, field: TextFieldId) -> Option<String> {
    Some(match field {
        TextFieldId::Display(f) => display::read_field(model, f),
        TextFieldId::Storage(f) => storage::read_field(model, f),
        TextFieldId::Network(f) => network::read_field(model, f),
        TextFieldId::Devices(f) => devices::read_field(model, f),
        TextFieldId::NewMachine(f) => new_machine::read_field(model, f),
        TextFieldId::Dialogs(f) => dialogs::read_field(model, f),
        _ => return None,
    })
}

/// Keeps what was typed in an area's text field. False for the window's own fields.
pub(crate) fn write_field(model: &mut AppModel, field: TextFieldId, value: String) -> bool {
    match field {
        TextFieldId::Display(f) => display::write_field(model, f, value),
        TextFieldId::Storage(f) => storage::write_field(model, f, value),
        TextFieldId::Network(f) => network::write_field(model, f, value),
        TextFieldId::Devices(f) => devices::write_field(model, f, value),
        TextFieldId::NewMachine(f) => new_machine::write_field(model, f, value),
        TextFieldId::Dialogs(f) => dialogs::write_field(model, f, value),
        _ => return false,
    }
    true
}

/// What Enter in an area's text field asks for.
pub(crate) fn submit(field: TextFieldId) -> Option<UiAction> {
    match field {
        TextFieldId::Display(f) => display::submit(f),
        TextFieldId::Storage(f) => storage::submit(f),
        TextFieldId::Network(f) => network::submit(f),
        TextFieldId::Devices(f) => devices::submit(f),
        TextFieldId::NewMachine(f) => new_machine::submit(f),
        TextFieldId::Dialogs(f) => dialogs::submit(f),
        _ => None,
    }
}
