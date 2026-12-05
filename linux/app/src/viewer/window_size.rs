//! Has the guest's screen take the size of the viewer's window while a screen is open.
//!
//! The picture's place in the window is looked at a few times a second, and a size goes to the guest
//! once it has stopped changing: every new size makes Windows lay out all its windows again, and the
//! display driver takes its monitor away for a moment to offer one it hasn't had. A thread asks the
//! guest, as that takes about a second.
//!
//! A start, a restart in the guest and a change to the display's settings end with the guest at the
//! size in the machine's settings. Nothing is sent while such a task runs, and the window's size is
//! sent again once it's over.
//!
//! While an app in the guest is fullscreen, the guest's helper leaves the screen alone and the size
//! waits: a game whose resolution changes under it can close.

use super::screen::Screen;
use gtk::glib;
use guesthouse_app_core::agent::{Sized, size_guest_screen, start_guest_window_size, stop_guest_window_size};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::display::machine_modes;
use guesthouse_app_core::driver_modes::DriverModes;
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::tasks::Status;
use guesthouse_daemon::slot::Slot;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

const BETWEEN_LOOKS: Duration = Duration::from_millis(250);
/// How many looks in a row find the same size before it's sent: half a second of a still window.
const STILL_LOOKS: u32 = 2;
const BETWEEN_STARTS: Duration = Duration::from_secs(5);
/// How often a size a fullscreen app holds back is asked for again. The helper only looks, and
/// doesn't touch the screen while the app is there.
const BETWEEN_HELD_ASKS: Duration = Duration::from_secs(3);
/// Windows' desktop is hard to use below this, and its own settings offer nothing smaller.
const SMALLEST: Size = (800, 600);
const LARGEST: Size = (7680, 4320);

pub type Size = (u32, u32);

/// The widths the guest's screen takes for app windows are whole multiples of this. The display
/// driver takes its monitor away for a size it does not list, for more than a second each time a
/// program opened or closed (measured); a size it lists is a third of that and no monitor goes. So
/// the sizes app windows ask for are few, and all of one height are listed with the first.
pub const SCREEN_STEP: u32 = 320;

/// The width app windows ask for when their windows need this one. Up to the monitor's own (`floor`)
/// it is the width needed, so that one window has the screen it would have on that monitor; past it,
/// the next step up, at most `most`.
pub fn stepped_width(width: u32, floor: u32, most: u32) -> u32 {
    match width <= floor {
        true => width,
        false => (width.div_ceil(SCREEN_STEP) * SCREEN_STEP).min(most.max(floor)),
    }
}

/// A monitor's width or height in its own pixels, from the desktop's size for it and its scale, to
/// the nearest even number. The desktop's size is a rounded one, so times the scale it is a pixel off
/// at some scales (worked out, not seen: 3440 wide at 1.75 is 1966, and that is 3440.5). The helper's
/// need is always even, so over an odd floor by one, and the screen was then a step wider for good.
pub fn device_pixels(logical: i32, scale: f64) -> i32 {
    ((f64::from(logical) * scale / 2.0).round() * 2.0) as i32
}

/// The largest screen the display driver can set at this refresh rate, for a monitor of this width
/// and windows that need this height. The driver keeps a mode's pixel clock in 32 bits: its pixels,
/// with 4 more each way, times the rate (`dispinfo` in the driver, read). A mode past that it does
/// not offer at that rate, and Windows refuses the size: at 240 Hz 7360x2976 and 7680x2976 were
/// "refused -2" and 5440x2976 was set (seen), and the windows that needed them were asked for again
/// every 15 s. The height is the most at the monitor's own width; the width is the most at the
/// height needed, in whole steps and never under the monitor's own.
pub fn largest_at(refresh_hz: u32, floor_width: u32, need_height: u32) -> Size {
    let pixels = u64::from(u32::MAX) / u64::from(refresh_hz.max(1));
    let side = |other: u32| (pixels / (u64::from(other) + 4)).saturating_sub(4);
    let height = (side(floor_width).min(u64::from(LARGEST.1)) as u32) & !1;
    let width = side(need_height.clamp(1, height.max(1))).min(u64::from(LARGEST.0)) as u32;
    ((width / SCREEN_STEP * SCREEN_STEP).max(floor_width), height)
}

