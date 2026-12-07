//! The Display area: the screen's size, rate and HDR, the GPU a machine gets, the Linux guest's GPU, the Windows card, the NVAPI wrapper and the stream clocks.
//!
//! GTK source to match: `linux/app-gtk/src/settings/` display, gpu_choice, gpu_preview, linux_gpu, windows_card, nvapi_wrapper, stream_clocks; `window/screen_hdr/`. The view is `display_view.rs`; `shared/ui/README.md` says how to add to
//! both.

use crate::model::{AppModel, UiAction};

/// What the area shows for one machine, in `MachineVm::areas.display`. Each section is an `Option`: a host that
/// leaves it `None` (the Windows app leaves all of them) shows nothing of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DisplayArea {
    /// The Display card's Screen Size row (GTK: `settings/display.rs`, Windows machines only).
    pub screen: Option<ScreenSizeVm>,
}

/// The sizes a machine's screen can be, and the one it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenSizeVm {
    /// As the GTK app names them, "1920x1080" and so on (`app_core::SCREENS`).
    pub sizes: Vec<String>,
    /// Which of `sizes` the machine has.
    pub chosen: usize,
    /// False while the machine runs, or when the host can't change it now.
    pub can_edit: bool,
}

/// What the area's controls ask of the host, as `UiAction::Display`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayAction {
    /// The person picked `ScreenSizeVm::sizes[n]` for the current machine.
    ChooseScreenSize(usize),
}

/// The area's text fields, as `TextFieldId::Display`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DisplayField {}

/// The value a field shows.
pub(crate) fn read_field(_model: &AppModel, field: DisplayField) -> String {
    match field {}
}

/// Keeps what was typed in a field until the host's next model says it too.
pub(crate) fn write_field(_model: &mut AppModel, field: DisplayField, _value: String) {
    match field {}
}

/// What Enter in a field asks for, if anything.
pub(crate) fn submit(field: DisplayField) -> Option<UiAction> {
    match field {}
}
