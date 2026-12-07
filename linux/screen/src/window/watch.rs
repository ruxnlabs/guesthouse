//! Keeping the screen true to its machine: each second a thread reads the machine's file and what it is
//! doing, and the screen follows. A change made in the app, with `guesthouse-vm` or by a task comes
//! in with the file. A machine that is off has no screen, so the window closes; one whose start
//! failed brings the app's window forward too, if the app runs, as that says what went wrong.

use super::Window;
use crate::common::in_background;
use crate::icons::APP_ID;
use gtk::{gio, glib};
use guesthouse_app_core::machine::{Machine, load};
use guesthouse_app_core::process_stat::Seen;
use guesthouse_app_core::screen::app_request::AppRequest;
use guesthouse_app_core::tasks::{State, Status, status_since};
use std::time::Duration;

const TICK: Duration = Duration::from_secs(1);
const BUS_CALL_MILLISECONDS: i32 = 1000;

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

/// Whether the app's own window is up, by its application id on the session's bus.
fn app_runs() -> bool {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else { return false };
    let reply = bus.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameHasOwner",
        Some(&glib::variant::ToVariant::to_variant(&(APP_ID,))),
        None,
        gio::DBusCallFlags::NONE,
        BUS_CALL_MILLISECONDS,
        gio::Cancellable::NONE,
    );
    reply.ok().and_then(|reply| reply.get::<(bool,)>()).is_some_and(|(owned,)| owned)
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
            if !status.error.is_empty() && app_runs() {
                self.ask_app(&AppRequest::Window);
            }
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
