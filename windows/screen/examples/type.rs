//! Tries a Windows guest's session helper without a window: connects to its port and sends a
//! pointer move to the middle of the picture, a click there and some typing, as the viewer would. For checking the
//! input path on its own; the guest's screen shows what came.
//!
//! `type VM-RUNTIME-GUID WIDTH HEIGHT TEXT`: TEXT in lower-case letters, digits and spaces.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use guesthouse_frames_core::input::Input;
    use guesthouse_frames_core::wire::{Packet, SESSION_PORT};
    use guesthouse_hcs::hvsock::{HvStream, parse_guid};
    use std::io::Write;
    use std::time::Duration;

    let arguments: Vec<String> = std::env::args().collect();
    let (Some(vm), Some(width), Some(height), Some(text)) = (
        arguments.get(1).and_then(|text| parse_guid(text)),
        arguments.get(2).and_then(|text| text.parse::<f64>().ok()),
        arguments.get(3).and_then(|text| text.parse::<f64>().ok()),
        arguments.get(4),
    ) else {
        eprintln!("usage: type VM-RUNTIME-GUID WIDTH HEIGHT TEXT");
        return std::process::ExitCode::FAILURE;
    };
    let mut stream = match HvStream::connect(vm, SESSION_PORT, Duration::from_secs(5)) {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("connecting to the session helper: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let mut send = |input: Input| {
        let _ = stream.write_all(&Packet::Input(input).encode());
        std::thread::sleep(Duration::from_millis(15));
    };
    // To the middle, and a click there, so the window under it has the keyboard.
    send(Input::MoveTo { x: width / 2.0, y: height / 2.0 });
    send(Input::Button { code: guesthouse_frames_core::input::BUTTON_LEFT, down: true });
    send(Input::Button { code: guesthouse_frames_core::input::BUTTON_LEFT, down: false });
    std::thread::sleep(Duration::from_millis(200));
    for character in text.chars() {
        let Some(code) = evdev(character) else { continue };
        send(Input::Key { code, down: true });
        send(Input::Key { code, down: false });
    }
    println!("sent {} keys", text.chars().filter(|character| evdev(*character).is_some()).count());
    std::process::ExitCode::SUCCESS
}

/// evdev's number for a character of a US keyboard's letters, digits and space.
#[cfg(windows)]
fn evdev(character: char) -> Option<u32> {
    const LETTERS: &str = "qwertyuiop";
    const MIDDLE: &str = "asdfghjkl";
    const BOTTOM: &str = "zxcvbnm";
    let find = |row: &str, first: u32| row.find(character).map(|index| first + index as u32);
    match character {
        ' ' => Some(57),
        '1'..='9' => Some(2 + character as u32 - '1' as u32),
        '0' => Some(11),
        _ => find(LETTERS, 16).or_else(|| find(MIDDLE, 30)).or_else(|| find(BOTTOM, 44)),
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("type runs on a Windows host");
}
