//! The keys and buttons that an agent has down in a guest, each kept as what lets go of it. An input that ends
//! early would leave them down otherwise, and Ctrl or a mouse button that nobody holds makes a mess of all that
//! comes after.

use crate::forwarded_input::ForwardedInput;
use guesthouse_frames_core::input::Input;
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct Down {
    /// By QEMU's input, in the monitor's words.
    pub(super) events: Vec<Value>,
    /// By the input port of the guest's session.
    pub(super) inputs: Vec<Input>,
}

impl Down {
    /// Takes these for sent, also if that is not known for sure: letting go of a key that is up does nothing.
    pub(super) fn note_events(&mut self, events: &[Value]) {
        for event in events {
            let Some(down) = event["data"]["down"].as_bool() else { continue };
            let mut up = event.clone();
            up["data"]["down"] = json!(false);
            keep(&mut self.events, up, down);
        }
    }

    pub(super) fn note_input(&mut self, input: Input) {
        match input {
            Input::Key { code, down } => keep(&mut self.inputs, Input::Key { code, down: false }, down),
            Input::Button { code, down } => keep(&mut self.inputs, Input::Button { code, down: false }, down),
            Input::MoveTo { .. } | Input::Scroll { .. } => {}
        }
    }
}

fn keep<T: PartialEq>(held: &mut Vec<T>, up: T, down: bool) {
    held.retain(|other| *other != up);
    if down {
        held.push(up);
    }
}

pub(super) fn send_input(port: &mut ForwardedInput, input: Input) {
    match input {
        Input::MoveTo { x, y } => port.move_to(x, y),
        Input::Button { code, down } => port.button(button_name(code), down),
        Input::Key { code, down } => port.key(code, down),
        Input::Scroll { steps, .. } => port.scroll(steps),
    }
}

fn button_name(code: u32) -> &'static str {
    match code {
        273 => "right",
        274 => "middle",
        275 => "side",
        276 => "extra",
        _ => "left",
    }
}
