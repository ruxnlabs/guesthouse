//! The New Machine and first run area, drawn: its modal.

use super::PageCx;
use super::new_machine::NewMachineArea;
use gpui::Div;

/// The area's modal, when one of its sections is open.
pub(crate) fn modal(_area: &NewMachineArea, _cx: &PageCx) -> Option<Div> {
    None
}