/// Every stepped size of this height.
fn steps_of(height: u32) -> impl Iterator<Item = Size> {
    (SMALLEST.0.div_ceil(SCREEN_STEP)..=LARGEST.0 / SCREEN_STEP).map(move |step| (step * SCREEN_STEP, height))
}

/// How many modes the guest's script adds to the list it is given: the size asked for and the one before.
const SCRIPTS_OWN_MODES: usize = 2;
/// The heights whose steps are listed, and the sizes that are no step. A height changes when a window
/// taller than the monitor comes and goes, and the monitor's own size is no step: both are few, and
/// with these the driver's list has room for all.
const LADDER_HEIGHTS: usize = 2;
const LADDER_OWN: usize = 6;

/// The sizes app windows asked for of late, which the driver is to list besides its own, so that it
/// has the size the screen is at when a new list is sent and the ones the screen goes back to.
#[derive(Debug, Default)]
struct Ladder {
    heights: Vec<u32>,
    own: Vec<Size>,
}

impl Ladder {
    fn note(&mut self, (width, height): Size) {
        self.heights.retain(|known| *known != height);
        self.heights.insert(0, height);
        self.heights.truncate(LADDER_HEIGHTS);
        if width % SCREEN_STEP != 0 {
            self.own.retain(|known| *known != (width, height));
            self.own.insert(0, (width, height));
            self.own.truncate(LADDER_OWN);
        }
    }

    /// The newest first, as the list may end before the last of them.
    fn sizes(&self) -> impl Iterator<Item = Size> + '_ {
        self.own.iter().copied().chain(self.heights.iter().flat_map(|height| steps_of(*height)))
    }
}

/// The size the guest is asked for: within what Windows takes, and even both ways, as video
/// formats that halve the colour planes need.
fn fit((width, height): Size) -> Size {
    let even = |length: u32, least: u32, most: u32| length.clamp(least, most) & !1;
    (even(width, SMALLEST.0, LARGEST.0), even(height, SMALLEST.1, LARGEST.1))
}

/// What the looks have seen so far.
#[derive(Default)]
struct Watch {
    seen: Option<Size>,
    still: u32,
    sent: Option<Size>,
    /// A task is setting the guest's screen.
    held: bool,
}

impl Watch {
    /// Holds the sizes back while a task sets the guest's screen. Once it's done, the window's size is
    /// sent again when the window is still, as the task will have put the guest back at its own.
    fn hold(&mut self, held: bool) {
        if self.held && !held {
            self.sent = None;
            self.still = 0;
        }
        self.held = held;
    }

    /// The size to send now, given what this look found: the picture's size, and the size of the
    /// guest's frames. A size is sent once, so a guest that then picks its own, as a game does, keeps it.
    fn look(&mut self, picture: Option<Size>, frame: Option<Size>) -> Option<Size> {
        let size = picture.map(fit);
        if size != self.seen {
            self.seen = size;
            self.still = 0;
            return None;
        }
        self.still = self.still.saturating_add(1);
        if self.held {
            return None;
        }
        let size = size.filter(|size| self.still == STILL_LOOKS && self.sent != Some(*size))?;
        self.sent = Some(size);
        (frame != Some(size)).then_some(size)
    }
}

