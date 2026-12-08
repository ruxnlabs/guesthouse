//! The screen's process: one machine's screen. Every screen is the same application to the desktop
//! (`WINDOW_APP_ID`), so the process isn't GApplication's one of a kind: it holds a name of the
//! machine's own on the session's bus instead (`guesthouse_app_core::screen::bus_name`). A second start
//! for the same machine finds the name taken, asks its holder to activate, as GApplication's own
//! second start would, with this start's token for the focus, and ends; the open window comes to the
//! front.

use crate::gpu_reset::{self, Restart};
use crate::icons::use_built_in_icons_as;
use crate::viewer::app_windows::find_machine;
use crate::window::{self, Window};
use adw::prelude::*;
use gtk::glib;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::display::ScreenHdr;
use guesthouse_app_core::log::{log_panics, write_log};
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::screen::{OBJECT_PATH, WINDOW_APP_ID, bus_name, hdr_line, open_mark};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

/// Linux's numbers for the signals that end the process: a terminal's Ctrl+C, `kill`, and a terminal
/// closing. Each closes the window as its close button does, so the screen saves its picture and lets
/// go of the machine. The app asks a screen to close with SIGTERM.
const SIGNALS: [i32; 3] = [2, 15, 1];
/// `RequestName`'s flag that asks for the name now or not at all, and its answers that the name is
/// this connection's.
const DO_NOT_QUEUE: u32 = 4;
const PRIMARY_OWNER: u32 = 1;
const ALREADY_OWNER: u32 = 4;
const BUS_WAIT_MS: i32 = 5000;
/// The keys GApplication passes a start's token for the focus under.
const TOKEN_KEYS: [&str; 2] = ["activation-token", "desktop-startup-id"];

/// Who has the machine's name on the bus.
enum Claim {
    /// The name goes with the connection, which is kept while the screen runs: the bus's shared
    /// connection is let go of with its last handle, and a new one is made for GApplication.
    Ours(gtk::gio::DBusConnection),
    Theirs(gtk::gio::DBusConnection),
    /// No bus to ask, so nothing can find this screen there: it opens all the same.
    NoBus,
}

fn claim(name: &str) -> Claim {
    let Ok(bus) = gtk::gio::bus_get_sync(gtk::gio::BusType::Session, gtk::gio::Cancellable::NONE) else {
        return Claim::NoBus;
    };
    let reply = bus.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "RequestName",
        Some(&(name, DO_NOT_QUEUE).to_variant()),
        None,
        gtk::gio::DBusCallFlags::NONE,
        BUS_WAIT_MS,
        gtk::gio::Cancellable::NONE,
    );
    match reply.ok().and_then(|reply| reply.get::<(u32,)>()) {
        Some((PRIMARY_OWNER | ALREADY_OWNER,)) => Claim::Ours(bus),
        Some(_) => Claim::Theirs(bus),
        None => Claim::NoBus,
    }
}

/// What GApplication's own second start sends: the token for the focus.
fn platform_data(token: Option<&str>) -> HashMap<String, glib::Variant> {
    let keys = token.map_or(&[][..], |_| &TOKEN_KEYS[..]);
    keys.iter().filter_map(|key| Some(((*key).to_owned(), token?.to_variant()))).collect()
}

/// The token this start was given for the focus. GTK takes `XDG_ACTIVATION_TOKEN` and
/// `DESKTOP_STARTUP_ID` out of the environment as it loads, before `main` (seen with GTK 4.24), and
/// hands it to the display it opens.
fn start_token() -> Option<String> {
    gtk::init().ok()?;
    #[allow(deprecated)] // The only way to the token GTK took; it has no other.
    let token = gtk::gdk::Display::default()?.startup_notification_id();
    token.map(String::from)
}

/// Asks the screen that holds `name` to bring its window to the front.
fn present_there(bus: &gtk::gio::DBusConnection, name: &str) -> Result<(), glib::Error> {
    let token = start_token();
    bus.call_sync(
        Some(name),
        OBJECT_PATH,
        "org.freedesktop.Application",
        "Activate",
        Some(&(platform_data(token.as_deref()),).to_variant()),
        None,
        gtk::gio::DBusCallFlags::NONE,
        BUS_WAIT_MS,
        gtk::gio::Cancellable::NONE,
    )
    .map(|_| ())
}

