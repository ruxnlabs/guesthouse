//! The window's part when GTK loses the GPU: what to hand the new process, and what it shows again.
//! See [`crate::gpu_reset`].

use super::Window;
use crate::gpu_reset::{self, Restart};
use adw::prelude::*;

impl Window {
    /// Starts the screen over, for the new process to show the same machine. `earlier` is the note
    /// this process was started with.
    pub fn start_over(&self, earlier: Option<&Restart>) {
        let note = Restart {
            at: gpu_reset::now(),
            screen: Some(self.0.machine.borrow().id.clone()),
            fullscreen: self.0.window.is_fullscreen(),
        };
        gpu_reset::start_over(&self.0.context, &note, earlier, &[]);
    }

    /// Says why the screen started over, and is fullscreen again if it was.
    pub fn reopen(&self, note: &Restart) {
        self.toast("The graphics card was reset, so Guesthouse started over", adw::ToastPriority::High);
        if note.fullscreen
            && !self.0.window.is_fullscreen()
            && let Some(page) = self.open_page()
        {
            page.toggle_fullscreen();
        }
    }
}
