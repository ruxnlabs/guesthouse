//! The Dialogs area, drawn: its modal.

use super::PageCx;
use super::dialogs::DialogsArea;
use gpui::Div;

/// The area's modal, when one of its sections is open.
pub(crate) fn modal(_area: &DialogsArea, _cx: &PageCx) -> Option<Div> {
    None
}