/// Shows the screen of the machine called `wanted`, by its name or its id. `restart` is the note of a
/// process that lost the GPU and started this one over.
pub fn run(wanted: &str, restart: Option<Restart>) -> glib::ExitCode {
    let context = match Context::from_process() {
        Ok(context) => Arc::new(context),
        Err(error) => {
            eprintln!("{error}");
            return glib::ExitCode::FAILURE;
        }
    };
    context.keep_private();
    log_panics(&context);
    let machine = match find_machine(&context, wanted) {
        Ok(machine) => machine,
        Err(text) => {
            eprintln!("{text}");
            return glib::ExitCode::FAILURE;
        }
    };
    let name = bus_name(&machine.id);
    gpu_reset::watch();
    if restart.is_some() {
        gpu_reset::wait_for_the_name(&name);
    }
    let _held = match claim(&name) {
        Claim::Ours(bus) => Some(bus),
        Claim::NoBus => None,
        Claim::Theirs(bus) => {
            return match present_there(&bus, &name) {
                Ok(()) => glib::ExitCode::SUCCESS,
                Err(error) => {
                    let _ = write_log(
                        &context,
                        &format!("screen: the open screen of {} didn't answer: {error}", machine.id),
                    );
                    glib::ExitCode::FAILURE
                }
            };
        }
    };
    let application = application(context, machine, restart);
    // The machine is all the screen takes, and GTK would refuse it.
    application.run_with_args::<&str>(&[])
}

fn application(context: Arc<Context>, machine: Machine, restart: Option<Restart>) -> adw::Application {
    let application = adw::Application::builder()
        .application_id(WINDOW_APP_ID)
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let icons = context.paths.runtime.join("icons");
    application.connect_startup(move |_| use_built_in_icons_as(&icons, WINDOW_APP_ID));
    let shown: Rc<RefCell<Option<Window>>> = Rc::default();
    for signal in SIGNALS {
        let closing = shown.clone();
        glib_unix::unix_signal_add_local(signal, move || {
            let window = closing.borrow().clone();
            if let Some(window) = window {
                window.close();
            }
            glib::ControlFlow::Continue
        });
    }
    application.connect_activate(move |application| {
        let mut slot = shown.borrow_mut();
        if let Some(window) = slot.as_ref() {
            // Asked by a second start, through the machine's name.
            window.present();
            return;
        }
        let mark = match open_mark::take(&context, &machine.id) {
            Ok(mark) => mark,
            Err(error) => {
                let _ = write_log(&context, &format!("screen: could not take the screen's mark: {error}"));
                None
            }
        };
        let window = Window::new(application, context.clone(), machine.clone(), mark);
        window.open();
        if let Some(note) = &restart {
            window.reopen(note);
        }
        let (lost, earlier) = (window.clone(), restart.clone());
        gpu_reset::when_lost(move || lost.start_over(earlier.as_ref()));
        *slot = Some(window);
    });
    application
}

/// Prints whether this desktop's screen shows HDR, as `guesthouse_app_core::screen::probe_hdr` reads
/// it. A process with no desktop can't tell.
pub fn probe_hdr() -> glib::ExitCode {
    let answer = match gtk::init().ok().and_then(|()| gtk::gdk::Display::default()) {
        Some(display) => window::probe_hdr(&display),
        None => ScreenHdr::CantTell,
    };
    println!("{}", hdr_line(answer));
    glib::ExitCode::SUCCESS
}

/// Prints the desktop's monitors, with each one's connector, place and refresh rate, as
/// `guesthouse_app_core::screen::monitors::probe_monitors` reads them. None with no desktop.
pub fn probe_monitors() -> glib::ExitCode {
    use guesthouse_app_core::screen::monitors::{Monitor, monitors_line};
    let monitors = gtk::init().ok().and_then(|()| gtk::gdk::Display::default()).map(|display| {
        let list = display.monitors();
        (0..list.n_items())
            .filter_map(|at| list.item(at).and_downcast::<gtk::gdk::Monitor>())
            .map(|monitor| {
                let place = monitor.geometry();
                Monitor {
                    connector: monitor.connector().map(|name| name.to_string()).unwrap_or_default(),
                    x: place.x(),
                    y: place.y(),
                    width: place.width(),
                    height: place.height(),
                    millihertz: u32::try_from(monitor.refresh_rate()).unwrap_or(0),
                }
            })
            .collect::<Vec<_>>()
    });
    println!("{}", monitors_line(&monitors.unwrap_or_default()));
    glib::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_start_passes_its_token_on_as_gapplication_would() {
        let data = platform_data(Some("abc"));
        assert_eq!(data.len(), 2);
        assert_eq!(data["activation-token"].get::<String>().as_deref(), Some("abc"));
        assert_eq!(data["desktop-startup-id"].get::<String>().as_deref(), Some("abc"));
        assert!(platform_data(None).is_empty());
    }
}
