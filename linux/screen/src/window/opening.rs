//! Opening the screen in the window. A machine shows its screen or its app windows, never both, so if
//! its app windows viewer runs it is ended first (and the helper in the guest, so that the windows are
//! back where Windows had them), and the window says so meanwhile. The screen's mark is taken before
//! anything else, which keeps a new app windows viewer from starting under it.

use super::Window;
use crate::common::in_background;
use crate::viewer::ScreenPage;
use adw::prelude::*;
use guesthouse_app_core::app_windows::modes::{self, Ending};
use guesthouse_app_core::app_windows::viewer_lock;
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::tasks::slot_of;

const CANNOT_OPEN_ICON: &str = "dialog-warning-symbolic";

impl Window {
    pub(super) fn open_screen(&self) {
        let context = self.context();
        let machine = self.0.machine.borrow().clone();
        let Some(slot) = slot_of(&context, &machine) else {
            self.show_screen();
            return;
        };
        match modes::mark_screen(&context, slot) {
            Ok(Some(mark)) => *self.0.screen_mark.borrow_mut() = Some(mark),
            Ok(None) => return self.cannot_open("The screen is already open for this machine."),
            Err(error) => return self.cannot_open(&format!("The screen could not be opened: {error}.")),
        }
        if !viewer_lock::held(&context, slot).unwrap_or(false) {
            self.show_screen();
            return;
        }
        self.say(None, &machine.name, "Closing its app windows");
        let this = self.clone();
        let work_context = context.clone();
        in_background(
            &context,
            move || {
                let ending = Ending {
                    proc: std::path::Path::new("/proc"),
                    terminate: &modes::terminate,
                    wait: modes::END_WAIT,
                };
                modes::free_for_screen(&work_context, &machine, slot, &ending)
            },
            move |result| match result {
                Ok(()) => this.show_screen(),
                Err(text) => {
                    this.0.screen_mark.borrow_mut().take();
                    this.cannot_open(&text);
                }
            },
        );
    }

    fn show_screen(&self) {
        let machine = self.machine();
        let fullscreen = machine.borrow().opens_fullscreen && !self.0.window.is_fullscreen();
        let page = ScreenPage::new(self, machine);
        self.0.toasts.set_child(Some(page.widget()));
        *self.0.page.borrow_mut() = Some(page.clone());
        page.on_shown();
        if fullscreen {
            page.toggle_fullscreen();
        }
    }

    /// The window says this in place of the screen, under a bar of its own to move and close it by.
    fn say(&self, icon: Option<&str>, title: &str, text: &str) {
        let status = adw::StatusPage::builder().title(title).description(glib_escaped(text)).build();
        match icon {
            Some(icon) => status.set_icon_name(Some(icon)),
            None => status.set_child(Some(&gtk::Spinner::builder().spinning(true).build())),
        }
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&status));
        self.0.toasts.set_child(Some(&view));
    }

    /// Why there is no screen, in the window, which stays until it is closed.
    fn cannot_open(&self, text: &str) {
        let _ = write_log(&self.context(), &format!("screen: {text}"));
        self.say(Some(CANNOT_OPEN_ICON), "The Screen Could Not Be Opened", text);
    }
}

fn glib_escaped(text: &str) -> String {
    gtk::glib::markup_escape_text(text).to_string()
}
