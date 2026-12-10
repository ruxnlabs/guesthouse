//! Translates `ruxn-api` input actions into evdev lines (`guesthouse_frames_core::input`)
//! and QEMU QMP `input-send-event` events.

use guesthouse_frames_core::input::{
    AXIS_HORIZONTAL, AXIS_VERTICAL, BUTTON_EXTRA, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, BUTTON_SIDE,
    Input,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoordSpace {
    #[default]
    Pixels,
    Normalized,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputAction {
    Move {
        x: f32,
        y: f32,
    },
    Click {
        x: Option<f32>,
        y: Option<f32>,
        #[serde(default)]
        button: MouseButton,
    },
    DoubleClick {
        x: Option<f32>,
        y: Option<f32>,
        #[serde(default)]
        button: MouseButton,
    },
    MouseDown {
        x: Option<f32>,
        y: Option<f32>,
        #[serde(default)]
        button: MouseButton,
    },
    MouseUp {
        x: Option<f32>,
        y: Option<f32>,
        #[serde(default)]
        button: MouseButton,
    },
    Drag {
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        #[serde(default)]
        button: MouseButton,
        steps: Option<u32>,
    },
    Scroll {
        #[serde(default)]
        dx: f32,
        #[serde(default)]
        dy: f32,
    },
    Key {
        key: String,
    },
    Hotkey {
        keys: Vec<String>,
    },
    Text {
        text: String,
    },
    WaitMs {
        ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum EvdevStep {
    Input(Input),
    Sleep(u64),
}

#[derive(Debug, Clone, PartialEq)]
pub enum QmpStep {
    Events(Vec<Value>),
    Sleep(u64),
}

/// Converts MCP input actions into evdev steps for Windows/Linux local frame links.
pub fn to_evdev(
    actions: &[InputAction],
    space: CoordSpace,
    width: u32,
    height: u32,
) -> Result<Vec<EvdevStep>, String> {
    let mut out = Vec::new();
    for action in actions {
        match action {
            InputAction::Move { x, y } => {
                let (px, py) = map_point(*x, *y, space, width, height);
                out.push(EvdevStep::Input(Input::MoveTo { x: px, y: py }));
            }
            InputAction::Click { x, y, button } => {
                push_evdev_move(&mut out, *x, *y, space, width, height);
                let code = evdev_button(*button);
                out.push(EvdevStep::Input(Input::Button { code, down: true }));
                out.push(EvdevStep::Input(Input::Button { code, down: false }));
            }
            InputAction::DoubleClick { x, y, button } => {
                push_evdev_move(&mut out, *x, *y, space, width, height);
                let code = evdev_button(*button);
                for _ in 0..2 {
                    out.push(EvdevStep::Input(Input::Button { code, down: true }));
                    out.push(EvdevStep::Input(Input::Button { code, down: false }));
                }
            }
            InputAction::MouseDown { x, y, button } => {
                push_evdev_move(&mut out, *x, *y, space, width, height);
                out.push(EvdevStep::Input(Input::Button { code: evdev_button(*button), down: true }));
            }
            InputAction::MouseUp { x, y, button } => {
                push_evdev_move(&mut out, *x, *y, space, width, height);
                out.push(EvdevStep::Input(Input::Button { code: evdev_button(*button), down: false }));
            }
            InputAction::Drag { from_x, from_y, to_x, to_y, button, steps } => {
                let (sx, sy) = map_point(*from_x, *from_y, space, width, height);
                let (ex, ey) = map_point(*to_x, *to_y, space, width, height);
                let code = evdev_button(*button);
                let n = steps.unwrap_or(8).clamp(1, 64);
                out.push(EvdevStep::Input(Input::MoveTo { x: sx, y: sy }));
                out.push(EvdevStep::Input(Input::Button { code, down: true }));
                for i in 1..=n {
                    let t = f64::from(i) / f64::from(n);
                    out.push(EvdevStep::Input(Input::MoveTo {
                        x: sx + (ex - sx) * t,
                        y: sy + (ey - sy) * t,
                    }));
                }
                out.push(EvdevStep::Input(Input::Button { code, down: false }));
            }
            InputAction::Scroll { dx, dy } => {
                let sx = scroll_steps(*dx);
                let sy = scroll_steps(*dy);
                if sx != 0 {
                    out.push(EvdevStep::Input(Input::Scroll { axis: AXIS_HORIZONTAL, steps: sx }));
                }
                if sy != 0 {
                    out.push(EvdevStep::Input(Input::Scroll { axis: AXIS_VERTICAL, steps: sy }));
                }
            }
            InputAction::Key { key } => {
                let code = evdev_key(key).ok_or_else(|| format!("unknown key '{key}'"))?;
                out.push(EvdevStep::Input(Input::Key { code, down: true }));
                out.push(EvdevStep::Input(Input::Key { code, down: false }));
            }
            InputAction::Hotkey { keys } => {
                let codes: Vec<u32> = keys
                    .iter()
                    .map(|k| evdev_key(k).ok_or_else(|| format!("unknown key '{k}'")))
                    .collect::<Result<_, _>>()?;
                for &code in &codes {
                    out.push(EvdevStep::Input(Input::Key { code, down: true }));
                }
                for &code in codes.iter().rev() {
                    out.push(EvdevStep::Input(Input::Key { code, down: false }));
                }
            }
            InputAction::Text { text } => {
                for ch in text.chars() {
                    let (code, shift) =
                        evdev_char(ch).ok_or_else(|| format!("unsupported text character '{ch}'"))?;
                    if shift {
                        out.push(EvdevStep::Input(Input::Key { code: 42, down: true }));
                    }
                    out.push(EvdevStep::Input(Input::Key { code, down: true }));
                    out.push(EvdevStep::Input(Input::Key { code, down: false }));
                    if shift {
                        out.push(EvdevStep::Input(Input::Key { code: 42, down: false }));
                    }
                }
            }
            InputAction::WaitMs { ms } => out.push(EvdevStep::Sleep((*ms).min(10_000))),
        }
    }
    Ok(out)
}

/// QEMU's USB tablet reports its state once per `input-send-event`, so a press and a release in
/// one call reach the guest as no change at all: a Windows guest saw the pointer move and never the
/// click (2026-12-06). Each pointer state therefore goes in a call of its own, with this pause
/// after it. Keys keep their batches, which the keyboard takes event by event.
const QMP_POINTER_GAP_MS: u64 = 15;

/// The pause for each key event of a character typed over QMP. QEMU's USB keyboard hands the guest
/// about one event a poll (8 ms at high speed) from a short queue that drops what overflows: a long
/// string in one call, or one character a call with a 5 ms pause, lost keys and left Shift and a
/// letter held down (2026-12-06). So each character goes alone and waits for its events to drain.
///
/// The PC's PS/2 keyboard is no different: it holds 16 bytes and a key is up to five. Enter, a
/// hotkey and Tab sent one after another with no pause lost Shift, Ctrl and whole keys in a Windows
/// guest, and with 5 ms after each lost nothing (2026-12-09). So every key or hotkey waits too.
const QMP_KEY_EVENT_MS: u64 = 12;

/// One call of key events, then the time for the keyboard to pass them on.
fn push_keys(out: &mut Vec<QmpStep>, events: Vec<Value>) {
    let pause = QMP_KEY_EVENT_MS * events.len() as u64;
    out.push(QmpStep::Events(events));
    out.push(QmpStep::Sleep(pause));
}

/// Converts MCP input actions into QEMU QMP `input-send-event` calls, one pointer state each.
pub fn to_qmp(
    actions: &[InputAction],
    space: CoordSpace,
    width: u32,
    height: u32,
) -> Result<Vec<QmpStep>, String> {
    let mut out = Vec::new();
    for action in actions {
        match action {
            InputAction::Move { x, y } => {
                push_pointer(&mut out, qmp_abs_move(*x, *y, space, width, height));
            }
            InputAction::Click { x, y, button } => {
                push_pointer(&mut out, opt_qmp_move(*x, *y, space, width, height));
                push_presses(&mut out, qmp_button(*button), 1);
            }
            InputAction::DoubleClick { x, y, button } => {
                push_pointer(&mut out, opt_qmp_move(*x, *y, space, width, height));
                push_presses(&mut out, qmp_button(*button), 2);
            }
            InputAction::MouseDown { x, y, button } => {
                push_pointer(&mut out, opt_qmp_move(*x, *y, space, width, height));
                push_pointer(&mut out, vec![qmp_btn(qmp_button(*button), true)]);
            }
            InputAction::MouseUp { x, y, button } => {
                push_pointer(&mut out, opt_qmp_move(*x, *y, space, width, height));
                push_pointer(&mut out, vec![qmp_btn(qmp_button(*button), false)]);
            }
            InputAction::Drag { from_x, from_y, to_x, to_y, button, steps } => {
                let (sx, sy) = map_point(*from_x, *from_y, space, width, height);
                let (ex, ey) = map_point(*to_x, *to_y, space, width, height);
                let b = qmp_button(*button);
                let n = steps.unwrap_or(8).clamp(1, 64);
                push_pointer(&mut out, qmp_abs_pixels(sx, sy, width, height));
                push_pointer(&mut out, vec![qmp_btn(b, true)]);
                for i in 1..=n {
                    let t = f64::from(i) / f64::from(n);
                    let (px, py) = (sx + (ex - sx) * t, sy + (ey - sy) * t);
                    push_pointer(&mut out, qmp_abs_pixels(px, py, width, height));
                }
                push_pointer(&mut out, vec![qmp_btn(b, false)]);
            }
            InputAction::Scroll { dx, dy } => {
                let b = if *dy < 0.0 { "wheel-up" } else { "wheel-down" };
                push_presses(&mut out, b, scroll_steps(*dy).unsigned_abs() as usize);
                let b = if *dx < 0.0 { "wheel-left" } else { "wheel-right" };
                push_presses(&mut out, b, scroll_steps(*dx).unsigned_abs() as usize);
            }
            InputAction::Key { key } => {
                let q = qmp_key(key).ok_or_else(|| format!("unknown key '{key}'"))?;
                push_keys(&mut out, vec![qmp_key_ev(q, true), qmp_key_ev(q, false)]);
            }
            InputAction::Hotkey { keys } => {
                let qkeys: Vec<&'static str> = keys
                    .iter()
                    .map(|k| qmp_key(k).ok_or_else(|| format!("unknown key '{k}'")))
                    .collect::<Result<_, _>>()?;
                let mut ev = Vec::with_capacity(qkeys.len() * 2);
                for &q in &qkeys {
                    ev.push(qmp_key_ev(q, true));
                }
                for &q in qkeys.iter().rev() {
                    ev.push(qmp_key_ev(q, false));
                }
                push_keys(&mut out, ev);
            }
            InputAction::Text { text } => {
                // One character a call, then time for the keyboard to pass it on
                // (`QMP_KEY_EVENT_MS`).
                for ch in text.chars() {
                    let (q, shift) =
                        qmp_char(ch).ok_or_else(|| format!("unsupported text character '{ch}'"))?;
                    let mut ev = Vec::with_capacity(4);
                    if shift {
                        ev.push(qmp_key_ev("shift", true));
                    }
                    ev.push(qmp_key_ev(q, true));
                    ev.push(qmp_key_ev(q, false));
                    if shift {
                        ev.push(qmp_key_ev("shift", false));
                    }
                    push_keys(&mut out, ev);
                }
            }
            InputAction::WaitMs { ms } => out.push(QmpStep::Sleep((*ms).min(10_000))),
        }
    }
    Ok(out)
}

fn push_evdev_move(
    out: &mut Vec<EvdevStep>,
    x: Option<f32>,
    y: Option<f32>,
    space: CoordSpace,
    width: u32,
    height: u32,
) {
    if let (Some(x), Some(y)) = (x, y) {
        let (px, py) = map_point(x, y, space, width, height);
        out.push(EvdevStep::Input(Input::MoveTo { x: px, y: py }));
    }
}

fn map_point(x: f32, y: f32, space: CoordSpace, width: u32, height: u32) -> (f64, f64) {
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    let (fx, fy) = if x.is_finite() && y.is_finite() { (f64::from(x), f64::from(y)) } else { (0.0, 0.0) };
    match space {
        CoordSpace::Pixels => (fx.clamp(0.0, w), fy.clamp(0.0, h)),
        CoordSpace::Normalized => (fx.clamp(0.0, 1.0) * w, fy.clamp(0.0, 1.0) * h),
    }
}

fn scroll_steps(delta: f32) -> i32 {
    if !delta.is_finite() || delta == 0.0 {
        0
    } else if delta.abs() < 1.0 {
        if delta.is_sign_positive() { 1 } else { -1 }
    } else {
        delta.round().clamp(-32.0, 32.0) as i32
    }
}

fn evdev_button(b: MouseButton) -> u32 {
    match b {
        MouseButton::Left => BUTTON_LEFT,
        MouseButton::Right => BUTTON_RIGHT,
        MouseButton::Middle => BUTTON_MIDDLE,
        MouseButton::Back => BUTTON_SIDE,
        MouseButton::Forward => BUTTON_EXTRA,
    }
}

fn qmp_button(b: MouseButton) -> &'static str {
    match b {
        MouseButton::Left | MouseButton::Back => "left",
        MouseButton::Right | MouseButton::Forward => "right",
        MouseButton::Middle => "middle",
    }
}

/// One pointer state in a call of its own, then the pause (`QMP_POINTER_GAP_MS`).
fn push_pointer(out: &mut Vec<QmpStep>, events: Vec<Value>) {
    if !events.is_empty() {
        out.push(QmpStep::Events(events));
        out.push(QmpStep::Sleep(QMP_POINTER_GAP_MS));
    }
}

/// Presses and releases `button` `count` times, each press and each release a state of its own.
fn push_presses(out: &mut Vec<QmpStep>, button: &str, count: usize) {
    for _ in 0..count {
        push_pointer(out, vec![qmp_btn(button, true)]);
        push_pointer(out, vec![qmp_btn(button, false)]);
    }
}

fn opt_qmp_move(x: Option<f32>, y: Option<f32>, space: CoordSpace, w: u32, h: u32) -> Vec<Value> {
    match (x, y) {
        (Some(x), Some(y)) => qmp_abs_move(x, y, space, w, h),
        _ => Vec::new(),
    }
}

fn qmp_abs_move(x: f32, y: f32, space: CoordSpace, w: u32, h: u32) -> Vec<Value> {
    let (px, py) = map_point(x, y, space, w, h);
    qmp_abs_pixels(px, py, w, h)
}

fn qmp_abs_pixels(px: f64, py: f64, w: u32, h: u32) -> Vec<Value> {
    let ax = ((px / f64::from(w.max(1))).clamp(0.0, 1.0) * 32767.0).round() as u32;
    let ay = ((py / f64::from(h.max(1))).clamp(0.0, 1.0) * 32767.0).round() as u32;
    vec![
        json!({"type": "abs", "data": {"axis": "x", "value": ax}}),
        json!({"type": "abs", "data": {"axis": "y", "value": ay}}),
    ]
}

fn qmp_btn(button: &str, down: bool) -> Value {
    json!({"type": "btn", "data": {"down": down, "button": button}})
}

fn qmp_key_ev(qkey: &str, down: bool) -> Value {
    json!({"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": qkey}}})
}

struct KeyEntry {
    name: &'static str,
    evdev: u32,
    qcode: &'static str,
}

const KEYS: &[KeyEntry] = &[
    KeyEntry { name: "escape", evdev: 1, qcode: "esc" },
    KeyEntry { name: "esc", evdev: 1, qcode: "esc" },
    KeyEntry { name: "backspace", evdev: 14, qcode: "backspace" },
    KeyEntry { name: "tab", evdev: 15, qcode: "tab" },
    KeyEntry { name: "enter", evdev: 28, qcode: "ret" },
    KeyEntry { name: "return", evdev: 28, qcode: "ret" },
    KeyEntry { name: "ret", evdev: 28, qcode: "ret" },
    KeyEntry { name: "space", evdev: 57, qcode: "spc" },
    KeyEntry { name: "ctrl", evdev: 29, qcode: "ctrl" },
    KeyEntry { name: "control", evdev: 29, qcode: "ctrl" },
    KeyEntry { name: "lctrl", evdev: 29, qcode: "ctrl" },
    KeyEntry { name: "rctrl", evdev: 97, qcode: "ctrl_r" },
    KeyEntry { name: "shift", evdev: 42, qcode: "shift" },
    KeyEntry { name: "lshift", evdev: 42, qcode: "shift" },
    KeyEntry { name: "rshift", evdev: 54, qcode: "shift_r" },
    KeyEntry { name: "alt", evdev: 56, qcode: "alt" },
    KeyEntry { name: "lalt", evdev: 56, qcode: "alt" },
    KeyEntry { name: "ralt", evdev: 100, qcode: "alt_r" },
    KeyEntry { name: "super", evdev: 125, qcode: "meta_l" },
    KeyEntry { name: "meta", evdev: 125, qcode: "meta_l" },
    KeyEntry { name: "win", evdev: 125, qcode: "meta_l" },
    KeyEntry { name: "cmd", evdev: 125, qcode: "meta_l" },
    KeyEntry { name: "capslock", evdev: 58, qcode: "caps_lock" },
    KeyEntry { name: "caps_lock", evdev: 58, qcode: "caps_lock" },
    KeyEntry { name: "home", evdev: 102, qcode: "home" },
    KeyEntry { name: "up", evdev: 103, qcode: "up" },
    KeyEntry { name: "pageup", evdev: 104, qcode: "pgup" },
    KeyEntry { name: "page_up", evdev: 104, qcode: "pgup" },
    KeyEntry { name: "left", evdev: 105, qcode: "left" },
    KeyEntry { name: "right", evdev: 106, qcode: "right" },
    KeyEntry { name: "end", evdev: 107, qcode: "end" },
    KeyEntry { name: "down", evdev: 108, qcode: "down" },
    KeyEntry { name: "pagedown", evdev: 109, qcode: "pgdn" },
    KeyEntry { name: "page_down", evdev: 109, qcode: "pgdn" },
    KeyEntry { name: "insert", evdev: 110, qcode: "insert" },
    KeyEntry { name: "delete", evdev: 111, qcode: "delete" },
    KeyEntry { name: "del", evdev: 111, qcode: "delete" },
    KeyEntry { name: "f1", evdev: 59, qcode: "f1" },
    KeyEntry { name: "f2", evdev: 60, qcode: "f2" },
    KeyEntry { name: "f3", evdev: 61, qcode: "f3" },
    KeyEntry { name: "f4", evdev: 62, qcode: "f4" },
    KeyEntry { name: "f5", evdev: 63, qcode: "f5" },
    KeyEntry { name: "f6", evdev: 64, qcode: "f6" },
    KeyEntry { name: "f7", evdev: 65, qcode: "f7" },
    KeyEntry { name: "f8", evdev: 66, qcode: "f8" },
    KeyEntry { name: "f9", evdev: 67, qcode: "f9" },
    KeyEntry { name: "f10", evdev: 68, qcode: "f10" },
    KeyEntry { name: "f11", evdev: 87, qcode: "f11" },
    KeyEntry { name: "f12", evdev: 88, qcode: "f12" },
    KeyEntry { name: "a", evdev: 30, qcode: "a" },
    KeyEntry { name: "b", evdev: 48, qcode: "b" },
    KeyEntry { name: "c", evdev: 46, qcode: "c" },
    KeyEntry { name: "d", evdev: 32, qcode: "d" },
    KeyEntry { name: "e", evdev: 18, qcode: "e" },
    KeyEntry { name: "f", evdev: 33, qcode: "f" },
    KeyEntry { name: "g", evdev: 34, qcode: "g" },
    KeyEntry { name: "h", evdev: 35, qcode: "h" },
    KeyEntry { name: "i", evdev: 23, qcode: "i" },
    KeyEntry { name: "j", evdev: 36, qcode: "j" },
    KeyEntry { name: "k", evdev: 37, qcode: "k" },
    KeyEntry { name: "l", evdev: 38, qcode: "l" },
    KeyEntry { name: "m", evdev: 50, qcode: "m" },
    KeyEntry { name: "n", evdev: 49, qcode: "n" },
    KeyEntry { name: "o", evdev: 24, qcode: "o" },
    KeyEntry { name: "p", evdev: 25, qcode: "p" },
    KeyEntry { name: "q", evdev: 16, qcode: "q" },
    KeyEntry { name: "r", evdev: 19, qcode: "r" },
    KeyEntry { name: "s", evdev: 31, qcode: "s" },
    KeyEntry { name: "t", evdev: 20, qcode: "t" },
    KeyEntry { name: "u", evdev: 22, qcode: "u" },
    KeyEntry { name: "v", evdev: 47, qcode: "v" },
    KeyEntry { name: "w", evdev: 17, qcode: "w" },
    KeyEntry { name: "x", evdev: 45, qcode: "x" },
    KeyEntry { name: "y", evdev: 21, qcode: "y" },
    KeyEntry { name: "z", evdev: 44, qcode: "z" },
    KeyEntry { name: "0", evdev: 11, qcode: "0" },
    KeyEntry { name: "1", evdev: 2, qcode: "1" },
    KeyEntry { name: "2", evdev: 3, qcode: "2" },
    KeyEntry { name: "3", evdev: 4, qcode: "3" },
    KeyEntry { name: "4", evdev: 5, qcode: "4" },
    KeyEntry { name: "5", evdev: 6, qcode: "5" },
    KeyEntry { name: "6", evdev: 7, qcode: "6" },
    KeyEntry { name: "7", evdev: 8, qcode: "7" },
    KeyEntry { name: "8", evdev: 9, qcode: "8" },
    KeyEntry { name: "9", evdev: 10, qcode: "9" },
];

pub fn evdev_key(name: &str) -> Option<u32> {
    let lower = name.trim().to_ascii_lowercase();
    KEYS.iter().find(|k| k.name == lower).map(|k| k.evdev)
}

pub fn qmp_key(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_ascii_lowercase();
    KEYS.iter().find(|k| k.name == lower).map(|k| k.qcode)
}

struct CharEntry {
    evdev: u32,
    qcode: &'static str,
    shift: bool,
}

fn char_entry(ch: char) -> Option<CharEntry> {
    if ch.is_ascii_lowercase() {
        let mut s = [0u8; 1];
        ch.encode_utf8(&mut s);
        let name = std::str::from_utf8(&s).ok()?;
        return KEYS.iter().find(|k| k.name == name).map(|k| CharEntry {
            evdev: k.evdev,
            qcode: k.qcode,
            shift: false,
        });
    }
    if ch.is_ascii_uppercase() {
        let lower = ch.to_ascii_lowercase();
        let mut s = [0u8; 1];
        lower.encode_utf8(&mut s);
        let name = std::str::from_utf8(&s).ok()?;
        return KEYS.iter().find(|k| k.name == name).map(|k| CharEntry {
            evdev: k.evdev,
            qcode: k.qcode,
            shift: true,
        });
    }
    if ch.is_ascii_digit() {
        let mut s = [0u8; 1];
        ch.encode_utf8(&mut s);
        let name = std::str::from_utf8(&s).ok()?;
        return KEYS.iter().find(|k| k.name == name).map(|k| CharEntry {
            evdev: k.evdev,
            qcode: k.qcode,
            shift: false,
        });
    }
    let (evdev, qcode, shift) = match ch {
        ' ' => (57, "spc", false),
        '\n' | '\r' => (28, "ret", false),
        '\t' => (15, "tab", false),
        '-' => (12, "minus", false),
        '_' => (12, "minus", true),
        '=' => (13, "equal", false),
        '+' => (13, "equal", true),
        '[' => (26, "bracket_left", false),
        '{' => (26, "bracket_left", true),
        ']' => (27, "bracket_right", false),
        '}' => (27, "bracket_right", true),
        '\\' => (43, "backslash", false),
        '|' => (43, "backslash", true),
        ';' => (39, "semicolon", false),
        ':' => (39, "semicolon", true),
        '\'' => (40, "apostrophe", false),
        '"' => (40, "apostrophe", true),
        '`' => (41, "grave_accent", false),
        '~' => (41, "grave_accent", true),
        ',' => (51, "comma", false),
        '<' => (51, "comma", true),
        '.' => (52, "dot", false),
        '>' => (52, "dot", true),
        '/' => (53, "slash", false),
        '?' => (53, "slash", true),
        '!' => (2, "1", true),
        '@' => (3, "2", true),
        '#' => (4, "3", true),
        '$' => (5, "4", true),
        '%' => (6, "5", true),
        '^' => (7, "6", true),
        '&' => (8, "7", true),
        '*' => (9, "8", true),
        '(' => (10, "9", true),
        ')' => (11, "0", true),
        _ => return None,
    };
    Some(CharEntry { evdev, qcode, shift })
}

pub fn evdev_char(ch: char) -> Option<(u32, bool)> {
    char_entry(ch).map(|e| (e.evdev, e.shift))
}

pub fn qmp_char(ch: char) -> Option<(&'static str, bool)> {
    char_entry(ch).map(|e| (e.qcode, e.shift))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_click_scales_to_frame_dimensions() {
        let steps = to_evdev(
            &[InputAction::Click { x: Some(0.5), y: Some(0.25), button: MouseButton::Left }],
            CoordSpace::Normalized,
            1000,
            800,
        )
        .unwrap();
        assert_eq!(steps[0], EvdevStep::Input(Input::MoveTo { x: 500.0, y: 200.0 }));
        assert_eq!(steps[1], EvdevStep::Input(Input::Button { code: BUTTON_LEFT, down: true }));
        assert_eq!(steps[2], EvdevStep::Input(Input::Button { code: BUTTON_LEFT, down: false }));
    }

    #[test]
    fn hotkey_and_text_translate_for_evdev_and_qmp() {
        let ev = to_evdev(
            &[
                InputAction::Hotkey { keys: vec!["ctrl".into(), "c".into()] },
                InputAction::Text { text: "Hi!".into() },
            ],
            CoordSpace::Pixels,
            1280,
            800,
        )
        .unwrap();
        assert!(ev.contains(&EvdevStep::Input(Input::Key { code: 29, down: true })));
        assert!(ev.contains(&EvdevStep::Input(Input::Key { code: 46, down: true })));

        let qmp = to_qmp(
            &[InputAction::Hotkey { keys: vec!["super".into(), "enter".into()] }],
            CoordSpace::Pixels,
            1280,
            800,
        )
        .unwrap();
        let QmpStep::Events(evs) = &qmp[0] else { panic!("expected events") };
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[0]["data"]["key"]["data"], "meta_l");
        assert_eq!(evs[1]["data"]["key"]["data"], "ret");
    }

    /// The pointer's calls: only events, never two button states in one call.
    fn qmp_calls(steps: &[QmpStep]) -> Vec<&Vec<Value>> {
        steps.iter().filter_map(|s| if let QmpStep::Events(e) = s { Some(e) } else { None }).collect()
    }

    fn buttons_in(events: &[Value]) -> usize {
        events.iter().filter(|e| e["type"] == "btn").count()
    }

    #[test]
    fn qmp_text_sends_each_character_in_a_call_of_its_own() {
        let steps =
            to_qmp(&[InputAction::Text { text: "aB:".into() }], CoordSpace::Pixels, 1280, 800).unwrap();
        let calls = qmp_calls(&steps);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].len(), 2);
        assert_eq!(calls[1].len(), 4, "shift, B down, B up, shift");
        assert!(calls.iter().all(|c| c.len() <= 4));
        assert!(steps.contains(&QmpStep::Sleep(4 * QMP_KEY_EVENT_MS)));
    }

    #[test]
    fn qmp_keys_and_hotkeys_wait_for_the_keyboard_as_text_does() {
        let actions = [
            InputAction::Key { key: "enter".into() },
            InputAction::Hotkey { keys: vec!["ctrl".into(), "a".into()] },
        ];
        let steps = to_qmp(&actions, CoordSpace::Pixels, 1280, 800).unwrap();
        assert_eq!(steps.len(), 4, "each call is followed by its pause");
        assert_eq!(steps[1], QmpStep::Sleep(2 * QMP_KEY_EVENT_MS));
        assert_eq!(steps[3], QmpStep::Sleep(4 * QMP_KEY_EVENT_MS));
    }

    #[test]
    fn qmp_click_sends_move_press_and_release_in_calls_of_their_own() {
        let steps = to_qmp(
            &[InputAction::Click { x: Some(418.0), y: Some(684.0), button: MouseButton::Left }],
            CoordSpace::Pixels,
            1280,
            708,
        )
        .unwrap();
        let calls = qmp_calls(&steps);
        assert_eq!(calls.len(), 3);
        assert!(calls[0].iter().all(|e| e["type"] == "abs"));
        assert_eq!(calls[1], &vec![qmp_btn("left", true)]);
        assert_eq!(calls[2], &vec![qmp_btn("left", false)]);
        assert!(steps.contains(&QmpStep::Sleep(QMP_POINTER_GAP_MS)));
    }

    #[test]
    fn qmp_double_click_drag_and_scroll_never_share_a_call_between_button_states() {
        let steps = to_qmp(
            &[
                InputAction::DoubleClick { x: None, y: None, button: MouseButton::Left },
                InputAction::Drag {
                    from_x: 10.0,
                    from_y: 10.0,
                    to_x: 100.0,
                    to_y: 50.0,
                    button: MouseButton::Left,
                    steps: Some(4),
                },
                InputAction::Scroll { dx: 0.0, dy: 240.0 },
            ],
            CoordSpace::Pixels,
            1280,
            800,
        )
        .unwrap();
        let calls = qmp_calls(&steps);
        assert!(calls.iter().all(|c| buttons_in(c) <= 1));
        assert!(calls.iter().all(|c| buttons_in(c) == 0 || c.len() == 1));
        let presses = calls.iter().filter(|c| c.first().is_some_and(|e| e["data"]["down"] == true)).count();
        assert!(presses >= 4, "two clicks, a drag and at least one wheel step: {presses}");
    }
}
