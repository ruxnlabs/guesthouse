//! `guesthouse-screen`: a machine's screen in a window of its own, and its app windows. The app starts
//! it (`guesthouse_app_core::screen`); `guesthouse --app-windows` and `--app` hand over to it.

use guesthouse_app_core::screen::PROBE_HDR;
use guesthouse_app_core::screen::monitors::PROBE_MONITORS;
use guesthouse_screen::viewer::app_windows;
use guesthouse_screen::{application, gdk_flags, gpu_reset};
use std::env;

const USAGE: &str = "Usage: guesthouse-screen NAME

Shows the screen of the machine NAME (its name or its id) in a window of its own. A second start for
the same machine brings the window that is open to the front.

guesthouse-screen --app-windows NAME and --app NAME PROGRAM [--start-menu] are the app windows,
which guesthouse --app-windows and --app hand over to.";

fn main() -> gtk::glib::ExitCode {
    if let Some(flags) = gdk_flags::wanted() {
        // SAFETY: nothing else is running yet, and GTK reads this when it starts, which is after this.
        unsafe { env::set_var(gdk_flags::VARIABLE, flags) };
    }
    let arguments: Vec<String> = env::args().skip(1).collect();
    // The viewer of app windows: a machine's programs as windows of their own.
    match app_windows::request(&arguments) {
        Some(Ok(request)) => return app_windows::run(request),
        Some(Err(text)) => {
            eprintln!("{text}");
            return gtk::glib::ExitCode::FAILURE;
        }
        None => {}
    }
    // One step from a launcher entry to a program's window.
    match app_windows::launch::request(&arguments) {
        Some(Ok(request)) => return app_windows::launch::run(request),
        Some(Err(text)) => {
            eprintln!("{text}");
            return gtk::glib::ExitCode::FAILURE;
        }
        None => {}
    }
    if arguments == [PROBE_HDR] {
        return application::probe_hdr();
    }
    if arguments == [PROBE_MONITORS] {
        return application::probe_monitors();
    }
    let restart = env::var(gpu_reset::VARIABLE).ok().and_then(|note| gpu_reset::Restart::from_value(&note));
    // SAFETY: nothing else is running yet. Taken out so that nothing the screen starts gets it.
    unsafe { env::remove_var(gpu_reset::VARIABLE) };
    match &arguments[..] {
        [machine] if !machine.starts_with("--") => application::run(machine, restart),
        _ => {
            eprintln!("{USAGE}");
            gtk::glib::ExitCode::FAILURE
        }
    }
}
