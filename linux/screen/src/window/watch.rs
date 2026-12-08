//! Keeping the screen true to its machine: each second a thread reads the machine's file and what it is
//! doing, and the screen follows. A change made in the app, with `guesthouse-vm` or by a task comes
//! in with the file. A machine that is off has no screen, so the window closes, and that is all:
//! the screen is a window of its own, as on Windows, and asks nothing of the app's window.

use super::Window;
use crate::common::in_background;
use gtk::glib;
use guesthouse_app_core::machine::{Machine, load};
use guesthouse_app_core::process_stat::Seen;
use guesthouse_app_core::tasks::{State, Status, status_since};
use std::time::Duration;

const TICK: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct WatchState {
    reading: bool,
    /// The machine's slot and QEMU at the last look, while it ran.
    running_before: Option<(u8, Seen)>,
    /// Whether the window is closing because the machine went off.
    closing: bool,
    /// Counts the window's own saves of the machine's file, so a look begun before one isn't taken
    /// over what it did.
    pub(super) writes: u64,
    writes_at_look: u64,
}

pub fn start(window: &Window) {
    let window = window.clone();
    glib::timeout_add_local(TICK, move || {
        window.look();
        glib::ControlFlow::Continue
    });
}

impl Window {
    /// Looks at the machine, unless a look is already under way.
    fn look(&self) {
        let mut state = self.0.watch.borrow_mut();
        if state.reading || state.closing {
            return;
        }
        state.reading = true;
        state.writes_at_look = state.writes;
        let before = state.running_before;
        drop(state);
        let machine = self.0.machine.borrow().clone();
        let context = self.context();
        let looking = context.clone();
        let this = self.clone();
        in_background(
            &context,
            move || {
                let file = load(&looking, &machine.id).ok();
                Ok((file, status_since(&looking, &machine, before)))
            },
            move |result| {
                this.0.watch.borrow_mut().reading = false;
                if let Ok((file, status)) = result {
                    this.follow(file, &status);
                }
            },
        );
    }

    fn follow(&self, file: Option<Machine>, status: &Status) {
        let stale = {
            let state = self.0.watch.borrow();
            state.writes_at_look != state.writes
        };
        if let Some(file) = file.filter(|_| !stale) {
            self.catch_up(file);
        }
        let running = status.slot.zip(status.qemu).filter(|_| status.state == State::Running);
        self.0.watch.borrow_mut().running_before = running;
        if status.state == State::Off {
            self.0.watch.borrow_mut().closing = true;
            self.close();
            return;
        }
        let page = self.open_page();
        if let Some(page) = page {
            page.show_hint(Some(status));
        }
    }

    /// Brings the handle up to the machine's file, keeping what it has changed and not saved.
    fn catch_up(&self, file: Machine) {
        if *self.0.known.borrow() == file {
            return;
        }
        let caught_up = self.0.machine.borrow().caught_up(&self.0.known.borrow(), &file);
        if let Ok(machine) = caught_up {
            *self.0.machine.borrow_mut() = machine;
            *self.0.known.borrow_mut() = file;
        }
    }
}
