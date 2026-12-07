//! The screen's process: one machine's screen, as an application of its own on the session's bus,
//! under the machine's own id (`guesthouse_app_core::screen::application_id`). A second start for the
//! same machine finds it there and hands over, and the window that is open comes to the front.

use crate::gpu_reset::{self, Restart};
use crate::icons::use_built_in_icons;
use crate::viewer::app_windows::find_machine;
use crate::window::{self, Window};
use adw::prelude::*;
use gtk::glib;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::display::ScreenHdr;
use guesthouse_app_core::log::{log_panics, write_log};
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::screen::{application_id, hdr_line, open_mark};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// Linux's numbers for the signals that end the process: a terminal's Ctrl+C, `kill`, and a terminal
/// closing. Each closes the window as its close button does, so the screen saves its picture and lets
/// go of the machine. The app asks a screen to close with SIGTERM.
const SIGNALS: [i32; 3] = [2, 15, 1];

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
    let id = application_id(&machine.id);
    gpu_reset::watch();
    if restart.is_some() {
        gpu_reset::wait_for_the_name(&id);
    }
    let application = application(context, machine, &id, restart);
    // The machine is all the screen takes, and GTK would refuse it.
    application.run_with_args::<&str>(&[])
}

fn application(
    context: Arc<Context>,
    machine: Machine,
    id: &str,
    restart: Option<Restart>,
) -> adw::Application {
    let application = adw::Application::builder().application_id(id).build();
    let icons = context.paths.runtime.join("icons");
    application.connect_startup(move |_| use_built_in_icons(&icons));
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
            // Started again while it runs: that's someone asking for the window.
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
