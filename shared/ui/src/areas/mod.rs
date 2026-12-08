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

use crate::components::masked_field_box;
use crate::model::{AppModel, MachineVm, TabId, UiAction};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{
    AnyElement, App, ClickEvent, CursorStyle, Div, InteractiveElement, ParentElement, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, div, px,
};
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

    /// A row of chips, one per label, the `chosen` one marked; a click on another sends
    /// `action(its index)` when `can_edit`. The Network tab's mode chips, as a helper.
    pub fn choices(
        &self,
        id: &str,
        labels: &[String],
        chosen: usize,
        can_edit: bool,
        action: impl Fn(usize) -> UiAction,
    ) -> Div {
        let p = self.p;
        let mut row = div().flex().flex_wrap().items_center().gap(px(6.0));
        for (n, label) in labels.iter().enumerate() {
            let active = n == chosen;
            let mut chip = div()
                .id(SharedString::from(format!("{id}-{n}")))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(7.0))
                .border_1()
                .text_size(px(12.0))
                .child(label.clone());
            chip = if active {
                chip.bg(p.accent_bg).border_color(p.accent).text_color(p.text)
            } else {
                chip.bg(p.surface0).border_color(p.border).text_color(p.subtext)
            };
            if can_edit && !active {
                chip = chip.cursor(CursorStyle::PointingHand).on_click(self.on(action(n)));
            }
            row = row.child(chip);
        }
        row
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
        let masked = is_masked(self.model, field);
        masked_field_box(
            id,
            field,
            value,
            placeholder,
            masked,
            self.focus,
            self.p,
            move |field, window, cx| on_focus(field, window, cx),
        )
    }
}

/// The cards of a tab, each with the place it asks for: lower comes first, and cards with the same
/// place keep the areas' order. An area whose `sections` pushes plain elements gets `UNPLACED`, so
/// a tab no card names a place on draws in the areas' order. `shared/ui/README.md` lists the places.
#[derive(Default)]
pub struct Cards(Vec<(u32, AnyElement)>);

impl Cards {
    /// Where a card that names no place sits: after every card that does.
    pub const UNPLACED: u32 = 1000;

    pub fn push(&mut self, place: u32, card: impl gpui::IntoElement) {
        self.0.push((place, card.into_any_element()));
    }

    fn unplaced(&mut self, cards: Vec<AnyElement>) {
        self.0.extend(cards.into_iter().map(|card| (Self::UNPLACED, card)));
    }
}

/// The places of the cards whose tab mixes areas, in the GTK app's order of its groups. The gaps
/// are for cards that come between later.
pub mod place {
    /// Overview: the guest token (Network and sharing), then the machine's figures under its name,
    /// the GPU, the guest, and the Machine card.
    pub const OVERVIEW_TOKEN: u32 = 10;
    pub const OVERVIEW_FIGURES: u32 = 20;
    pub const OVERVIEW_GPU: u32 = 30;
    pub const OVERVIEW_GUEST: u32 = 40;
    pub const OVERVIEW_MACHINE: u32 = 50;
    /// Advanced: Processor and Memory, Graphics, Network, Security.
    pub const ADVANCED_PROCESSOR: u32 = 10;
    pub const ADVANCED_GRAPHICS: u32 = 20;
    pub const ADVANCED_NETWORK: u32 = 30;
    pub const ADVANCED_SECURITY: u32 = 40;
}

/// The cards the areas put on `tab` of machine `m`, in the places they name, else the areas' order.
pub(crate) fn machine_sections(tab: TabId, m: &MachineVm, cx: &PageCx) -> Vec<AnyElement> {
    let mut cards = Cards::default();
    display_view::sections(tab, &m.areas.display, cx, &mut cards);
    let mut out = Vec::new();
    storage_view::sections(tab, &m.areas.storage, cx, &mut cards);
    network_view::sections(tab, &m.areas.network, cx, &mut out);
    cards.unplaced(out);
    devices_view::sections(tab, &m.areas.devices, cx, &mut cards);
    // A stable sort: the same place keeps the order the areas pushed in.
    cards.0.sort_by_key(|(place, _)| *place);
    cards.0.into_iter().map(|(_, card)| card).collect()
}

/// The first app-level area's modal that is open, if any.
pub(crate) fn modal(model: &AppModel, cx: &PageCx) -> Option<Div> {
    new_machine_view::modal(&model.areas.new_machine, cx)
        .or_else(|| dialogs_view::modal(&model.areas.dialogs, cx))
}

/// Whether a field holds a secret: it is never copied out, and never written in a log.
pub fn is_secret(field: TextFieldId) -> bool {
    matches!(field, TextFieldId::NewMachine(f) if new_machine::is_secret(f))
}

/// Whether a secret field shows dots now, which its area's show control can change.
pub(crate) fn is_masked(model: &AppModel, field: TextFieldId) -> bool {
    match field {
        TextFieldId::NewMachine(f) => new_machine::is_masked(model, f),
        _ => false,
    }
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

/// Whether an area still shows its text field `field`. One it took away, as a question it answered,
/// loses the caret, and what was typed in it goes, so it never shows in the next field of that id.
/// Every field that is not an area's, and an area's that has not said, is shown.
pub(crate) fn shows_field(model: &AppModel, field: TextFieldId) -> bool {
    match field {
        TextFieldId::Storage(f) => storage::shows_field(model, f),
        _ => true,
    }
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
