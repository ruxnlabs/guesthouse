//! In place of clipboard.ps1: runs in the user's session, which the agent cannot reach as SYSTEM,
//! while a viewer that shares the clipboard is open. It only answers: on loopback, and only a caller
//! that shows it has the key its start wrote it first, which is new at each start. A request is
//! `get`, answered with the clipboard's text in Base64, or text in Base64 to set, answered with `set`.

use super::{read_key, serve};
use guesthouse_basics::text::{base64_decode, base64_encode};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

#[cfg(test)]
mod tests;
mod windows;

const PORT: u16 = 8766;
/// The longest request: text to set, in Base64.
const LONGEST_REQUEST: usize = 4 << 20;

pub fn run() -> i32 {
    let Some(key) = read_key() else { return 1 };
    serve(SocketAddr::from((Ipv4Addr::LOCALHOST, PORT)), &key, Duration::from_secs(5), |link| {
        let Some(request) = link.read_line(LONGEST_REQUEST) else { return };
        if let Some(answer) = answer(&request, &mut windows::Clipboard) {
            link.send(&answer);
        }
    })
}

/// The clipboard's text, as Windows Forms' Clipboard reads and writes it.
pub trait Text {
    /// The text, empty when there is none; None when another program has the clipboard open.
    fn get(&mut self) -> Option<String>;
    /// Whether the text was set: not when another program has the clipboard open.
    fn set(&mut self, text: &str) -> bool;
}

/// The answer to a request, if any. With the clipboard busy there is none, and the next request tries
/// again; nor is there one for a request that isn't Base64, or for no text, which Windows Forms
/// doesn't set.
pub fn answer(request: &str, clipboard: &mut impl Text) -> Option<String> {
    if request.eq_ignore_ascii_case("get") {
        return Some(base64_encode(clipboard.get()?.as_bytes()));
    }
    if request.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&from_base64(request)?).into_owned();
    (!text.is_empty() && clipboard.set(&text)).then(|| "set".to_owned())
}

/// Base64 as .NET's Convert.FromBase64String reads it: blanks anywhere are passed over, and what is
/// left is whole groups of four, with at most two `=` at the end.
pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    let letters: String = text.chars().filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n')).collect();
    let data = letters.trim_end_matches('=');
    let padding = letters.len() - data.len();
    if !letters.len().is_multiple_of(4) || padding > 2 || data.contains('=') {
        return None;
    }
    base64_decode(data)
}
