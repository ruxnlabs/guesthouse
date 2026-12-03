//! The viewer's keyboard and pointer, put into this session with `SendInput`: keys by their scan
//! codes (the shared tables turn the viewer's evdev numbers back), the pointer placed absolutely on
//! the display driver's monitor. What is held is let go of when the viewer goes.
//!
//! Where the monitor is, is looked up once a second at most, not on every move: the lookup walks
//! every adapter and monitor, and a host mouse sends hundreds of moves a second (up to 8000), so
//! looking it up each time left the pointer behind the person's hand and let it catch up in jumps
//! (a dragged window "flying").

use guesthouse_frames_core::input::{
    AXIS_HORIZONTAL, BUTTON_EXTRA, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, BUTTON_SIDE, Input,
    scan_code_from_key,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
};

use std::time::{Duration, Instant};

use crate::display;
use crate::place::{Rect, absolute};

/// How long a found monitor place is used before it's looked up again; a mode the viewer asks for
/// forgets it at once ([`Injector::forget_monitor`]).
const MONITOR_KEPT: Duration = Duration::from_secs(1);

/// One notch of a wheel, in Windows' units.
const NOTCH: i32 = 120;
const XBUTTON1: u32 = 1;
const XBUTTON2: u32 = 2;

#[derive(Default)]
pub struct Injector {
    held_keys: Vec<u32>,
    held_buttons: Vec<u32>,
    /// The driver's monitor and the whole desktop, and when they were found.
    monitor: Option<(Rect, Rect, Instant)>,
}

impl Injector {
    pub fn take(&mut self, input: Input) {
        match input {
            Input::MoveTo { x, y } => {
                if let Some((monitor, desktop)) = self.our_monitor() {
                    let (dx, dy) = absolute(x, y, monitor, desktop);
                    send(&[mouse(
                        dx,
                        dy,
                        0,
                        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    )]);
                }
            }
            Input::Button { code, down } => {
                hold(&mut self.held_buttons, code, down);
                if let Some((flags, data)) = button(code, down) {
                    send(&[mouse(0, 0, data, flags)]);
                }
            }
            Input::Key { code, down } => {
                hold(&mut self.held_keys, code, down);
                if let Some(input) = key(code, down) {
                    send(&[input]);
                }
            }
            Input::Scroll { axis, steps } => {
                // The line's steps are positive down and right; Windows' wheel is positive up and right.
                let (flags, amount) = if axis == AXIS_HORIZONTAL {
                    (MOUSEEVENTF_HWHEEL, steps)
                } else {
                    (MOUSEEVENTF_WHEEL, -steps)
                };
                send(&[mouse(0, 0, amount.saturating_mul(NOTCH) as u32, flags)]);
            }
        }
    }

    /// The monitor moved or changed size (a mode was set): look it up again on the next move.
    pub fn forget_monitor(&mut self) {
        self.monitor = None;
    }

    /// The driver's monitor and the desktop, found again when the last look is a second old: the
    /// monitor moves when its mode or the arrangement changes.
    fn our_monitor(&mut self) -> Option<(Rect, Rect)> {
        if let Some((monitor, desktop, at)) = self.monitor
            && at.elapsed() < MONITOR_KEPT
        {
            return Some((monitor, desktop));
        }
        let (monitor, desktop) = display::our_monitor()?;
        self.monitor = Some((monitor, desktop, Instant::now()));
        Some((monitor, desktop))
    }

    /// Lets go of every key and button still held, as when the viewer goes mid-press.
    pub fn release_all(&mut self) {
        for code in std::mem::take(&mut self.held_keys) {
            if let Some(input) = key(code, false) {
                send(&[input]);
            }
        }
        for code in std::mem::take(&mut self.held_buttons) {
            if let Some((flags, data)) = button(code, false) {
                send(&[mouse(0, 0, data, flags)]);
            }
        }
    }
}

fn hold(held: &mut Vec<u32>, code: u32, down: bool) {
    held.retain(|other| *other != code);
    if down {
        held.push(code);
    }
}

fn button(code: u32, down: bool) -> Option<(MOUSE_EVENT_FLAGS, u32)> {
    let pick = |pressed, released| if down { pressed } else { released };
    Some(match code {
        BUTTON_LEFT => (pick(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP), 0),
        BUTTON_RIGHT => (pick(MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP), 0),
        BUTTON_MIDDLE => (pick(MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP), 0),
        BUTTON_SIDE => (pick(MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP), XBUTTON1),
        BUTTON_EXTRA => (pick(MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP), XBUTTON2),
        _ => return None,
    })
}

fn key(code: u32, down: bool) -> Option<INPUT> {
    let (scan, extended) = scan_code_from_key(code)?;
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    Some(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: 0, wScan: scan as u16, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    })
}

fn mouse(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

fn send(inputs: &[INPUT]) {
    // SAFETY: inputs that live for the call, each the size Windows is told.
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
}
