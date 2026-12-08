//! The machine's app windows in one process. The hub owns what there is one of for the machine, the
//! frames and the input (in a screen that is in no window), and the link to the guest's helper. It
//! keeps one view for each cell that is shown, and hands every frame to all of them.

use super::cell_picture::Guest;
use super::plan::{
    BetweenModes, ScaleFollow, SizeFollow, Step, focus_request, owned_windows, owner_window, scale_to_follow,
    steps,
};
use super::secure::SecureWindow;
use super::super_tap::SuperTap;
use super::view::{View, add_style};
use crate::viewer::screen::Screen;
use crate::viewer::slot_hold::HeldFrame;
use crate::viewer::window_size::{GuestSizer, device_pixels, largest_at, stepped_width};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use guesthouse_app_core::app_windows::{
    Cell, Desktop, Fit, MachineLink, Point, Request, Size, Status, Update, WINDOWS_STEPS,
};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::write_log;
use std::cell::{Cell as Slot, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// How often the link to the helper is looked at. Each look is a drain of a channel.
const LOOK: Duration = Duration::from_millis(15);
/// How often the machine is asked whether it still runs.
const CHECK_RUNNING: Duration = Duration::from_secs(2);
/// How long after the pointer left a view the guest's is taken off what it was over (`pointer_left`).
const POINTER_REST: Duration = Duration::from_millis(150);
/// How long a frame left out between two modes has to be the newest before it is shown (`show_left_out`).
const LEFT_OUT_STILL: Duration = Duration::from_millis(500);
/// The variable that asks every daemon and viewer of the app for a fuller log.
const VERBOSE: &str = "GUESTHOUSE_VERBOSE";

pub struct Hub {
    application: adw::Application,
    context: Arc<Context>,
    machine: String,
    screen: Screen,
    link: RefCell<Option<MachineLink>>,
    views: RefCell<BTreeMap<String, Rc<View>>>,
    hosted: RefCell<BTreeMap<String, bool>>,
    /// The cell the guest was last told has the focus.
    focus_sent: RefCell<Option<String>>,
    verbose: bool,
    ended: Slot<bool>,
    hold: RefCell<Option<gio::ApplicationHoldGuard>>,
    mismatch_said: Slot<bool>,
    /// Whether the guest is between two modes of its screen, whose frames no window shows.
    between_modes: Slot<BetweenModes>,
    /// The guest's input desktop is the normal one, where the cells mean what they say.
    input_allowed: Slot<bool>,
    /// A Super press held back until the next key says whether it's the desktop's tap.
    super_tap: RefCell<SuperTap>,
    /// Counts the pointer's moves over the views, and the buttons held down in the guest (`pointer_left`).
    pointer_moves: Slot<u64>,
    buttons_held: Slot<u32>,
    /// What the views were last told of Windows' scale.
    guest: RefCell<Guest>,
    scale_follow: RefCell<ScaleFollow>,
    size_follow: RefCell<SizeFollow>,
    sizer: Sizer,
    /// The floor and ceiling the helper was last told, cleared when the link comes up again.
    screen_said: RefCell<Option<(Size, Size)>>,
    /// Whether the helper was told what this host does by itself (`can`), cleared with the above.
    can_said: Slot<bool>,
    /// The window that last had the focus.
    focus_id: RefCell<Option<String>>,
    /// The monitor scale Windows was last made to follow, for the log.
    focus_scale: Slot<Option<f64>>,
    /// The guest's screen as the helper last said it, so a new mode is seen.
    screen_seen: Slot<Option<Size>>,
    /// The newest frame and the guest's SDR white with it, kept so a window that opens or comes back
    /// into sight shows it at once on a still guest. It holds its slot until the next frame.
    newest: RefCell<Option<(HeldFrame, Option<u32>)>>,
    /// The newest frame that was left out between two modes (`BetweenModes`) and since when, to show
    /// after all once the guest has drawn nothing more for `LEFT_OUT_STILL`: then it is the guest's
    /// screen as it stands, and its windows would keep the picture of the mode before until
    /// something moved in the guest.
    left_out: RefCell<Option<(HeldFrame, Option<u32>, Instant)>>,
    /// The helper's screen at the last look, to see when it names another.
    screen_was: Slot<Size>,
    /// The machine's refresh rate, which bounds the screen its display driver can set (`largest_at`).
    refresh_hz: u32,
    /// The one window with the guest's whole frame, while its input desktop is not the normal one.
    secure: RefCell<Option<Rc<SecureWindow>>>,
    /// What waits for a frame of the screen the cells are laid out on: the windows still to be shown.
    for_a_frame: RefCell<Vec<Box<dyn FnOnce()>>>,
}

use std::sync::Arc;

impl Hub {
    pub fn start(
        application: &adw::Application,
        context: Arc<Context>,
        machine: String,
        screen: Screen,
        link: MachineLink,
        sizer: Sizer,
        running: impl Fn() -> bool + 'static,
    ) -> Rc<Self> {
        let refresh_hz =
            guesthouse_app_core::machine::load(&context, &machine).map_or(60, |machine| machine.refresh_hz);
        let hub = Rc::new(Self {
            refresh_hz,
            application: application.clone(),
            context,
            machine,
            screen,
            link: RefCell::new(Some(link)),
            views: RefCell::default(),
            hosted: RefCell::default(),
            focus_sent: RefCell::default(),
            verbose: std::env::var_os(VERBOSE).is_some(),
            ended: Slot::new(false),
            hold: RefCell::new(Some(application.hold())),
            mismatch_said: Slot::new(false),
            between_modes: Slot::default(),
            input_allowed: Slot::new(true),
            super_tap: RefCell::default(),
            pointer_moves: Slot::new(0),
            buttons_held: Slot::new(0),
            guest: RefCell::default(),
            scale_follow: RefCell::default(),
            size_follow: RefCell::default(),
            sizer,
            screen_said: RefCell::default(),
            can_said: Slot::new(false),
            focus_id: RefCell::default(),
            focus_scale: Slot::new(None),
            screen_seen: Slot::new(None),
            newest: RefCell::default(),
            left_out: RefCell::default(),
            screen_was: Slot::new(Size { w: 0, h: 0 }),
            for_a_frame: RefCell::default(),
            secure: RefCell::new(None),
        });
        add_style(&gdk::Display::default().expect("a display"));
        let (weak, ticking) = (Rc::downgrade(&hub), Rc::downgrade(&hub));
        hub.screen.start_headless(
            move |frame, sdr_white_nits| {
                if let Some(hub) = weak.upgrade() {
                    hub.on_frame(frame, sdr_white_nits);
                }
            },
            move || {
                if let Some(hub) = ticking.upgrade() {
                    hub.tick();
                }
            },
        );
        let weak = Rc::downgrade(&hub);
        glib::timeout_add_local(LOOK, move || match weak.upgrade() {
            Some(hub) if !hub.ended.get() => {
                hub.look();
                hub.show_left_out();
                glib::ControlFlow::Continue
            }
            _ => glib::ControlFlow::Break,
        });
        let weak = Rc::downgrade(&hub);
        glib::timeout_add_local(CHECK_RUNNING, move || match weak.upgrade() {
            Some(hub) if !hub.ended.get() => {
                if !running() {
                    hub.note("the machine has stopped, app windows was turned off, or its screen was opened, so the app windows end");
                    hub.end();
                    return glib::ControlFlow::Break;
                }
                glib::ControlFlow::Continue
            }
            _ => glib::ControlFlow::Break,
        });
        hub.note(&format!("app windows for {}: started", hub.machine));
        hub
    }

    pub fn application(&self) -> &adw::Application {
        &self.application
    }

    /// Windows' scale as the views are to go by.
    pub fn guest(&self) -> Guest {
        self.guest.borrow().clone()
    }

    /// What the helper says of Windows' scale now.
    fn guest_from_model(&self) -> Guest {
        let link = self.link.borrow();
        let model = link.as_ref().map(|link| link.client.model());
        let percent = model.map_or(100, |model| model.scale_percent());
        let offered = model.and_then(|model| model.steps()).map_or(WINDOWS_STEPS.to_vec(), <[u32]>::to_vec);
        Guest { percent, offered, fit: Fit::Sharp }
    }

    /// Asks Windows for the step the focused window's monitor wants, once it has stayed there; with no
    /// focus, the step of the monitor the windows are on (`scale_to_follow`). Only a helper that
    /// reported the steps it offers is asked.
    fn follow_scale(&self) {
        let windows: Vec<Rc<View>> =
            self.views.borrow().values().filter(|view| !view.is_popup()).cloned().collect();
        if let Some(active) = windows.iter().find(|view| view.is_active()) {
            self.focus_id.replace(Some(active.id.clone()));
        }
        let focused = self.focus_id.borrow().as_ref().and_then(|id| self.views.borrow().get(id).cloned());
        let shown: Vec<f64> = windows.iter().filter_map(|view| view.known_scale()).collect();
        let scale =
            scale_to_follow(focused.and_then(|view| view.known_scale()), &shown, largest_monitor_scale());
        self.focus_scale.set(scale);
        let (guest, offered, screen, layout) = {
            let link = self.link.borrow();
            let Some(model) = link.as_ref().map(|link| link.client.model()) else { return };
            let offered = model.steps().map(<[u32]>::to_vec).unwrap_or_default();
            (model.scale_percent(), offered, model.screen(), model.seq())
        };
        if self.screen_seen.replace(Some(screen)).is_some_and(|seen| seen != screen) {
            self.scale_follow.borrow_mut().screen_changed();
        }
        let step =
            self.scale_follow.borrow_mut().look(self.focus_scale.get(), guest, &offered, Instant::now());
        if let Some(percent) = step {
            self.note(&format!(
                "the windows are to be right for a monitor at {:?}: Windows is asked for {percent} %",
                self.focus_scale.get()
            ));
            self.request(Request::Scale { percent });
            // The windows that are open keep their pictures until the helper has laid them out anew.
            if percent != guest && !windows.is_empty() {
                let mut between = self.between_modes.get();
                between.scale_asked(layout, Instant::now());
                self.between_modes.set(between);
            }
        }
    }

    /// Whether Windows is about to be at another scale, so that a size in its pixels is not asked now.
    pub fn scale_pending(&self) -> bool {
        let guest = self.link.borrow().as_ref().map(|link| link.client.model().scale_percent());
        guest.is_some_and(|guest| self.scale_follow.borrow().pending(guest, Instant::now()))
    }

    /// Tells every view when Windows' scale changed.
    fn follow_guest(&self) {
        let now = self.guest_from_model();
        if *self.guest.borrow() == now {
            return;
        }
        self.note(&format!("Windows' scale is {} %", now.percent));
        self.guest.replace(now.clone());
        let views: Vec<Rc<View>> = self.views.borrow().values().cloned().collect();
        for view in views {
            view.set_guest(now.clone());
        }
        if let Some(secure) = self.secure.borrow().as_ref() {
            secure.set_guest(now.clone());
        }
    }

    /// Tells the helper the smallest and largest screen the host wants, when they change, and sets the
    /// screen it then says its windows need.
    fn follow_screen(&self) {
        if !self.can_said.replace(true) {
            self.request(Request::Can { maximize: true });
        }
        let focused = self.views.borrow().values().find(|view| view.is_active()).cloned();
        let Some(floor) = screen_floor(focused.as_deref()) else { return };
        let (need, screen) = {
            let link = self.link.borrow();
            let Some(model) = link.as_ref().map(|link| link.client.model()) else { return };
            (model.need(), model.screen())
        };
        let height = need.map_or(screen.h.max(floor.h), |need| need.h);
        let (most_w, most_h) = largest_at(self.refresh_hz, floor.w.max(0) as u32, height.max(0) as u32);
        let ceiling = Size { w: most_w as i32, h: most_h as i32 };
        if *self.screen_said.borrow() != Some((floor, ceiling)) {
            self.screen_said.replace(Some((floor, ceiling)));
            self.note(&format!(
                "the guest's screen may be from {}x{} to {}x{}",
                floor.w, floor.h, ceiling.w, ceiling.h
            ));
            self.request(Request::Screen { floor, ceiling });
        }
        // In steps past the monitor's own width: a size the driver lists already costs a third of a new one.
        let step =
            |width: i32| stepped_width(width.max(0) as u32, floor.w.max(0) as u32, ceiling.w.max(0) as u32);
        let need = need.map(|need| Size { w: step(need.w) as i32, ..need });
        let Some(size) = self.size_follow.borrow_mut().look(need, screen, Instant::now()) else { return };
        self.note(&format!("the guest's windows need a screen of {}x{}", size.w, size.h));
        self.sizer.ask(&self.context, size);
    }

    /// A view's surface was given another scale by the compositor: a monitor's scale changed, or the
    /// window went to a monitor of another scale. Its popups go by its ratio.
    pub fn scale_changed(&self, id: &str) {
        let Some(view) = self.views.borrow().get(id).cloned() else { return };
        let children: Vec<Rc<View>> = view
            .children
            .borrow()
            .iter()
            .filter_map(|child| self.views.borrow().get(child).cloned())
            .collect();
        for child in children {
            child.replace_popup(&view);
        }
    }

    /// For the log.
    /// The compositor refused a view's buffer of `frame`: the frames are asked for again in a
    /// layout it may take, so no window stays black.
    pub fn views_refused(&self, frame: &HeldFrame) {
        self.screen.views_refused(frame);
    }

    pub fn note(&self, text: &str) {
        let _ = write_log(&self.context, &format!("app windows: {text}"));
    }

    /// What an event did, a line each, in the log with `GUESTHOUSE_VERBOSE` and not without it.
    pub fn trace(&self, text: &str) {
        if self.verbose {
            self.note(text);
        }
    }

    pub fn screen_size(&self) -> Size {
        let link = self.link.borrow();
        link.as_ref().map_or(Size { w: 1920, h: 1080 }, |link| link.client.model().screen())
    }

    pub fn request(&self, request: Request) {
        let kind = request.kind();
        let sent = self.link.borrow_mut().as_mut().map(|link| link.client.request(request));
        self.trace(&format!("request {kind} sent as {sent:?}"));
    }

    /// A host window got the focus, so the guest's window becomes the foreground one.
    pub fn focus(&self, cell: &Cell) {
        // The window with the whole frame has the guest's input while it is there.
        if self.secure.borrow().is_some() {
            return;
        }
        let request = focus_request(self.focus_sent.borrow().as_deref(), cell);
        if let Some(request) = request {
            *self.focus_sent.borrow_mut() = Some(cell.id.clone());
            self.request(request);
        }
    }

    /// Lets go in the guest of every key and button held down through the host, as the window they
    /// went through lost the keyboard.
    pub fn release_held(&self) {
        self.super_tap.borrow_mut().forget();
        self.screen.release_everything();
    }

    /// A host window lost the focus: nothing it held down in the guest stays down.
    pub fn lost_focus(&self, id: &str) {
        if self.focus_sent.borrow().as_deref() == Some(id) {
            *self.focus_sent.borrow_mut() = None;
        }
        self.super_tap.borrow_mut().forget();
        self.screen.release_everything();
        self.buttons_held.set(0);
    }

    pub fn send_pointer(&self, point: Point) {
        if !self.input_allowed.get() {
            return;
        }
        self.screen.send_pointer(point, self.screen_size());
    }

    /// The pointer is over a view, wherever on it.
    pub fn pointer_here(&self) {
        self.pointer_moves.set(self.pointer_moves.get().wrapping_add(1));
    }

    /// The pointer left a view. The guest's pointer stays where it was last sent, and there it goes on
    /// hovering. Measured: a maximized window was put back by two clicks on its title bar and got smaller,
    /// the guest's pointer was then over that window's maximize button, and Windows' snap layouts came up
    /// over the window beside it and took its next click. So when the pointer has come to no other view
    /// a moment later and no button is held, the guest's is put on its screen's first pixel: a window's
    /// corner or the desktop, where nothing answers to a pointer that rests.
    pub fn pointer_left(self: &Rc<Self>) {
        let moves = self.pointer_moves.get();
        let hub = Rc::downgrade(self);
        glib::timeout_add_local_once(POINTER_REST, move || {
            let Some(hub) = hub.upgrade() else { return };
            let rests =
                hub.pointer_moves.get() == moves && hub.buttons_held.get() == 0 && hub.input_allowed.get();
            hub.trace(&format!(
                "the pointer left a view: {} buttons held, so the guest's {}",
                hub.buttons_held.get(),
                if rests { "rests at 0,0" } else { "stays" }
            ));
            if rests {
                hub.screen.send_pointer(Point::default(), hub.screen_size());
            }
        });
    }

    pub fn send_button(&self, name: &'static str, down: bool) {
        if !self.input_allowed.get() && down {
            return;
        }
        if down {
            let before = self.super_tap.borrow_mut().button();
            for (keycode, down) in before {
                self.screen.send_key(keycode, down);
            }
        }
        let held = self.buttons_held.get();
        self.buttons_held.set(if down { held + 1 } else { held.saturating_sub(1) });
        self.screen.send_button(name, down);
    }

    /// A key of a host window. A lone Super tap stays the desktop's: see [`SuperTap`].
    pub fn send_key(&self, keycode: u32, down: bool) {
        if !self.input_allowed.get() && down {
            return;
        }
        let keys = self.super_tap.borrow_mut().key(keycode, down);
        for (keycode, down) in keys {
            self.screen.send_key(keycode, down);
        }
    }

    /// The pointer, buttons and keys of the window that shows the secure desktop: the only window the
    /// guest takes input from while its input desktop is not the normal one.
    pub fn secure_pointer(&self, point: Point) {
        self.screen.send_pointer(point, self.screen_size());
    }

    pub fn secure_button(&self, name: &'static str, down: bool) {
        self.screen.send_button(name, down);
    }

    pub fn secure_key(&self, keycode: u32, down: bool) {
        self.screen.send_key(keycode, down);
    }

    pub fn scroll_controller(&self) -> gtk::EventControllerScroll {
        self.screen.scroll_controller(gtk::PropagationPhase::Bubble)
    }

    /// Every view puts the new frame on its own surface, one after the other with nothing between,
    /// so the windows of one program change together. None holds an old one back from the producer.
    fn on_frame(&self, frame: HeldFrame, sdr_white_nits: Option<u32>) {
        let screen = self.screen_size();
        let size = frame.size();
        let agree = screen.w <= 0 || size == (screen.w, screen.h);
        if agree {
            self.mismatch_said.set(false);
        } else if !self.mismatch_said.replace(true) {
            self.note(&format!(
                "the frames are {}x{} and the helper says the screen is {}x{}",
                size.0, size.1, screen.w, screen.h
            ));
        }
        if screen.w > 0 {
            let mut between = self.between_modes.get();
            between.layout_is(self.link.borrow().as_ref().and_then(|link| link.client.model().seq()));
            let held = between.holds(Size { w: size.0, h: size.1 }, screen, Instant::now());
            self.between_modes.set(between);
            if held {
                self.left_out.replace(Some((frame, sdr_white_nits, Instant::now())));
                return;
            }
        }
        self.left_out.replace(None);
        let cursor = self.screen.guest_pointer_cursor();
        let views: Vec<Rc<View>> = self.views.borrow().values().cloned().collect();
        for view in &views {
            view.show(self, &frame, sdr_white_nits);
            view.set_cursor(cursor.as_ref());
        }
        if let Some(secure) = self.secure.borrow().as_ref() {
            secure.show(self, &frame, sdr_white_nits);
            secure.set_cursor(cursor.as_ref());
        }
        self.newest.replace(Some((frame, sdr_white_nits)));
        let waiting: Vec<Box<dyn FnOnce()>> = self.for_a_frame.borrow_mut().drain(..).collect();
        waiting.into_iter().for_each(|run| run());
    }

    /// Offers the frame that was left out between two modes again, once it has been the newest for
    /// `LEFT_OUT_STILL`. Not sooner: shown the moment the hold ended it was one of the black ones,
    /// a quarter second before the frame that followed (seen once, 1920x1080 at 1.25).
    fn show_left_out(&self) {
        let still =
            self.left_out.borrow().as_ref().is_some_and(|(_, _, since)| since.elapsed() >= LEFT_OUT_STILL);
        if !still {
            return;
        }
        if let Some((frame, sdr_white_nits, _)) = self.left_out.take() {
            self.on_frame(frame, sdr_white_nits);
        }
    }

    /// Whether the frame the views have is of the layout before this one (`BetweenModes::leaves_out`).
    pub fn leaves_frames_out(&self) -> bool {
        self.between_modes.get().leaves_out(Instant::now())
    }

    /// Whether the newest frame is of the screen the cells are laid out on, so a window that opens
    /// now has its picture. Not while the guest is between two modes, nor before the first frame.
    pub fn has_frame(&self) -> bool {
        let screen = self.screen_size();
        self.between_modes.get().is_still()
            && self.newest.borrow().as_ref().is_some_and(|(frame, _)| frame.size() == (screen.w, screen.h))
    }

    /// Runs this once a frame has been shown that is of the screen the cells are laid out on.
    pub fn once_a_frame(&self, run: Box<dyn FnOnce()>) {
        self.for_a_frame.borrow_mut().push(run);
    }

    /// Each view takes in what the compositor gave back, and one that is behind shows the newest frame.
    fn tick(&self) {
        let views: Vec<Rc<View>> = self.views.borrow().values().cloned().collect();
        let newest = self.newest.borrow();
        let (frame, sdr_white_nits) = match newest.as_ref() {
            Some((frame, nits)) => (Some(frame), *nits),
            None => (None, None),
        };
        for view in views {
            view.tick(self, frame, sdr_white_nits);
        }
        let secure = self.secure.borrow().clone();
        if let Some(secure) = secure {
            secure.tick(self, frame, sdr_white_nits);
        }
    }

    /// One look at what the helper has said.
    fn look(self: &Rc<Self>) {
        let updates = match self.link.borrow_mut().as_mut() {
            Some(link) => link.client.poll(),
            None => return,
        };
        // The helper's word of another screen starts the time between two modes (`screen_changed`).
        let screen = self.screen_size();
        let was = self.screen_was.replace(screen);
        if was.w > 0 && was != screen {
            let mut between = self.between_modes.get();
            between.screen_changed(Instant::now());
            self.between_modes.set(between);
        }
        self.follow_guest();
        self.follow_scale();
        self.follow_screen();
        let views: Vec<Rc<View>> = self.views.borrow().values().cloned().collect();
        for view in views {
            view.keep_size(self);
        }
        for update in updates {
            if let Update::Status(status) = &update {
                self.screen_said.replace(None);
                self.can_said.set(false);
                if matches!(status, Status::Up) {
                    self.scale_follow.borrow_mut().link_up();
                }
            }
            match update {
                Update::Status(status) => self.note(&format!("the link is {status:?}")),
                Update::Note(text) => self.note(&text),
                Update::Answered { n, result } => match result {
                    Err(failure) => self.note(&format!("request {n} failed: {failure:?}")),
                    // What the helper would not do, as a window that keeps its size, is in the log for a report.
                    Ok(answer) if !answer.ok => {
                        self.note(&format!("request {n} was refused: {}", answer.error));
                        // Whatever was refused: if it was a scale, no layout comes for it.
                        let mut between = self.between_modes.get();
                        between.scale_refused();
                        self.between_modes.set(between);
                    }
                    Ok(_) => {}
                },
                Update::Changes(changes) => {
                    let found = {
                        let link = self.link.borrow();
                        let Some(link) = link.as_ref() else { return };
                        steps(&changes, link.client.model(), &mut self.hosted.borrow_mut())
                    };
                    for step in found {
                        self.apply(step);
                    }
                }
            }
        }
    }

    /// Keeps a window's host window over that of the window that owns it in the guest, if any.
    fn keep_over_owner(&self, view: &View, cell: &Cell) {
        let owner =
            owner_window(cell, &self.hosted.borrow()).and_then(|id| self.views.borrow().get(id).cloned());
        view.keep_over(owner.as_deref());
    }

    /// A window's host window came: it is kept over its owner's, and the windows it owns over it.
    fn keep_owned_over(&self, id: &str) {
        let cells: Vec<Cell> = {
            let link = self.link.borrow();
            let Some(model) = link.as_ref().map(|link| link.client.model()) else { return };
            let mut ids = owned_windows(id, model, &self.hosted.borrow());
            ids.push(id.to_string());
            ids.iter().filter_map(|id| model.get(id).cloned()).collect()
        };
        for cell in cells {
            let Some(view) = self.views.borrow().get(&cell.id).cloned() else { continue };
            self.keep_over_owner(&view, &cell);
        }
    }

    /// The view of a cell, while it has one.
    pub fn view(&self, id: &str) -> Option<Rc<View>> {
        self.views.borrow().get(id).cloned()
    }

    fn cell_now(&self, id: &str) -> Option<Cell> {
        self.link.borrow().as_ref()?.client.model().get(id).cloned()
    }

    fn apply(self: &Rc<Self>, step: Step) {
        match step {
            Step::Restart => {
                self.note("the helper started again, so every window goes");
                self.close_all();
                // What desktop it is on is said again after its hello.
                self.show_desktop(Desktop::Normal);
            }
            Step::Open(id) => {
                let Some(cell) = self.cell_now(&id) else { return };
                let parent = if cell.popup { self.views.borrow().get(&cell.parent).cloned() } else { None };
                if cell.popup && parent.is_none() {
                    return;
                }
                let owner = owner_window(&cell, &self.hosted.borrow())
                    .and_then(|id| self.views.borrow().get(id).cloned());
                let view = View::open(self, &cell, parent.as_ref(), owner.as_deref());
                self.note(&format!(
                    "opened {} {} at {:?} titled {:?}",
                    if cell.popup { "popup" } else { "window" },
                    id,
                    cell.cell,
                    cell.title
                ));
                view.take_pointer(self.secure.borrow().is_none());
                self.views.borrow_mut().insert(id.clone(), view);
                if !cell.popup {
                    self.keep_owned_over(&id);
                }
            }
            Step::Close(id) => self.close(&id),
            Step::Update { id, what } => {
                let (Some(view), Some(cell)) = (self.views.borrow().get(&id).cloned(), self.cell_now(&id))
                else {
                    return;
                };
                let parent = self.views.borrow().get(&cell.parent).cloned().filter(|_| cell.popup);
                view.update(self, &cell, what, parent.as_ref());
                if what.popup_link {
                    self.keep_over_owner(&view, &cell);
                }
            }
            Step::Screen(size) => {
                self.note(&format!("the guest's screen is {}x{}", size.w, size.h));
                let views: Vec<Rc<View>> = self.views.borrow().values().cloned().collect();
                for view in views {
                    view.recrop(size);
                }
                if let Some(secure) = self.secure.borrow().as_ref() {
                    secure.recrop(size);
                }
            }
            Step::Desktop(desktop) => self.show_desktop(desktop),
        }
    }

    /// The guest's input desktop is `desktop`. Not the normal one: one window shows the whole frame and
    /// has the input, and the app windows stay as they are and take none. The normal one again: that
    /// window goes and the app window that had the focus has it again.
    fn show_desktop(self: &Rc<Self>, desktop: Desktop) {
        self.input_allowed.set(desktop == Desktop::Normal);
        self.screen.release_everything();
        let views: Vec<Rc<View>> = self.views.borrow().values().cloned().collect();
        for view in &views {
            view.take_pointer(desktop == Desktop::Normal);
        }
        let old = self.secure.borrow_mut().take();
        let came_from = old
            .as_ref()
            .map(|old| old.came_from.clone())
            .unwrap_or_else(|| views.iter().find(|view| view.is_active()).map(|view| view.id.clone()));
        if let Some(old) = &old {
            old.close();
        }
        if desktop == Desktop::Normal {
            if old.is_some() {
                self.note("the guest's input desktop is normal again");
            }
            if old.is_some()
                && let Some(view) = came_from.and_then(|id| self.views.borrow().get(&id).cloned())
            {
                view.bring_forward();
            }
            return;
        }
        self.note(&format!(
            "the guest's input desktop is {desktop:?}: one window shows the whole screen, the app windows take no input"
        ));
        let window = SecureWindow::open(self, desktop, came_from);
        *self.secure.borrow_mut() = Some(window);
    }

    /// The view and the popups that hang on it, popups first.
    fn close(&self, id: &str) {
        let Some(view) = self.views.borrow().get(id).cloned() else { return };
        let children: Vec<String> = view.children.borrow().clone();
        for child in children {
            self.close(&child);
        }
        self.views.borrow_mut().remove(id);
        self.lost_focus_of_closing(id);
        view.destroy();
        self.note(&format!("closed {id}"));
    }

    fn lost_focus_of_closing(&self, id: &str) {
        // What the closing window held down in the guest is let go of with it.
        if self.focus_sent.borrow().as_deref() == Some(id) {
            *self.focus_sent.borrow_mut() = None;
        }
        self.super_tap.borrow_mut().forget();
        self.screen.release_everything();
    }

    fn close_all(&self) {
        let roots: Vec<String> = self
            .views
            .borrow()
            .values()
            .filter(|view| !view.is_popup())
            .map(|view| view.id.clone())
            .collect();
        for id in roots {
            self.close(&id);
        }
        self.views.borrow_mut().clear();
        self.hosted.borrow_mut().clear();
    }

    /// Ends the process's work: whatever is held in the guest is let go, the windows go, and so does
    /// the application, which had been held so that it lives with no window.
    pub fn end(&self) {
        if self.ended.replace(true) {
            return;
        }
        self.screen.release_everything();
        if let Some(secure) = self.secure.borrow_mut().take() {
            secure.close();
        }
        self.close_all();
        // The entries that named its windows in the task bar are not needed once they are gone.
        if let Ok(machine) = guesthouse_app_core::machine::load(&self.context, &self.machine) {
            guesthouse_app_core::app_windows::launcher::remove_hidden(&self.context, &machine);
        }
        self.newest.borrow_mut().take();
        self.left_out.borrow_mut().take();
        self.screen.end_headless();
        self.link.borrow_mut().take();
        self.hold.borrow_mut().take();
        self.application.quit();
    }
}

/// Where a size the guest needs goes.
pub enum Sizer {
    /// The route the whole-desktop viewer sizes the guest by.
    Guest(GuestSizer),
    /// A machine with no display driver keeps its screen.
    Not,
}

impl Sizer {
    fn ask(&self, context: &Context, size: Size) {
        let wanted = (size.w.max(0) as u32, size.h.max(0) as u32);
        match self {
            Self::Guest(sizer) => {
                let (w, h) = sizer.ask(wanted);
                let _ =
                    write_log(context, &format!("app windows: the guest's screen is asked to be {w}x{h}"));
            }
            Self::Not => {}
        }
    }
}

/// The scale of the largest monitor, for when no window is on a surface yet.
fn largest_monitor_scale() -> Option<f64> {
    let monitors = gdk::Display::default()?.monitors();
    (0..monitors.n_items())
        .filter_map(|index| monitors.item(index).and_then(|item| item.downcast::<gdk::Monitor>().ok()))
        .max_by_key(|monitor| {
            let geometry = monitor.geometry();
            (f64::from(geometry.width()) * f64::from(geometry.height()) * monitor.scale() * monitor.scale())
                as i64
        })
        .map(|monitor| monitor.scale())
}

/// The largest the screen may be (what the driver takes) and the smallest (the monitor of the window
/// that has the focus, or the largest, in its own pixels), so Windows offers the steps it would offer
/// on that monitor. The helper packs every window beside the others at its own size, and asks for no
/// more screen than they need, so the screen outgrows the monitors only to hold more windows than fit
/// on them: two of a monitor's size need two monitors' worth, on a PC with one.
fn screen_floor(focused: Option<&View>) -> Option<Size> {
    let display = gdk::Display::default()?;
    let monitors = display.monitors();
    let mut all = Vec::new();
    for index in 0..monitors.n_items() {
        let Some(monitor) = monitors.item(index).and_then(|item| item.downcast::<gdk::Monitor>().ok()) else {
            continue;
        };
        all.push(monitor);
    }
    let device = |monitor: &gdk::Monitor| {
        let geometry = monitor.geometry();
        let scale = monitor.scale();
        Size { w: device_pixels(geometry.width(), scale), h: device_pixels(geometry.height(), scale) }
    };
    let largest = all.iter().map(device).max_by_key(|size| i64::from(size.w) * i64::from(size.h))?;
    Some(focused.and_then(|view| view.monitor()).map_or(largest, |monitor| device(&monitor)))
}
