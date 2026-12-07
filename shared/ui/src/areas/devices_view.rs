//! The Devices, apps and advanced area, drawn: the cards it puts on a machine's tabs.

use super::PageCx;
use super::devices::DevicesArea;
use crate::model::TabId;
use gpui::AnyElement;

/// Adds the area's cards for `tab` to `out`, below the tab's own.
pub(crate) fn sections(_tab: TabId, _area: &DevicesArea, _cx: &PageCx, _out: &mut Vec<AnyElement>) {}