/// A guest that restarted has lost its helper, so one that doesn't answer is started again. A size
/// a fullscreen app held back is asked for again until the app lets go, or a newer size comes.
fn run(
    context: &Context,
    machine: &Machine,
    slot: Option<Slot>,
    modes: &DriverModes,
    stepped: bool,
    wake: &Receiver<Size>,
) {
    let mut ladder = Ladder::default();
    let mut started = false;
    let mut wanted: Option<Size> = None;
    // What the log last said, so a size that waits, or a helper that stays away, is one line.
    let mut said: Option<Said> = None;
    while let Some(size) = wanted.or_else(|| wake.recv().ok()) {
        // Only the newest matters.
        let (width, height) = wake.try_iter().last().unwrap_or(size);
        if !started {
            started = start_guest_window_size(context, machine, slot).unwrap_or(false);
        }
        let mode = (width, height, machine.refresh_hz);
        ladder.note((width, height));
        let listed = match stepped {
            true => &modes.with_sizes(ladder.sizes(), machine.refresh_hz, SCRIPTS_OWN_MODES),
            false => modes,
        };
        let outcome = match started {
            true => size_guest_screen(context, machine, mode, listed, slot).unwrap_or(Sized::NoHelper),
            false => Sized::NoHelper,
        };
        wanted = None;
        let say = |what: Said, said: &mut Option<Said>, text: String| {
            if *said != Some(what) {
                let _ = write_log(context, &text);
            }
            *said = Some(what);
        };
        let wait = match outcome {
            // Every time, as the same size set again is what a size sent twice looks like.
            Sized::Set => {
                let _ = write_log(context, &format!("window size: {width}x{height} set"));
                said = Some(Said::Set);
                continue;
            }
            // Windows on its basic display, or a size it won't take. The next size may do better.
            Sized::Not(why) => {
                say(
                    Said::Not((width, height)),
                    &mut said,
                    format!("window size: {width}x{height} not set: {why}"),
                );
                continue;
            }
            Sized::Held => {
                let text = format!("window size: {width}x{height} waits, as an app in Windows is fullscreen");
                say(Said::Held((width, height)), &mut said, text);
                BETWEEN_HELD_ASKS
            }
            Sized::NoHelper => {
                let text =
                    "window size: the helper in Windows didn't answer, so it's started again".to_owned();
                say(Said::NoHelper, &mut said, text);
                started = false;
                BETWEEN_STARTS
            }
        };
        match wake.recv_timeout(wait) {
            Ok(newer) => wanted = Some(newer),
            Err(RecvTimeoutError::Timeout) => wanted = Some((width, height)),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if started {
        stop_guest_window_size(context, machine, slot);
    }
}

/// The kinds of line the log has had, each for its size.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Said {
    Set,
    Not(Size),
    Held(Size),
    NoHelper,
}

/// The same route for a size that does not come from a window: app windows ask for the screen their
/// windows need. Each size sent is set once the thread gets to it; only the newest counts.
pub struct GuestSizer {
    sizes: Sender<Size>,
}

impl GuestSizer {
    /// `None` in a build with no display driver, which has no modes to add a size to.
    pub fn start(context: Arc<Context>, machine: Machine, slot: Option<Slot>) -> Option<Self> {
        let modes = machine_modes(&context, &machine)?;
        let (sizes, wake) = channel();
        thread::spawn(move || run(&context, &machine, slot, &modes, true, &wake));
        Some(Self { sizes })
    }

    /// Asks for this size, made even and kept within what Windows takes. Says what was asked.
    pub fn ask(&self, size: Size) -> Size {
        let size = fit(size);
        let _ = self.sizes.send(size);
        size
    }
}

pub struct WindowSize {
    looks: Option<glib::SourceId>,
    /// Whether a task is setting the guest's screen, which the app's look at its tasks says.
    held: Rc<Cell<bool>>,
    /// Dropping this ends the thread, which is why it's kept.
    _sizes: Sender<Size>,
}

impl WindowSize {
    /// `None` in a build with no display driver, which has no modes to add a size to.
    pub fn new(screen: Screen, context: Arc<Context>, machine: Machine, slot: Option<Slot>) -> Option<Self> {
        let modes = machine_modes(&context, &machine)?;
        let (sizes, wake) = channel();
        thread::spawn(move || run(&context, &machine, slot, &modes, false, &wake));
        let for_guest = sizes.clone();
        let mut watch = Watch::default();
        // Held until the app has looked at the machine's tasks, as a start may be setting the screen.
        let held = Rc::new(Cell::new(true));
        let holding = held.clone();
        let looks = glib::timeout_add_local(BETWEEN_LOOKS, move || {
            watch.hold(holding.get());
            let picture = screen.has_frames().then(|| screen.picture_pixels()).flatten();
            let frame =
                screen.frame_size().map(|(width, height)| (width.unsigned_abs(), height.unsigned_abs()));
            if let Some(size) = watch.look(picture, frame) {
                let _ = for_guest.send(size);
            }
            glib::ControlFlow::Continue
        });
        Some(Self { looks: Some(looks), held, _sizes: sizes })
    }

    /// What the app found its tasks doing.
    pub fn follow_tasks(&self, status: &Status) {
        self.held.set(status.sets_screen);
    }
}

impl Drop for WindowSize {
    fn drop(&mut self) {
        if let Some(looks) = self.looks.take() {
            looks.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_is_made_even_and_kept_within_what_windows_takes() {
        assert_eq!(fit((1283, 733)), (1282, 732));
        assert_eq!(fit((300, 200)), SMALLEST);
        assert_eq!(fit((9000, 5001)), (7680, 4320));
    }

    #[test]
    fn a_screen_for_app_windows_is_the_monitors_or_a_step_past_it() {
        assert_eq!(stepped_width(1920, 1920, 7680), 1920, "the monitor's own");
        assert_eq!(stepped_width(3440, 3440, 7680), 3440, "also when that is no step");
        assert_eq!(stepped_width(1936, 1920, 7680), 2240);
        assert_eq!(stepped_width(2240, 1920, 7680), 2240);
        assert_eq!(stepped_width(2242, 1920, 7680), 2560);
        assert_eq!(stepped_width(7600, 1920, 7680), 7680);
        assert_eq!(stepped_width(7000, 3440, 6880), 6880, "never past the largest");
    }

    #[test]
    fn the_largest_screen_is_what_the_driver_can_set_at_the_refresh_rate() {
        assert_eq!(largest_at(60, 1920, 1140), (7680, 4320), "at 60 Hz all of it");
        assert_eq!(largest_at(240, 3840, 2220), (7680, 4320), "a 4K monitor at 240 Hz, two side by side");
        assert_eq!(largest_at(240, 5120, 2976), (5760, 3488), "5K at 240 Hz: 7360x2976 was refused");
        assert_eq!(largest_at(240, 7680, 4320), (7680, 2324), "never under the monitor's own width");
        assert_eq!(largest_at(0, 1920, 1140), (7680, 4320));
        // What is said can be set: the pixel clock of the largest stays in 32 bits.
        for (rate, floor, need) in
            [(240u64, 5120u32, 2976u32), (240, 3840, 2330), (165, 5120, 3000), (144, 3840, 4320)]
        {
            let (width, height) = largest_at(rate as u32, floor, need);
            let clock = |w: u32, h: u32| (u64::from(w) + 4) * (u64::from(h) + 4) * rate;
            assert!(clock(width, need.min(height)) <= u64::from(u32::MAX), "{width}x{need} at {rate}");
            assert!(clock(floor, height) <= u64::from(u32::MAX), "{floor}x{height} at {rate}");
        }
    }

    #[test]
    fn a_monitors_own_size_is_even_whatever_the_desktop_rounded() {
        assert_eq!(device_pixels(1920, 1.0), 1920);
        assert_eq!(device_pixels(1966, 1.75), 3440, "3440.5 by the desktop's 1966");
        assert_eq!(device_pixels(1662, 1.3), 2160, "2160.6");
        assert_eq!(device_pixels(1463, 1.75), 2560);
        assert_eq!(device_pixels(1921, 1.0), 1922, "an odd monitor: up, as the helper's need is");
        assert_eq!(stepped_width(3442, 3441, 7680), 3520, "what an odd floor cost");
        assert_eq!(stepped_width(3440, device_pixels(1966, 1.75) as u32, 7680), 3440);
    }

    #[test]
    fn the_driver_is_to_list_the_steps_and_the_sizes_asked_for() {
        let mut ladder = Ladder::default();
        ladder.note((3440, 1440));
        let sizes: Vec<Size> = ladder.sizes().collect();
        assert_eq!(sizes[0], (3440, 1440), "the monitor's own, which is no step");
        assert!(
            sizes.contains(&(960, 1440)) && sizes.contains(&(3520, 1440)) && sizes.contains(&(7680, 1440))
        );
        assert_eq!(sizes.len(), 1 + 22);
        ladder.note((3520, 1440));
        assert_eq!(ladder.sizes().count(), 1 + 22, "a step is in the list already");
        ladder.note((3840, 1500));
        ladder.note((3840, 1560));
        let sizes: Vec<Size> = ladder.sizes().collect();
        assert_eq!(sizes[1], (960, 1560), "the newest height first");
        assert!(!sizes.iter().any(|size| size.1 == 1440 && size.0 != 3440), "two heights at the most");
        let shipped = DriverModes::read(
            "<resolution><width>1920</width><height>1080</height></resolution><g_refresh_rate>60</g_refresh_rate>",
        );
        let listed = shipped.with_sizes(ladder.sizes(), 60, SCRIPTS_OWN_MODES);
        assert_eq!(listed.len(), 1 + 1 + 44, "all of them fit beside a driver's own");
    }

    #[test]
    fn a_size_is_sent_once_the_window_is_still() {
        let mut watch = Watch::default();
        let frame = Some((1920, 1080));
        assert_eq!(watch.look(Some((1500, 844)), frame), None, "just seen");
        assert_eq!(watch.look(Some((1600, 900)), frame), None, "still changing");
        assert_eq!(watch.look(Some((1600, 900)), frame), None, "one look isn't still");
        assert_eq!(watch.look(Some((1600, 900)), frame), Some((1600, 900)));
        assert_eq!(watch.look(Some((1600, 900)), frame), None, "sent once");
        assert_eq!(watch.look(Some((1600, 900)), Some((1024, 768))), None, "a guest's own size is left");
    }

    #[test]
    fn a_size_the_guest_already_has_isn_t_sent() {
        let mut watch = Watch::default();
        for _ in 0..4 {
            assert_eq!(watch.look(Some((1920, 1080)), Some((1920, 1080))), None);
        }
        assert_eq!(watch.look(None, None), None, "no picture yet");
    }

    /// Looks at a still window until one sends, or gives up.
    fn send(watch: &mut Watch, picture: Size, frame: Size) -> Option<Size> {
        (0..=STILL_LOOKS).find_map(|_| watch.look(Some(picture), Some(frame)))
    }

    #[test]
    fn nothing_is_sent_while_a_task_sets_the_screen() {
        let mut watch = Watch::default();
        watch.hold(true);
        assert_eq!(send(&mut watch, (3518, 1794), (2560, 1440)), None);
        watch.hold(false);
        assert_eq!(send(&mut watch, (3518, 1794), (2560, 1440)), Some((3518, 1794)), "sent once it's over");
        assert_eq!(send(&mut watch, (3518, 1794), (2560, 1440)), None, "and only once");
    }

    #[test]
    fn the_window_s_size_goes_again_after_a_task_has_set_the_screen() {
        let mut watch = Watch::default();
        assert_eq!(send(&mut watch, (3518, 1794), (2560, 1440)), Some((3518, 1794)));
        watch.hold(true);
        assert_eq!(send(&mut watch, (3518, 1794), (2560, 1440)), None, "the task puts its size back");
        watch.hold(false);
        assert_eq!(send(&mut watch, (3518, 1794), (2560, 1440)), Some((3518, 1794)));
    }

    #[test]
    fn a_task_that_left_the_window_s_size_has_nothing_sent_after_it() {
        let mut watch = Watch::default();
        watch.hold(true);
        watch.hold(false);
        assert_eq!(send(&mut watch, (3518, 1794), (3518, 1794)), None);
    }

    #[test]
    fn a_guest_s_own_size_is_left_by_a_task_that_doesn_t_set_the_screen() {
        let mut watch = Watch::default();
        assert_eq!(send(&mut watch, (3518, 1794), (2560, 1440)), Some((3518, 1794)));
        // A game picks its own, and a task that doesn't touch the screen runs and ends.
        watch.hold(false);
        assert_eq!(send(&mut watch, (3518, 1794), (1920, 1080)), None);
        watch.hold(true);
        watch.hold(false);
        assert_eq!(send(&mut watch, (3518, 1794), (3518, 1794)), None);
        assert_eq!(send(&mut watch, (3518, 1794), (1920, 1080)), None, "a game's size after that is left");
    }
}
