//! The pages every installer has, as their parts: one while the steps run, one when one failed.

use super::list::button;
use super::parts::{NoticeKind, caption, heading, notice_banner};
use crate::theme::Palette;
use gpui::AnyElement;

/// While the steps run: what is under way, a notice if there is one (such as why the window won't
/// close yet), the steps, and a Close that can't be pressed until they are done.
pub fn progress(
    title: &str,
    line: &str,
    notice: Option<&str>,
    steps: AnyElement,
    p: &Palette,
    parts: &mut Vec<AnyElement>,
    buttons: &mut Vec<AnyElement>,
) {
    parts.push(heading(title, line, p));
    if let Some(notice) = notice {
        parts.push(notice_banner(NoticeKind::Info, None, notice, p));
    }
    parts.push(steps);
    buttons.push(button("setup-close-busy", "Close", false, false, p, |_, _, _| {}));
}

/// When a step failed: what failed and why in red, then what to do next and the steps. The buttons
/// are the host's.
#[allow(clippy::too_many_arguments)]
pub fn failure(
    title: &str,
    line: &str,
    failed: &str,
    reason: &str,
    next: &str,
    steps: AnyElement,
    p: &Palette,
    parts: &mut Vec<AnyElement>,
) {
    parts.push(heading(title, line, p));
    parts.push(notice_banner(NoticeKind::Error, Some(failed), reason, p));
    parts.push(caption(next, p));
    parts.push(steps);
}
