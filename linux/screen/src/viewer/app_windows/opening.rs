//! The small window of `guesthouse --app`, for a desktop to show it on. A click on a launcher entry
//! has no terminal, and a machine that is off takes about a minute to come up, so the window says how
//! far the opening has come and goes away when the program's own window is there. An opening that
//! stops is said here too, with the one button that gets past what stopped it.
//!
//! The opening itself is `guesthouse_app_core::headless::open_staged`, on a thread of its own, and
//! what the window says is `guesthouse_app_core::app_windows::opening`. A launch that is over within
//! [`SHOW_AFTER`] shows nothing.

use super::launch::{Request, start_viewer};
use crate::application::{APP_ID, CLOSE_SCREEN_ACTION, use_built_in_icons};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use guesthouse_app_core::app_windows::opening::{self, Action, Offer, Stage, StepState, Stopped, Why};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::headless::{Opening, open_staged, runs, turn_on, wait_screen_closed};
use guesthouse_app_core::log::write_log;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Another id than the app's, or a running app would be asked to activate and this process would end.
const APP_ID_SUFFIX: &str = ".Opening";
/// An opening that is over sooner than this shows no window. A program on a machine that runs has its
/// window about 3 s after the click (measured), and a window that came and went within that time was
/// only a flicker; a machine that has to start takes most of a minute.
const SHOW_AFTER: Duration = Duration::from_secs(3);
/// How long the program's own window is waited for once the program was asked for. A program that only
/// brings the window it has to the front opens none, and the window here goes after this long.
const SHOWN_WAIT: Duration = Duration::from_secs(12);
/// How long the app has to close the machine's screen once it was asked.
const SCREEN_CLOSE_WAIT: Duration = Duration::from_secs(10);
const WIDTH: i32 = 400;
const MARGIN: i32 = 18;
const SPACING: i32 = 12;
const MARK_SIZE: i32 = 16;

/// What the thread that does the opening says to the window.
enum Event {
    /// A line of its own before the stages: a shutdown, or the screen being closed.
    Before(String),
    Stage(Stage),
    Shown,
    Stopped(Stopped),
}

/// What is done before the opening itself.
#[derive(Clone, Copy, PartialEq, Eq)]
enum First {
    Nothing,
    /// App windows is turned on, and a machine that runs is shut down for it.
    TurnOn,
    /// The app was asked to close the machine's screen, which is waited for.
    ScreenClosing,
}

struct Inner {
    application: adw::Application,
    window: adw::ApplicationWindow,
    /// The lines of an opening under way, or the words of one that stopped.
    content: gtk::Box,
    buttons: gtk::Box,
    context: Arc<Context>,
    request: Request,
    /// The machine's id, which the app knows it by. The word that was given if no machine has it.
    machine_id: String,
    machine_name: String,
    program_name: String,
    was_off: Cell<bool>,
    /// Counts the openings begun, so that what an earlier one still says is not taken for the newest.
    round: Cell<u32>,
    over: Cell<bool>,
    /// Set by the opening's thread once the program was asked for, whatever becomes of the window.
    opened: Arc<AtomicBool>,
    hold: RefCell<Option<gio::ApplicationHoldGuard>>,
}

#[derive(Clone)]
struct OpeningWindow(Rc<Inner>);

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    gtk::Label::builder().label(text).xalign(0.0).wrap(true).css_classes(classes.to_vec()).build()
}

fn clear(holder: &gtk::Box) {
    while let Some(child) = holder.first_child() {
        holder.remove(&child);
    }
}

/// Asks the app, which holds the machine's screen, to close it. The app is another process, reached
/// by the action it has on the session's bus under its own name.
fn ask_app_to_close_screen(machine_id: &str) -> Result<(), glib::Error> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    let path = format!("/{}", APP_ID.replace('.', "/"));
    let actions = gio::DBusActionGroup::get(&bus, Some(APP_ID), &path);
    actions.activate_action(CLOSE_SCREEN_ACTION, Some(&machine_id.to_variant()));
    Ok(())
}

