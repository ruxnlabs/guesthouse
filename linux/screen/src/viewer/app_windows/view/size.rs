//! A host window's size against its cell's: which of the two follows the other, and when the guest is
//! asked for a size the compositor chose.

use super::super::hub::Hub;
use super::{GUEST_ANSWER, HOST_SIZE_HOLD, Host, SIZE_STILL, View};
use gtk::gdk;
use gtk::prelude::*;
use guesthouse_app_core::app_windows::{Request, pixel_length};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// How much shorter than its cell a popup is before it counts as cut: less is rounding.
const POPUP_CUT: i32 = 2;
/// How long after its cell last had a size a window given that size was given what the view asked for:
/// the compositor's answer to an ask can come when the cell has moved on. Later than this the size is
/// one the compositor chose, though the cell once had it (measured on KWin: a script put a window back
/// at the size it had opened with, and the view made it its cell's size again at once).
const OWN_SIZE_ECHO: Duration = Duration::from_secs(2);

/// Whether a size the window was given is what the view asked for: its cell's size now, or one its
/// cell had until a moment ago.
fn asked_for(size: (i32, i32), wanted: (i32, i32), lately: &[((i32, i32), Instant)], now: Instant) -> bool {
    size == wanted
        || lately
            .iter()
            .any(|(had, until)| *had == size && now.saturating_duration_since(*until) < OWN_SIZE_ECHO)
}

impl View {
    /// A popup the compositor made shorter than its cell fitted on the monitor neither below its
    /// place nor above it, where a popover may go instead, and what did not fit was cut off its lower
    /// end (measured on KWin: a menu 438 high, 289 down a monitor of 720, lost 7; from the middle of
    /// such a monitor it loses its last entries). It is put that much higher instead, whole. Once:
    /// a popup taller than the monitor stays cut.
    fn lift_cut_popup(&self) {
        let Host::Popup(popover) = &self.host else { return };
        // Not by a size given for the cell before: a popup that grew while up (a list of suggestions)
        // would be taken for cut by what it grew, and be put that much higher (read, not seen).
        let (Some((_, height)), (_, wanted)) = (self.frame.given_for_wanted(), self.frame.wanted_size())
        else {
            return;
        };
        let cut = wanted - height;
        if cut < POPUP_CUT || self.lift.get() != 0 || !popover.is_visible() {
            return;
        }
        let Some(parent) = self.parent.borrow().upgrade() else { return };
        self.lift.set(cut);
        self.place_popup(&parent);
        // Put up again, as a popup that is up is not always moved by a new place (`show_popup_when_ready`).
        self.framed.end();
        popover.popdown();
        popover.popup();
    }

    /// The window's size against its cell's. A size the compositor chose (a tiling layout, a maximize,
    /// the user's drag of an edge) is asked of the guest once it has stayed; the picture meanwhile is
    /// cut or in the middle, never stretched. A cell that changed size (the guest's own resize, or its
    /// answer) makes the window that size when the window is its own to size: not maximized, full
    /// screen or tiled, and not just sized by the compositor.
    pub fn keep_size(&self, hub: &Hub) {
        let Host::Window(window) = &self.host else {
            self.show_popup_when_ready();
            self.lift_cut_popup();
            return;
        };
        let Some(allocated) = self.frame.allocated() else { return };
        let wanted = self.frame.wanted_size();
        let free = self.free(window);
        let cell = {
            let cell = self.cell.borrow();
            (cell.cell.w, cell.cell.h)
        };
        // The guest took the size asked for, so that size may be asked for again when its window
        // has lost it: what is held back is a second ask for a size the guest would not take.
        if self.asked.get().is_some_and(|(asked, _, _)| asked == cell) {
            self.asked.set(None);
        }
        if self.was_free.get() != free {
            hub.trace(&format!("view {}: free to be sized {free}, at {allocated:?}", self.id));
        }
        if self.was_free.replace(free) != free && free {
            // Back from a maximize, full screen or tiling: the size the compositor gave back (most put
            // the window back as it was), else the size it had before, for both windows.
            let back = if allocated != wanted {
                Some(allocated)
            } else {
                self.free_size.get().filter(|size| *size != allocated)
            };
            if let Some(size) = back {
                hub.trace(&format!("view {}: free again, at {size:?}", self.id));
                if size != allocated {
                    window.set_default_size(size.0, size.1);
                }
                self.host_size.set(Some((size, Instant::now())));
                self.ask_size(hub, size);
                return;
            }
        }
        if free && self.host_size.get().is_none() && allocated == wanted {
            self.free_size.set(Some(allocated));
        }
        {
            let mut lately = self.wanted_lately.borrow_mut();
            let now = Instant::now();
            match lately.last_mut() {
                Some((size, until)) if *size == wanted => *until = now,
                _ => {
                    lately.push((wanted, now));
                    let extra = lately.len().saturating_sub(4);
                    lately.drain(..extra);
                }
            }
        }
        if !free && allocated != wanted && self.host_size.get().is_none() {
            // Held by the compositor at a size its cell does not have, with no size of the compositor's
            // noted: the guest's window lost it by itself (Windows gives one another size at a new
            // screen), or the size is one the cell had lately, which `watch_size` takes for the
            // view's own (a second maximize). Both measured. The guest is asked for it.
            hub.trace(&format!("view {}: held at {allocated:?}, its cell is {wanted:?} now", self.id));
            self.host_size.set(Some((allocated, Instant::now())));
        }
        if let Some((size, since)) = self.host_size.get() {
            if size != allocated || allocated == wanted {
                self.host_size.set((allocated != wanted).then(|| (allocated, Instant::now())));
                return;
            }
            if since.elapsed() >= SIZE_STILL {
                self.ask_size(hub, allocated);
            }
            let answering =
                self.asked.get().is_some_and(|(_, then, at)| then == cell && at.elapsed() < GUEST_ANSWER);
            if since.elapsed() < HOST_SIZE_HOLD || answering || !self.free(window) {
                return;
            }
            // The compositor's size has stood long enough: the cell, which follows it as far as the
            // guest would go, is the window's size from here on.
            self.host_size.set(None);
        }
        if allocated != wanted && free {
            match self.set_size.get() {
                Some((size, at)) if size == wanted => {
                    if at.elapsed() >= HOST_SIZE_HOLD {
                        // The compositor kept the window at its own size: the guest follows that.
                        hub.trace(&format!(
                            "view {}: the compositor kept {allocated:?}, not {wanted:?}",
                            self.id
                        ));
                        self.host_size.set(Some((allocated, Instant::now())));
                    }
                }
                _ => {
                    hub.trace(&format!(
                        "view {}: the window is made its cell's size {wanted:?}, from {allocated:?}",
                        self.id
                    ));
                    self.set_size.set(Some((wanted, Instant::now())));
                    window.set_default_size(wanted.0, wanted.1);
                }
            }
        }
    }

