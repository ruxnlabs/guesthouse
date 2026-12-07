//! The screen's window: one machine's screen, in a process of its own (`guesthouse-screen NAME`), and
//! what every part of the screen asks of it: telling the user about things, saving the machine,
//! starting a task, and asking the app for what is the app's. The screen itself is [`ScreenPage`].

mod keys;
mod look;
mod opening;
mod screen_hdr;
mod screen_id;
mod start_over;
mod watch;

pub use screen_hdr::probe as probe_hdr;

use crate::rows::confirm;
use crate::viewer::ScreenPage;
use adw::prelude::*;
use gtk::glib;
use guesthouse_app_core::app_windows::modes::ScreenMark;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::screen::app_request::{AppRequest, ask_app};
use guesthouse_app_core::screen::open_mark::OpenMark;
use guesthouse_app_core::settings::{Fields, read_prefs, write_prefs};
use guesthouse_app_core::tasks::launch;
use serde_json::{Value, json};
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

/// The machine the screen shows, which its parts share and change.
pub type MachineHandle = Rc<RefCell<Machine>>;

const DEFAULT_SIZE: (i32, i32) = (1120, 720);
const SMALLEST_WINDOW: (i32, i32) = (360, 300);
const TOAST_SECONDS: u32 = 6;
const PROBLEM_SECONDS: u32 = 10;
/// The preferences that say how the screen's window was last, apart from the app's own window.
const WIDTH: &str = "screen_width";
const HEIGHT: &str = "screen_height";
const MAXIMIZED: &str = "screen_maximized";
/// The app's own window's size, which a screen's window takes until it has a size of its own: the
/// screen was a page of that window once.
const APP_WIDTH: &str = "width";
const APP_HEIGHT: &str = "height";

struct Inner {
    context: Arc<Context>,
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    machine: MachineHandle,
    /// The machine's file as last read or saved, which a change is saved onto.
    known: RefCell<Machine>,
    page: RefCell<Option<ScreenPage>>,
    /// Held while the window is open, for the app to see it is (`guesthouse_app_core::screen`).
    open_mark: RefCell<Option<OpenMark>>,
    /// Held while the screen has the machine's frames, so that no app windows viewer starts.
    screen_mark: RefCell<Option<ScreenMark>>,
    host_key_down: Cell<bool>,
    watch: RefCell<watch::WatchState>,
    screen_watch: OnceCell<Option<Rc<screen_hdr::ScreenWatch>>>,
}

/// A handle to the window, which any part of the screen can hold.
#[derive(Clone)]
pub struct Window(Rc<Inner>);

fn saved_size(prefs: &Fields, names: [&str; 2], smallest: i32, default: i32) -> i32 {
    let saved = names.iter().find_map(|name| prefs.get(*name).and_then(Value::as_i64));
    saved.map_or(default, |size| (size as i32).max(smallest))
}

impl Window {
    /// The window for this machine, not shown yet. `open_mark` says the screen is open, and goes with
    /// the window.
    pub fn new(
        application: &adw::Application,
        context: Arc<Context>,
        machine: Machine,
        open_mark: Option<OpenMark>,
    ) -> Self {
        let prefs = read_prefs(&context);
        let window = adw::ApplicationWindow::builder()
            .application(application)
            .title(&machine.name)
            .default_width(saved_size(&prefs, [WIDTH, APP_WIDTH], SMALLEST_WINDOW.0, DEFAULT_SIZE.0))
            .default_height(saved_size(&prefs, [HEIGHT, APP_HEIGHT], SMALLEST_WINDOW.1, DEFAULT_SIZE.1))
            .maximized(prefs.get(MAXIMIZED) == Some(&Value::Bool(true)))
            .build();
        let toasts = adw::ToastOverlay::new();
        window.set_content(Some(&toasts));
        let this = Self(Rc::new(Inner {
            context,
            window,
            toasts,
            known: RefCell::new(machine.clone()),
            machine: Rc::new(RefCell::new(machine)),
            page: RefCell::default(),
            open_mark: RefCell::new(open_mark),
            screen_mark: RefCell::default(),
            host_key_down: Cell::new(false),
            watch: RefCell::default(),
            screen_watch: OnceCell::new(),
        }));
        crate::theme::install(&WidgetExt::display(&this.0.window), &prefs);
        screen_id::follow(&this.0.context, this.0.window.upcast_ref());
        this.watch_look();
        keys::add_host_keys(&this);
        this.connect_close();
        this
    }

    /// Shows the window and opens the screen in it.
    pub fn open(&self) {
        self.present();
        self.note_screen_hdr();
        self.open_screen();
        watch::start(self);
    }