impl OpeningWindow {
    fn new(
        application: &adw::Application,
        context: Arc<Context>,
        request: Request,
        opened: Arc<AtomicBool>,
    ) -> Self {
        let machine = super::find_machine(&context, &request.machine).ok();
        let program_name = match &machine {
            Some(machine) => opening::program_name(&context, machine, &request.program, request.start_menu),
            None => request.program.clone(),
        };
        let (machine_id, machine_name) = match machine {
            Some(machine) => (machine.id, machine.name),
            None => (request.machine.clone(), request.machine.clone()),
        };
        let content = gtk::Box::new(gtk::Orientation::Vertical, SPACING);
        // The window is never lower than libadwaita's least, so what is over lies above the buttons.
        content.set_vexpand(true);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, SPACING);
        buttons.set_halign(gtk::Align::End);
        let body = gtk::Box::new(gtk::Orientation::Vertical, MARGIN);
        body.set_margin_top(SPACING);
        body.set_margin_bottom(MARGIN);
        body.set_margin_start(MARGIN);
        body.set_margin_end(MARGIN);
        body.append(&content);
        body.append(&buttons);
        let page = adw::ToolbarView::new();
        // A window this small and short-lived is closed, not put away.
        page.add_top_bar(&adw::HeaderBar::builder().decoration_layout(":close").build());
        page.set_content(Some(&body));
        let window = adw::ApplicationWindow::builder()
            .application(application)
            .title(opening::title(&program_name))
            .default_width(WIDTH)
            .resizable(false)
            .content(&page)
            .build();
        let this = Self(Rc::new(Inner {
            application: application.clone(),
            window,
            content,
            buttons,
            context,
            request,
            machine_id,
            machine_name,
            program_name,
            was_off: Cell::new(false),
            round: Cell::new(0),
            over: Cell::new(false),
            opened,
            // With no window shown yet the application would end at once.
            hold: RefCell::new(Some(application.hold())),
        }));
        let closing = this.clone();
        this.0.window.connect_close_request(move |_| {
            closing.end();
            glib::Propagation::Proceed
        });
        this
    }

    fn end(&self) {
        self.0.over.set(true);
        self.0.hold.borrow_mut().take();
        self.0.application.quit();
    }

    /// Begins an opening, the first or one a button asked for, and shows the window if it lasts.
    fn begin(&self, first: First) {
        let inner = &self.0;
        // Each window's picture is a surface under the compositor's control, which only a Wayland
        // session has, so the viewer would end at once: said here, before a machine is started for it.
        if gdk::Display::default().and_downcast::<gdk_wayland::WaylandDisplay>().is_none() {
            return self.stopped(&Stopped::new(Why::NotWayland, opening::NOT_WAYLAND));
        }
        let round = inner.round.get() + 1;
        inner.round.set(round);
        inner.was_off.set(false);
        inner.window.set_title(Some(&opening::title(&inner.program_name)));
        self.show_lines(&[(opening::title(&inner.program_name), StepState::Now)]);
        let (sender, receiver) = async_channel::unbounded::<Event>();
        let (context, request) = (inner.context.clone(), inner.request.clone());
        let (machine_name, opened) = (inner.machine_name.clone(), inner.opened.clone());
        std::thread::spawn(move || work(&context, &request, &machine_name, first, &opened, &sender));
        let this = self.clone();
        glib::spawn_future_local(async move {
            while let Ok(event) = receiver.recv().await {
                if this.0.round.get() != round || this.0.over.get() {
                    return;
                }
                this.take(event);
            }
        });
        let this = self.clone();
        glib::timeout_add_local_once(SHOW_AFTER, move || {
            if !this.0.over.get() {
                this.0.window.present();
            }
        });
    }

    fn take(&self, event: Event) {
        let inner = &self.0;
        match event {
            Event::Before(text) => self.show_lines(&[(text, StepState::Now)]),
            Event::Stage(stage) => {
                if stage == Stage::Starting {
                    inner.was_off.set(true);
                }
                let steps =
                    opening::steps(&inner.machine_name, &inner.program_name, stage, inner.was_off.get());
                let lines: Vec<(String, StepState)> =
                    steps.into_iter().map(|step| (step.text, step.state)).collect();
                self.show_lines(&lines);
            }
            Event::Shown => self.end(),
            Event::Stopped(stopped) => self.stopped(&stopped),
        }
    }

    /// The lines of an opening under way, and the one button that gives it up.
    fn show_lines(&self, lines: &[(String, StepState)]) {
        let inner = &self.0;
        clear(&inner.content);
        for (text, state) in lines {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, SPACING);
            let mark: gtk::Widget = match state {
                StepState::Done => gtk::Image::from_icon_name("object-select-symbolic").upcast(),
                StepState::Now => gtk::Spinner::builder().spinning(true).build().upcast(),
                StepState::Later => gtk::Box::new(gtk::Orientation::Horizontal, 0).upcast(),
            };
            mark.set_size_request(MARK_SIZE, MARK_SIZE);
            row.append(&mark);
            let classes: &[&str] = if *state == StepState::Later { &["dim-label"] } else { &[] };
            row.append(&label(text, classes));
            inner.content.append(&row);
        }
        clear(&inner.buttons);
        let cancel = gtk::Button::with_label("Cancel");
        let this = self.clone();
        cancel.connect_clicked(move |_| this.end());
        inner.buttons.append(&cancel);
    }

    /// An opening that stopped: why, and the way on if there is one. The window comes up for it at once.
    fn stopped(&self, stopped: &Stopped) {
        let inner = &self.0;
        let running = runs(&inner.context, &inner.machine_id);
        let Offer { heading, body, action, log } =
            opening::offer(stopped, &inner.machine_name, &inner.program_name, running);
        inner.window.set_title(Some("Guesthouse"));
        clear(&inner.content);
        inner.content.append(&label(&heading, &["title-4"]));
        inner.content.append(&label(&body, &[]));
        clear(&inner.buttons);
        if log {
            let show = gtk::Button::with_label("Show Log");
            let this = self.clone();
            show.connect_clicked(move |_| {
                let file = gio::File::for_path(this.0.context.paths.log_file());
                gtk::FileLauncher::new(Some(&file)).launch(
                    Some(&this.0.window),
                    gio::Cancellable::NONE,
                    |_| {},
                );
            });
            inner.buttons.append(&show);
        }
        let close = gtk::Button::with_label("Close");
        let this = self.clone();
        close.connect_clicked(move |_| this.end());
        inner.buttons.append(&close);
        if let Some(action) = action {
            let button =
                gtk::Button::builder().label(action.label()).css_classes(["suggested-action"]).build();
            let this = self.clone();
            button.connect_clicked(move |_| this.act(action));
            inner.buttons.append(&button);
            inner.window.set_default_widget(Some(&button));
        }
        inner.window.present();
    }

    fn act(&self, action: Action) {
        let first = match action {
            Action::Again => First::Nothing,
            Action::TurnOn | Action::TurnOnAndRestart => First::TurnOn,
            Action::CloseScreen => {
                if let Err(error) = ask_app_to_close_screen(&self.0.machine_id) {
                    let text = format!("Guesthouse could not be asked to close the screen: {error}.");
                    return self.stopped(&Stopped::new(Why::Other, text));
                }
                First::ScreenClosing
            }
        };
        self.begin(first);
    }
}