    /// The window was maximized in the guest (its own button, a double click on its title bar): the
    /// host window is maximized as its desktop does that, or taken out of maximize when it is in it,
    /// as that button does in Windows. The guest's window stayed the size it was, and is asked for
    /// the host window's new size as after any maximize (`keep_size`).
    pub(super) fn toggle_maximized(&self, hub: &Hub, window: &gtk::Window) {
        if window.is_maximized() {
            hub.note(&format!("view {}: maximized in the guest, so the window leaves maximize", self.id));
            window.unmaximize();
        } else {
            hub.note(&format!("view {}: maximized in the guest, so the window is maximized", self.id));
            window.maximize();
        }
    }

    /// Notes a size the widget was given that is not its cell's.
    pub(super) fn watch_size(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.frame.connect_size(move |width, height| {
            let Some(view) = weak.upgrade() else { return };
            let ours = asked_for(
                (width, height),
                view.frame.wanted_size(),
                &view.wanted_lately.borrow(),
                Instant::now(),
            );
            if !ours {
                view.host_size.set(Some(((width, height), Instant::now())));
            }
        });
    }

    /// Asks the guest for the window's size, in its pixels at the ratio now, once for each size.
    pub(super) fn ask_size(&self, hub: &Hub, (width, height): (i32, i32)) {
        let cell = self.cell.borrow();
        if !cell.resizable || hub.scale_pending() {
            return;
        }
        let ratio = self.frame.ratio();
        let size = (pixel_length(width, ratio), pixel_length(height, ratio));
        let now = (cell.cell.w, cell.cell.h);
        if size == now || self.asked.get().is_some_and(|(asked, then, _)| asked == size && then == now) {
            return;
        }
        self.asked.set(Some((size, now, Instant::now())));
        hub.note(&format!(
            "view {}: the window is {width}x{height}, so the guest's is asked to be {}x{}",
            self.id, size.0, size.1
        ));
        hub.request(Request::Resize { id: self.id.clone(), w: size.0, h: size.1 });
    }

    /// Whether the window's size is its own to choose: not maximized, full screen or tiled.
    pub(super) fn free(&self, window: &gtk::Window) -> bool {
        let Some(toplevel) = window.surface().and_then(|surface| surface.downcast::<gdk::Toplevel>().ok())
        else {
            return false;
        };
        let held = gdk::ToplevelState::MAXIMIZED
            | gdk::ToplevelState::FULLSCREEN
            | gdk::ToplevelState::TILED
            | gdk::ToplevelState::TOP_TILED
            | gdk::ToplevelState::BOTTOM_TILED
            | gdk::ToplevelState::LEFT_TILED
            | gdk::ToplevelState::RIGHT_TILED;
        !toplevel.state().intersects(held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_the_cell_had_a_while_ago_is_the_compositors_choice() {
        let opened = Instant::now();
        let now = opened + Duration::from_secs(8);
        let lately =
            [((1086, 563), opened), ((1536, 864), now - Duration::from_millis(300)), ((700, 450), now)];
        // The cell's size now, and one it had a moment ago, whose answer comes late.
        assert!(asked_for((700, 450), (700, 450), &lately, now));
        assert!(asked_for((1536, 864), (700, 450), &lately, now));
        // A script puts the window back at the size it opened with, eight seconds after.
        assert!(!asked_for((1086, 563), (700, 450), &lately, now));
        assert!(!asked_for((800, 600), (700, 450), &lately, now));
    }
}
