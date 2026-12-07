//! `guesthouse`: the library of machines, drawn with the shared GPUI window. A machine's screen is
//! `guesthouse-screen`'s; the AppImage's install window is still the GTK app's, `guesthouse-gtk`.
//!
//! The main thread runs the window (`window.rs`), another the controller (`app/`), which owns the
//! app's state and hears everything as a message. `linux/app/README.md` says how it fits together.

mod actions;
mod app;
mod args;
mod gpu_loss;
mod instance;
#[cfg(feature = "preview")]
mod preview;
mod shell;
#[cfg(test)]
mod tests;
mod view_model;
mod window;

use app::{App, Jobs, MainAsk, Message, Start};
use args::Launch;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::{log_panics, write_log};
use guesthouse_app_core::paths::Paths;
use guesthouse_app_core::screen::PROGRAM;
use guesthouse_app_core::screen::app_request::AppRequest;
use instance::{Asked, Claim};
use std::env;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// The GTK app, beside this program, which still has the AppImage's install window.
const GTK_PROGRAM: &str = "guesthouse-gtk";
/// Exit code for a program that isn't there, as a shell gives.
const NOT_FOUND: u8 = 127;
/// Arguments a start over leaves out: a login's machines are running already.
const LEFT_OUT_ON_RESTART: &[&str] = &[args::AT_LOGIN];
/// Set, the app does nothing by itself to the store, the preferences or a VM (`App::look_only`).
const LOOK_ONLY: &str = "GUESTHOUSE_APP_LOOK_ONLY";

fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let install_from = env::var_os(args::INSTALL_VARIABLE).map(PathBuf::from);
    let (request, at_login) = match args::read(&arguments, install_from) {
        Launch::Install(_) => return hand_over(&gtk_program(), &arguments),
        Launch::Screen(arguments) => return hand_over(&Paths::from_process().binary(PROGRAM), &arguments),
        Launch::Wrong(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(2);
        }
        Launch::App { request, at_login } => (request, at_login),
    };
    #[cfg(feature = "preview")]
    if let Some(code) = preview::run_if_asked() {
        return code;
    }
    let context = match Context::from_process() {
        Ok(context) => Arc::new(context),
        Err(failure) => {
            eprintln!("guesthouse: {failure}");
            return ExitCode::FAILURE;
        }
    };
    log_panics(&context);
    // One app at a time: a second start hands its request to the first and ends.
    let instance = match instance::claim(&context.paths.runtime) {
        Ok(Claim::First(instance)) => instance,
        Ok(Claim::Running) => {
            let token = env::var("XDG_ACTIVATION_TOKEN").or_else(|_| env::var("DESKTOP_STARTUP_ID")).ok();
            return match instance::send(&context.paths.runtime, &Asked { request, token }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("guesthouse: the app is running but didn't answer: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        Err(error) => {
            eprintln!("guesthouse: could not claim {}: {error}", context.paths.runtime.display());
            return ExitCode::FAILURE;
        }
    };
    // To try a build against a real store: the app changes nothing by itself, only what is clicked.
    // A second start hands over before this, so it changes nothing either.
    let look_only = env::var_os(LOOK_ONLY).is_some();
    if !look_only {
        context.keep_private();
    }
    // Before anything of GPUI's: it panics where no window can open.
    if let Err(why) = guesthouse_ui::check_window() {
        eprintln!("guesthouse: the window can't open here: {why}");
        let _ = write_log(&context, &format!("app: the window can't open here: {why}"));
        return ExitCode::FAILURE;
    }
    let restart = env::var(gpu_loss::VARIABLE).ok().and_then(|note| gpu_loss::Restart::from_value(&note));
    // SAFETY: no other thread runs yet. Taken out so that nothing the app starts gets it.
    unsafe { env::remove_var(gpu_loss::VARIABLE) };
    let shown: Arc<Mutex<Option<String>>> = Arc::default();
    gpu_loss::watch(&context, restart.clone(), shown.clone(), LEFT_OUT_ON_RESTART);

    let (inbox, messages) = mpsc::channel::<Message>();
    let (asks, main_asks) = mpsc::channel::<MainAsk>();
    let models: window::Models = Arc::default();
    let heard = Mutex::new(inbox.clone());
    let socket = instance.listen(move |asked| {
        if let Ok(inbox) = heard.lock() {
            let _ = inbox.send(Message::Asked(asked));
        }
    });
    let ticks = inbox.clone();
    thread::Builder::new()
        .name("app-tick".into())
        .spawn(move || {
            while ticks.send(Message::Tick).is_ok() {
                thread::sleep(Duration::from_secs(1));
            }
        })
        .expect("spawn the tick thread");
    let mut app = App::new(Start {
        context: context.clone(),
        jobs: Jobs::Threads { context: context.clone(), answers: inbox.clone() },
        at_login: at_login && restart.is_none() && !look_only,
        look_only,
        machine: restart.and_then(|note| note.machine),
        main: Some(asks),
        shown,
    });
    app.connect_shell(inbox.clone());
    // What this start asked beyond the window, as a second start's would be.
    if request != AppRequest::Window {
        let _ = inbox.send(Message::Asked(Asked { request, token: None }));
    }
    let controller_models = models.clone();
    let controller = thread::Builder::new()
        .name("app-controller".into())
        .spawn(move || app::run(app, messages, controller_models))
        .expect("spawn the controller");
    window::run(main_asks, inbox, models);
    let _ = controller.join();
    let _ = std::fs::remove_file(socket);
    ExitCode::SUCCESS
}

/// The GTK app beside this one, with the same name's ending: `guesthouse-no-hdr` hands to
/// `guesthouse-gtk-no-hdr`.
fn gtk_program() -> PathBuf {
    let this = env::current_exe().unwrap_or_else(|_| PathBuf::from("guesthouse"));
    let ending = this
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("guesthouse"))
        .unwrap_or("")
        .to_owned();
    this.with_file_name(format!("{GTK_PROGRAM}{ending}"))
}

fn hand_over(program: &std::path::Path, arguments: &[String]) -> ExitCode {
    let error = Command::new(program).args(arguments).exec();
    eprintln!("guesthouse: {} could not be started: {error}", program.display());
    ExitCode::from(NOT_FOUND)
}