    fn connect_close(&self) {
        let this = self.clone();
        self.0.window.connect_close_request(move |_| {
            this.remember_size();
            let page = this.0.page.borrow().clone();
            if let Some(page) = page {
                page.save_thumbnail_now();
                page.on_hiding();
                page.on_hidden();
            }
            this.0.open_mark.borrow_mut().take();
            glib::Propagation::Proceed
        });
    }

    fn remember_size(&self) {
        let window = &self.0.window;
        if !window.is_fullscreen() {
            let maximized = window.is_maximized();
            let mut fields = json!({ MAXIMIZED: maximized });
            if !maximized {
                fields[WIDTH] = window.width().into();
                fields[HEIGHT] = window.height().into();
            }
            self.remember(fields);
        }
    }

    pub fn context(&self) -> Arc<Context> {
        self.0.context.clone()
    }

    pub fn widget(&self) -> &adw::ApplicationWindow {
        &self.0.window
    }

    pub fn machine(&self) -> MachineHandle {
        self.0.machine.clone()
    }

    pub fn present(&self) {
        self.0.window.present();
    }

    /// Closes the window, as its close button does.
    pub fn close(&self) {
        self.0.window.close();
    }

    /// The screen open now, for the page checks.
    pub fn open_page(&self) -> Option<ScreenPage> {
        self.0.page.borrow().clone()
    }

    pub fn toast(&self, text: &str, priority: adw::ToastPriority) {
        let toast = adw::Toast::builder()
            .title(glib::markup_escape_text(text).as_str())
            .timeout(TOAST_SECONDS)
            .priority(priority)
            .build();
        self.0.toasts.add_toast(toast);
    }

    /// Tells the user about a failure, and leaves it in the log with the rest of the story.
    pub fn problem(&self, text: &str) {
        // If the log can't be written, the toast still says what matters.
        let _ = write_log(&self.0.context, &format!("screen: {text}"));
        let toast = adw::Toast::builder()
            .title(glib::markup_escape_text(text).as_str())
            .timeout(PROBLEM_SECONDS)
            .build();
        self.0.toasts.add_toast(toast);
    }

    pub fn remember(&self, fields: Value) {
        let Value::Object(fields) = fields else { return };
        if let Err(failure) = write_prefs(&self.0.context, fields) {
            let _ = write_log(&self.0.context, &format!("screen: could not remember a setting: {failure}"));
        }
    }

    /// Saves what the handle has changed, onto the machine as its file has it now, so that a change
    /// made meanwhile in the app, with `guesthouse-vm` or by a task stays. The handle takes the file as
    /// saved.
    pub fn save_machine(&self, handle: &MachineHandle) {
        let edited = handle.borrow().clone();
        let known = self.0.known.borrow().clone();
        self.0.watch.borrow_mut().writes += 1;
        match edited.save_changes(&self.0.context, &known) {
            Ok(saved) => {
                *self.0.known.borrow_mut() = saved.clone();
                *handle.borrow_mut() = saved;
            }
            Err(failure) => self.problem(&failure.0),
        }
    }

    /// Starts a task for the machine. Nothing waits for it, and a thread only collects it when it ends.
    pub fn launch(&self, action: &str) {
        let machine = self.0.machine.borrow().clone();
        match launch(&self.0.context, action, &machine, &[], None) {
            Ok(mut child) => {
                thread::spawn(move || child.wait());
            }
            Err(failure) => self.problem(&failure.0),
        }
    }

    pub fn shut_down(&self) {
        self.launch("stop");
    }

    pub fn force_off(&self) {
        let this = self.clone();
        confirm(
            self.widget(),
            "Force Off?",
            "This cuts the power. The guest gets no chance to save anything.",
            "Force Off",
            move || this.launch("force"),
        );
    }

    /// Asks the app for what is the app's: the machine's settings, or a report.
    pub fn ask_app(&self, request: &AppRequest) {
        let token = self.activation_token();
        if let Err(failure) = ask_app(&self.0.context, request, token.as_deref()) {
            self.problem(&failure.0);
        }
    }

    /// The desktop's token for another program's window to take the focus with, as this window has it.
    fn activation_token(&self) -> Option<String> {
        let context = WidgetExt::display(self.widget()).app_launch_context();
        context.startup_notify_id(None::<&gtk::gio::AppInfo>, &[]).map(String::from)
    }

    /// The screen has let go of the machine.
    pub fn screen_closed(&self) {
        self.0.page.borrow_mut().take();
        self.0.screen_mark.borrow_mut().take();
    }
}
