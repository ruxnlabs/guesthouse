//! The keyboard and mouse, from the screen to the guest.

use super::screen::Screen;
use adw::prelude::*;
use gtk::{gdk, glib};
use guesthouse_app_core::input::TABLET_RANGE;

/// GDK adds the X11 offset to the Linux key code.
const X11_KEY_OFFSET: u32 = 8;

/// GDK's numbers for the two thumb buttons, back and forward.
const BUTTON_BACK: u32 = 8;
const BUTTON_FORWARD: u32 = 9;

/// QEMU's name for a button, by GDK's number for it.
pub(super) fn button_name(number: u32) -> Option<&'static str> {
    match number {
        1 => Some("left"),
        2 => Some("middle"),
        3 => Some("right"),
        BUTTON_BACK => Some("side"),
        BUTTON_FORWARD => Some("extra"),
        _ => None,
    }
}

impl Screen {
    pub(super) fn add_input(&self) {
        let picture = &self.0.picture;
        let motion = gtk::EventControllerMotion::new();
        let this = self.clone();
        motion.connect_motion(move |_, x, y| this.on_motion(x, y));
        picture.add_controller(motion);
        let click = gtk::GestureClick::builder().button(0).build();
        let this = self.clone();
        click.connect_pressed(move |gesture, _, x, y| this.on_button(gesture, x, y, true));
        let this = self.clone();
        click.connect_released(move |gesture, _, x, y| this.on_button(gesture, x, y, false));
        picture.add_controller(click);
        picture.add_controller(self.scroll_controller(gtk::PropagationPhase::Bubble));
        let keys = gtk::EventControllerKey::new();
        let this = self.clone();
        keys.connect_key_pressed(move |_, _, code, _| {
            this.on_key(code, true);
            glib::Propagation::Stop
        });
        let this = self.clone();
        keys.connect_key_released(move |_, _, code, _| this.on_key(code, false));
        picture.add_controller(keys);
        let focus = gtk::EventControllerFocus::new();
        let this = self.clone();
        focus.connect_enter(move |_| this.on_focus(true));
        let this = self.clone();
        focus.connect_leave(move |_| this.on_focus(false));
        picture.add_controller(focus);
    }

    pub(super) fn scroll_controller(&self, phase: gtk::PropagationPhase) -> gtk::EventControllerScroll {
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        scroll.set_propagation_phase(phase);
        let this = self.clone();
        scroll.connect_scroll(move |scroll, _, dy| {
            let mut rest = this.0.wheel_rest.get();
            let steps = wheel_steps(&mut rest, wheel_turn(dy, scroll.unit() == gdk::ScrollUnit::Surface));
            this.0.wheel_rest.set(rest);
            if let Some(input) = this.0.forwarded.borrow_mut().as_mut() {
                if steps != 0 {
                    input.scroll(steps);
                }
                return glib::Propagation::Stop;
            }
            if let Some(guest) = this.0.guest.borrow_mut().as_mut() {
                let name = if steps > 0 { "wheel-down" } else { "wheel-up" };
                for _ in 0..steps.unsigned_abs() {
                    guest.button(name, true);
                    guest.button(name, false);
                }
            }
            glib::Propagation::Stop
        });
        scroll
    }

    pub(super) fn on_motion(&self, x: f64, y: f64) {
        if self.captured() {
            return;
        }
        if self.0.pointer_held.get() {
            self.0.pointer_missed.set(Some((x, y)));
            return;
        }
        if let Some(input) = self.0.forwarded.borrow_mut().as_mut() {
            input.move_to(self.in_frame(x, self.frame_width()), self.in_frame(y, self.frame_height()));
            return;
        }
        let picture = &self.0.picture;
        let scaled = |value: f64, size: i32| (value * TABLET_RANGE as f64 / f64::from(size.max(1))) as i64;
        let position = (scaled(x, picture.width()), scaled(y, picture.height()));
        // GTK repeats the last position every time it redraws.
        if self.0.pointer.get() != Some(position)
            && let Some(guest) = self.0.guest.borrow_mut().as_mut()
        {
            self.0.pointer.set(Some(position));
            guest.move_to(position.0, position.1);
        }
    }

    fn frame_width(&self) -> (i32, i32) {
        let size = self.frame_size().map_or(0, |(width, _)| width);
        (size, self.0.picture.width())
    }

    fn frame_height(&self) -> (i32, i32) {
        let size = self.frame_size().map_or(0, |(_, height)| height);
        (size, self.0.picture.height())
    }