/// The opening, on a thread of its own: what a button asked for first, then the same step a terminal
/// gets, and then the wait for the program's window. What it prints goes where the command's did.
fn work(
    context: &Context,
    request: &Request,
    machine_name: &str,
    first: First,
    opened: &AtomicBool,
    sender: &async_channel::Sender<Event>,
) {
    let say = |event: Event| {
        let _ = sender.send_blocking(event);
    };
    let mut out = std::io::stdout();
    let before = match first {
        First::Nothing => Ok(()),
        First::TurnOn => {
            if runs(context, &request.machine) {
                say(Event::Before(opening::shutting_down(machine_name)));
            }
            turn_on(context, &request.machine, &mut out)
        }
        First::ScreenClosing => {
            say(Event::Before(opening::closing_screen(machine_name)));
            wait_screen_closed(context, &request.machine, SCREEN_CLOSE_WAIT)
        }
    };
    let result = before.map_err(|failure| Stopped::new(Why::Other, failure.0)).and_then(|()| {
        let opening =
            Opening { machine: &request.machine, program: &request.program, start_menu: request.start_menu };
        open_staged(context, &opening, &mut start_viewer, &mut out, &mut |stage| say(Event::Stage(stage)))
    });
    match result {
        Ok(asked) => {
            // The step is done here: a window closed during the wait below takes nothing back.
            opened.store(true, Ordering::Relaxed);
            asked.wait_shown(context, SHOWN_WAIT);
            say(Event::Shown);
        }
        Err(stopped) => {
            eprintln!("{}", stopped.text);
            let _ = write_log(context, &format!("guesthouse --app {}: {}", request.machine, stopped.text));
            say(Event::Stopped(stopped));
        }
    }
}

/// Opens the program with the window. The code is a failure unless the program was asked for and a
/// viewer shows the machine's windows, as it is without the window.
pub fn run(context: Arc<Context>, request: Request) -> glib::ExitCode {
    let application = adw::Application::builder()
        .application_id(format!("{APP_ID}{APP_ID_SUFFIX}"))
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let icons = context.paths.runtime.join("icons");
    application.connect_startup(move |_| use_built_in_icons(&icons));
    let opened = Arc::new(AtomicBool::new(false));
    let pieces = RefCell::new(Some((context, request, opened.clone())));
    application.connect_activate(move |application| {
        let Some((context, request, opened)) = pieces.borrow_mut().take() else { return };
        OpeningWindow::new(application, context, request, opened).begin(First::Nothing);
    });
    application.run_with_args::<&str>(&[]);
    if opened.load(Ordering::Relaxed) { glib::ExitCode::SUCCESS } else { glib::ExitCode::FAILURE }
}
