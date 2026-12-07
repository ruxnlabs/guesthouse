//! The Display area, drawn: the cards it puts on a machine's tabs.

use super::PageCx;
use super::display::{DisplayAction, DisplayArea};
use crate::components::{card, card_header, setting_row};
use crate::model::{TabId, UiAction};
use gpui::{AnyElement, IntoElement, ParentElement};

/// Adds the area's cards for `tab` to `out`, below the tab's own.
pub(crate) fn sections(tab: TabId, area: &DisplayArea, cx: &PageCx, out: &mut Vec<AnyElement>) {
    if tab == TabId::Display
        && let Some(screen) = &area.screen
    {
        let sizes = cx.choices("display-screen", &screen.sizes, screen.chosen, screen.can_edit, |n| {
            UiAction::Display(DisplayAction::ChooseScreenSize(n))
        });
        out.push(
            card(cx.p)
                .child(card_header("Display", None, cx.p))
                .child(setting_row("Screen Size", "", sizes.into_any_element(), cx.p))
                .into_any_element(),
        );
    }
}