    /// From the widget's pixels to the guest's frame's, which an Ubuntu guest's session wants.
    fn in_frame(&self, value: f64, (frame, widget): (i32, i32)) -> f64 {
        value * f64::from(frame) / f64::from(widget.max(1))
    }

    pub(super) fn on_button(&self, gesture: &gtk::GestureClick, x: f64, y: f64, down: bool) {
        if down {
            self.0.picture.grab_focus();
        }
        let button = gesture.current_button();
        if let Some(name) = button_name(button) {
            // Left unclaimed, back would also take the window back to the list of machines.
            if matches!(button, BUTTON_BACK | BUTTON_FORWARD) {
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
            self.on_motion(x, y);
            self.press(name, down);
        }
    }

    pub(super) fn press(&self, name: &'static str, down: bool) {
        if let Some(input) = self.0.forwarded.borrow_mut().as_mut() {
            input.button(name, down);
            return;
        }
        if let Some(guest) = self.0.guest.borrow_mut().as_mut() {
            guest.button(name, down);
            let mut held = self.0.buttons_down.borrow_mut();
            if down {
                held.insert(name);
            } else {
                held.remove(name);
            }
        }
    }

    /// Keeps the guest's pointer where it is, or lets it go on to where this PC's has got to.
    pub(super) fn hold_pointer(&self, held: bool) {
        self.0.pointer_held.set(held);
        if !held && let Some((x, y)) = self.0.pointer_missed.take() {
            self.on_motion(x, y);
        }
    }

    pub(super) fn holds_button(&self, name: &str) -> bool {
        self.0.buttons_down.borrow().contains(name)
    }

    pub(super) fn picture(&self) -> &gtk::Picture {
        &self.0.picture
    }

    /// Presses and lets go of a key the user didn't press, by its Linux key code.
    pub(super) fn tap_key(&self, code: u32) {
        if let Some(guest) = self.0.guest.borrow_mut().as_mut() {
            guest.key(code, true);
            guest.key(code, false);
        }
    }

    pub(super) fn on_key(&self, keycode: u32, down: bool) {
        let code = keycode.saturating_sub(X11_KEY_OFFSET);
        if let Some(input) = self.0.forwarded.borrow_mut().as_mut() {
            input.key(code, down);
            return;
        }
        let mut held = self.0.keys_down.borrow_mut();
        if let Some(guest) = self.0.guest.borrow_mut().as_mut()
            && (down || held.contains(&code))
        {
            guest.key(code, down);
            if down {
                held.insert(code);
            } else {
                held.remove(&code);
            }
        }
    }

    pub(super) fn toplevel(&self) -> Option<gdk::Toplevel> {
        self.0.root.native()?.surface()?.downcast().ok()
    }

    pub(super) fn on_focus(&self, inside: bool) {
        // First, so a capture that ends with the focus doesn't hand the shortcuts over again.
        self.0.focused.set(inside);
        if !inside {
            self.stop_capture();
            self.let_go();
        }
        self.follow_shortcuts();
    }

    /// Gives the desktop's shortcuts to the guest, or takes them back, as [`shortcuts_go_to_guest`]
    /// says for now.
    pub(super) fn follow_shortcuts(&self) {
        let Some(surface) = self.toplevel() else { return };
        let on_focus = (self.0.shortcuts_on_focus.borrow())();
        if shortcuts_go_to_guest(self.0.focused.get(), on_focus, self.captured()) {
            surface.inhibit_system_shortcuts(None::<&gdk::Event>);
        } else {
            surface.restore_system_shortcuts();
        }
    }

    /// Where the screen asks whether the shortcuts go to the guest whenever it has the focus.
    pub fn ask_shortcuts_on_focus(&self, asked: impl Fn() -> bool + 'static) {
        *self.0.shortcuts_on_focus.borrow_mut() = Box::new(asked);
    }

    pub fn shortcuts_inhibited(&self) -> bool {
        self.toplevel().is_some_and(|surface| surface.is_shortcuts_inhibited())
    }

    /// Typing goes to the guest.
    pub fn has_keyboard(&self) -> bool {
        self.0.focused.get()
    }

    /// Lifts what is held down, because the guest won't see those keys come up otherwise.
    pub(super) fn let_go(&self) {
        let mut held = self.0.keys_down.borrow_mut();
        if let Some(guest) = self.0.guest.borrow_mut().as_mut() {
            for code in held.iter() {
                guest.key(*code, false);
            }
        }
        held.clear();
        self.lift_buttons();
    }

    pub(super) fn lift_buttons(&self) {
        let mut held = self.0.buttons_down.borrow_mut();
        if let Some(guest) = self.0.guest.borrow_mut().as_mut() {
            for name in held.iter() {
                guest.button(name, false);
            }
        }
        held.clear();
    }
}

/// Whether the desktop's shortcuts, such as Alt+Tab and the Super key, go to the guest. Only while
/// the screen has the focus. With `on_focus`, the Preferences switch, that's enough, as before it
/// was there. Without it, only a captured mouse hands them over, and letting it go takes them back,
/// so a window manager that's run by its shortcuts keeps them otherwise. Fullscreen doesn't, as such a
/// window manager's own key often takes a window into fullscreen and out again.
fn shortcuts_go_to_guest(focused: bool, on_focus: bool, captured: bool) -> bool {
    focused && (on_focus || captured)
}

/// The most steps one turn of the wheel becomes.
const WHEEL_STEPS_MOST: f64 = 30.0;
/// How many pixels of a scroll that comes in pixels are one step of a wheel: a wheel's own step is
/// 15 on that scale (libinput's 15 degrees).
const WHEEL_STEP_PIXELS: f64 = 15.0;

/// What the desktop reports as steps of a wheel. A touchpad's scroll, and any that comes with no
/// step of a wheel, is in pixels of the window (GTK 4.24 on Wayland: 30 for what KWin sent as 30),
/// and each pixel was a step: a short stroke of two fingers scrolled as far as one report may.
fn wheel_turn(reported: f64, in_pixels: bool) -> f64 {
    if in_pixels { reported / WHEEL_STEP_PIXELS } else { reported }
}

/// The whole wheel steps in what the desktop reports, which is one for a step of a plain wheel and
/// a part of one, many times a second, for a touchpad or a fine wheel. `rest` keeps the part that
/// is short of a step, so a slow turn adds up and a fast one is not a step for each report.
fn wheel_steps(rest: &mut f64, turned: f64) -> i32 {
    if !turned.is_finite() {
        return 0;
    }
    let sum = (*rest + turned).clamp(-WHEEL_STEPS_MOST, WHEEL_STEPS_MOST);
    let steps = sum.trunc();
    *rest = sum - steps;
    steps as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wheel_step_is_one_step_and_parts_of_one_add_up() {
        let mut rest = 0.0;
        assert_eq!(wheel_steps(&mut rest, 1.0), 1, "a plain wheel, down");
        assert_eq!(wheel_steps(&mut rest, -1.0), -1, "and up");
        let steps: i32 = (0..8).map(|_| wheel_steps(&mut rest, 0.125)).sum();
        assert_eq!(steps, 1, "eight eighths of a fine wheel are one step, not eight");
        let steps: i32 = (0..32).map(|_| wheel_steps(&mut rest, -0.0625)).sum();
        assert_eq!(steps, -2, "a touchpad's small parts, the other way");
        assert_eq!(wheel_steps(&mut rest, 2.5), 2);
        assert_eq!(wheel_steps(&mut rest, 0.5), 1, "the half that was left is kept");
        assert_eq!(wheel_steps(&mut rest, 400.0), 30, "one report is never a flood");
        assert_eq!(wheel_steps(&mut rest, f64::NAN), 0);
    }

    #[test]
    fn a_scroll_in_pixels_is_a_step_for_each_fifteen() {
        assert_eq!(wheel_turn(1.0, false), 1.0, "a wheel's step is a step");
        assert_eq!(wheel_turn(30.0, true), 2.0, "30 pixels of a touchpad are two, not thirty");
        let mut rest = 0.0;
        let steps: i32 = (0..16).map(|_| wheel_steps(&mut rest, wheel_turn(-3.75, true))).sum();
        assert_eq!(steps, -4, "a stroke of 60 pixels in sixteen reports");
    }

    #[test]
    fn the_desktops_shortcuts_go_to_the_guest_with_the_focus_or_only_when_asked() {
        assert!(shortcuts_go_to_guest(true, true, false), "as before the switch");
        assert!(!shortcuts_go_to_guest(true, false, false), "a tester's window manager keeps its keys");
        assert!(shortcuts_go_to_guest(true, false, true), "a captured mouse hands them over");
        assert!(!shortcuts_go_to_guest(false, true, true), "never without the focus");
    }

    #[test]
    fn the_thumb_buttons_go_to_the_guest_as_back_and_forward() {
        assert_eq!(button_name(1), Some("left"));
        assert_eq!(button_name(8), Some("side"));
        assert_eq!(button_name(9), Some("extra"));
        assert_eq!(button_name(4), None);
    }
}
