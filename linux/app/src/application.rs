//! The application: one window, which no VM depends on. Each machine's screen is a process of its own
//! (`guesthouse_app_core::screen`).

use crate::gpu_reset::{self, Restart};
use crate::login::AT_LOGIN;
use crate::window::Window;
use adw::prelude::*;
use gtk::{gio, glib};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::log_panics;
use guesthouse_app_core::screen::app_request::AppRequest;
pub use guesthouse_screen::icons::{APP_ID, own_icon, use_built_in_icons};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// What a screen asks of the app (`guesthouse --settings ID`, `--report`), as actions of the
/// application, which a second start of the app activates in the running one over the session's bus.
const SETTINGS_ACTION: &str = "machine-settings";
const REPORT_ACTION: &str = "report";
const RESET_TEXT: &str = "The graphics card was reset, so Guesthouse started over";
/// Builds the application around this context, and calls `started` with its window. `restart` is the
/// note of a process that lost the GPU and started this one over.
pub fn application(
    context: Arc<Context>,
    restart: Option<Restart>,
    started: impl Fn(&Window) + 'static,
) -> adw::Application {
    let application = adw::Application::builder().application_id(APP_ID).build();
    let icons = context.paths.runtime.join("icons");
    let window: Rc<RefCell<Option<Window>>> = Rc::default();
    let context_for_quit = context.clone();
    add_request_actions(&application, &window);
    application.connect_activate(move |application| {
        let mut slot = window.borrow_mut();
        let window = slot.get_or_insert_with(|| {
            let window = Window::new(application, context.clone());
            // A run that a login started stays out of the way when there's an icon to call it by.
            if !(crate::login::started_at_login() && window.has_tray()) {
                window.present();
            }
            window.note_screen_hdr();
            window.offer_setup();
            window.say_if_there_is_an_update();
            if restart.is_some() {
                window.toast(RESET_TEXT, adw::ToastPriority::High);
            }
            // Each screen is a process of its own, and starts itself over.
            let (lost, earlier) = (context.clone(), restart.clone());
            gpu_reset::when_lost(move || {
                let note = Restart { at: gpu_reset::now(), ..Restart::default() };
                gpu_reset::start_over(&lost, &note, earlier.as_ref(), &[AT_LOGIN]);
            });
            started(&window);
            // Pairing an earlier run left open is closed, and what it held given back.
            let launched = context.clone();
            std::thread::spawn(move || guesthouse_app_core::remote_view::launched(&launched));
            window
        });
        // Started again while it runs: that's someone asking for the window.
        window.present();
    });
    application.connect_startup(move |_| use_built_in_icons(&icons));
    let quitting = context_for_quit;
    // Pairing closes when the app quits, as nobody is left to answer a device.
    application.connect_shutdown(move |_| guesthouse_app_core::remote_view::quitting(&quitting));
    application
}

fn add_request_actions(application: &adw::Application, window: &Rc<RefCell<Option<Window>>>) {
    let settings = gio::SimpleAction::new(SETTINGS_ACTION, Some(glib::VariantTy::STRING));
    let shown = window.clone();
    settings.connect_activate(move |_, machine_id| {
        let window = shown.borrow().clone();
        let (Some(window), Some(machine_id)) = (window, machine_id.and_then(|id| id.str())) else { return };
        window.present();
        if window.widget().visible_dialog().is_none()
            && let Some(card) = window.card(machine_id)
        {
            card.show_settings();
        }
    });
    application.add_action(&settings);
    let report = gio::SimpleAction::new(REPORT_ACTION, None);
    let shown = window.clone();
    report.connect_activate(move |_, _| {
        let window = shown.borrow().clone();
        if let Some(window) = window {
            window.present();
            crate::report_dialog::show(&window);
        }
    });
    application.add_action(&report);
}

/// Does what a screen asked, in this process or in the app that runs.
fn activate(application: &adw::Application, request: &AppRequest) {
    match request {
        AppRequest::Window => application.activate(),
        AppRequest::Settings(machine_id) => {
            application.activate_action(SETTINGS_ACTION, Some(&machine_id.to_variant()))
        }
        AppRequest::Report => application.activate_action(REPORT_ACTION, None),
    }
}

/// `restart` is the note of a process that lost the GPU and started this one over. `request` is what
/// a screen asked of the app, if it was a screen that started it.
pub fn run(restart: Option<Restart>, request: Option<AppRequest>) -> glib::ExitCode {
    let context = match Context::from_process() {
        Ok(context) => Arc::new(context),
        Err(error) => {
            eprintln!("{error}");
            return glib::ExitCode::FAILURE;
        }
    };
    context.keep_private();
    log_panics(&context);
    gpu_reset::watch();
    if restart.is_some() {
        gpu_reset::wait_for_the_name(APP_ID);
    }
    let at_login = crate::login::started_at_login();
    let application = application(context, restart, move |window| {
        if at_login {
            window.start_machines_for_login();
        }
    });
    if let Some(request) = request.filter(|request| *request != AppRequest::Window) {
        if let Err(error) = application.register(gio::Cancellable::NONE) {
            eprintln!("{error}");
            return glib::ExitCode::FAILURE;
        }
        if application.is_remote() {
            activate(&application, &request);
            if let Some(bus) = application.dbus_connection() {
                let _ = bus.flush_sync(gio::Cancellable::NONE);
            }
            return glib::ExitCode::SUCCESS;
        }
        // The app's first process: its window comes first, and then what was asked.
        let pending = RefCell::new(Some(request));
        application.connect_activate(move |application| {
            if let Some(request) = pending.borrow_mut().take() {
                activate(application, &request);
            }
        });
    }
    // GTK would refuse the autostart file's own argument, and the app takes no others.
    application.run_with_args::<&str>(&[])
}
