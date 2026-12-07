//! `guesthouse`: the desktop app.

use guesthouse_app_core::paths::Paths;
use guesthouse_app_core::screen::app_request::AppRequest;
use guesthouse_app_core::screen::{FORWARDED, PROGRAM};
use guesthouse_app_gtk::application;
use guesthouse_app_gtk::{gpu_reset, installer};
use guesthouse_screen::gdk_flags;
use std::env;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

/// `--app-windows` and `--app` are the screen program's now. Launcher entries written by earlier
/// versions name this program, so it hands them over, as the same process.
fn hand_over_to_the_screen(arguments: &[String]) -> gtk::glib::ExitCode {
    let program = Paths::from_process().binary(PROGRAM);
    let error = Command::new(&program).args(arguments).exec();
    eprintln!("{} could not be started: {error}", program.display());
    gtk::glib::ExitCode::FAILURE
}

fn main() -> gtk::glib::ExitCode {
    if let Some(flags) = gdk_flags::wanted() {
        // SAFETY: nothing else is running yet, and GTK reads this when it starts, which is after this.
        unsafe { env::set_var(gdk_flags::VARIABLE, flags) };
    }
    // The AppImage's own run, which installs the release it carries and opens nothing else.
    if let Some(payload) = env::var_os(installer::VARIABLE).map(PathBuf::from) {
        // SAFETY: nothing else is running yet. Taken out so that nothing the installer starts gets it.
        unsafe { env::remove_var(installer::VARIABLE) };
        return installer::run(&payload);
    }
    let arguments: Vec<String> = env::args().skip(1).collect();
    if arguments.first().is_some_and(|first| FORWARDED.contains(&first.as_str())) {
        return hand_over_to_the_screen(&arguments);
    }
    // What a screen asks of the app.
    let request = match AppRequest::from_arguments(&arguments) {
        Some(Ok(request)) => Some(request),
        Some(Err(text)) => {
            eprintln!("{text}");
            return gtk::glib::ExitCode::FAILURE;
        }
        None => None,
    };
    let restart = env::var(gpu_reset::VARIABLE).ok().and_then(|note| gpu_reset::Restart::from_value(&note));
    // SAFETY: nothing else is running yet. Taken out so that nothing the app starts gets it.
    unsafe { env::remove_var(gpu_reset::VARIABLE) };
    application::run(restart, request)
}
