//! The helper in each user's session: session-helper.cs in Rust. Windows starts it at each sign-in,
//! for whoever signs in, from the GuesthouseSession value of HKLM's Run key, and the agent's service
//! starts it in a session that has none when the agent needs one there; it runs as that user, with
//! that user's ordinary rights. It connects to the service's session pipe (the broker) and runs what
//! the service sends it in this session: a PowerShell script whose output goes back, or one that goes
//! on running, as the clipboard's helper does, until it is stopped. That is how the agent, which runs
//! as SYSTEM in a session of its own, reaches a user's desktop.
//!
//! It talks only to the service: it finds the pipe by the name the service gives it in the registry,
//! where only SYSTEM and administrators may write, and the pipe's owner has to be SYSTEM, which no
//! other program a user starts can be. Everything it starts is in a job that ends it when the helper
//! ends, as at sign-out. On a PC, where the VM's serial controller isn't, it ends at once.
//!
//! What goes on the pipe, a line each way, with anything that may have spaces or any bytes in it in
//! Base64 of UTF-8 (a dash for nothing):
//!   helper:  `hello first` once it connects after its start, `hello again` after the service went
//!   service: `run ID MS ARGUMENTS INPUT` | `start ID NAME ARGUMENTS INPUT` | `stop ID NAME MS` | `quit ID`
//!   helper:  `done ID CODE OUTPUT`
//!
//! This file holds what has no Windows in it; [`windows`] the rest.

use guesthouse_basics::text::{base64_decode, base64_encode};
use std::time::Duration;

#[cfg(windows)]
pub mod windows;

/// The volatile key of HKLM the service names its pipes in, and the value with the session pipe's.
pub const RENDEZVOUS_KEY: &str = r"SOFTWARE\Guesthouse\Session";
pub const PIPE_VALUE: &str = "Pipe";
/// The account the pipe's owner has to be: SYSTEM, as the service runs.
pub const SYSTEM_SID: &str = "S-1-5-18";
/// The most of what a script says that goes back, in UTF-16 units, as .NET counted it.
pub const MOST_OUTPUT: usize = 1 << 20;
/// How long it waits between tries for the pipe: briefly at first, as the service may be starting
/// with Windows, then less often, but soon enough that a service back from an update finds it within
/// the few seconds it waits for a session's helper. A try that finds no pipe named is one registry
/// read.
pub const SOON: Duration = Duration::from_millis(2000);
pub const SOON_TRIES: u32 = 15;
pub const SELDOM: Duration = Duration::from_millis(5000);
/// The longest command line kept whole. The service takes requests of up to 4 MiB from the agent, so
/// none of its commands is longer; the C# read lines of any length.
pub const MOST_COMMAND_LINE: usize = 8 << 20;
/// The longest line of a script's output kept, in bytes; the rest of it, to its end, goes. It is far
/// more than the most that goes back, so what goes back is the same as when the C# held it whole.
pub const MOST_OUTPUT_LINE: usize = 8 << 20;

/// How long to wait after this many tries in a row found no pipe.
pub fn retry_wait(tries: u32) -> Duration {
    if tries < SOON_TRIES { SOON } else { SELDOM }
}

/// The first line on the pipe: `first` for the helper's first connection since it started, which is
/// a sign-in or the service's own start of it, and `again` after the service went, as for an update.
pub fn hello(first: bool) -> String {
    format!("hello {}", if first { "first" } else { "again" })
}

/// The pipe's path for the name the registry gives, or nothing for a name that would lead elsewhere.
pub fn pipe_path(name: &str) -> Option<String> {
    if name.is_empty() || name.contains(['\\', '/']) {
        return None;
    }
    Some(format!(r"\\.\pipe\{name}"))
}

/// A command from the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command<'a> {
    /// A script to run and wait for, up to `wait` milliseconds, -1 for as long as it takes.
    Run { wait: i32, arguments: &'a str, input: &'a str },
    /// A script that goes on running under a name, after one of that name is ended.
    Start { name: &'a str, arguments: &'a str, input: &'a str },
    /// Ends the one of that name, after `grace` milliseconds to end by itself.
    Stop { name: &'a str, grace: i32 },
    /// Ends the helper, and with it everything it started.
    Quit,
    /// A command with an ID that isn't one of the above, which is answered as not understood.
    Other,
}

/// A command line from the service, and the ID its answer goes with: nothing for a line of fewer than
/// two words, which has no answer. The words are as the line had them, split at each space.
pub fn parse_command(line: &str) -> Option<(&str, Command<'_>)> {
    let words: Vec<&str> = line.split(' ').collect();
    if words.len() < 2 {
        return None;
    }
    let command = match (words[0], words.len()) {
        ("run", 5) => match dotnet_int(words[2]) {
            Some(wait) => Command::Run { wait, arguments: words[3], input: words[4] },
            None => Command::Other,
        },
        ("start", 5) => Command::Start { name: words[2], arguments: words[3], input: words[4] },
        ("stop", 4) => match dotnet_int(words[3]) {
            Some(grace) => Command::Stop { name: words[2], grace },
            None => Command::Other,
        },
        ("quit", _) => Command::Quit,
        _ => Command::Other,
    };
    Some((words[1], command))
}

/// A number as .NET's `int.TryParse` took it: an optional sign, digits, and white space around.
pub fn dotnet_int(word: &str) -> Option<i32> {
    let word = word.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r'));
    word.parse().ok()
}

/// What .NET said of Base64 it couldn't read, which went back as the output.
pub const NOT_BASE64: &str = "The input is not a valid Base-64 string as it contains a non-base 64 character, \
     more than two padding characters, or an illegal character among the padding characters. ";

/// A word of a command: a dash for nothing, or Base64 of UTF-8, as strict as .NET's
/// `Convert.FromBase64String`. What isn't Base64 is an error, which goes back as the output.
pub fn decode_word(word: &str) -> Result<String, String> {
    if word == "-" {
        return Ok(String::new());
    }
    let text: String = word.chars().filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n')).collect();
    let body = text.trim_end_matches('=');
    let padding = text.len() - body.len();
    if !text.len().is_multiple_of(4) || padding > 2 || body.contains('=') {
        return Err(NOT_BASE64.to_owned());
    }
    let bytes = base64_decode(&text).ok_or_else(|| NOT_BASE64.to_owned())?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// What .NET said of a wait below -1, which it threw for.
pub const WAIT_OUT_OF_RANGE: &str = "Number must be either non-negative and less than or equal to Int32.MaxValue or -1.\r\nParameter name: timeout";

/// A wait in milliseconds as .NET took it: -1 is for as long as it takes, which is `None`.
pub fn wait_of(ms: i32) -> Result<Option<Duration>, String> {
    match ms {
        -1 => Ok(None),
        ms if ms < -1 => Err(WAIT_OUT_OF_RANGE.to_owned()),
        ms => Ok(Some(Duration::from_millis(ms as u64))),
    }
}

/// The answer to command `id`.
pub fn done(id: &str, code: i32, output: &str) -> String {
    format!("done {id} {code} {}", base64_encode(output.as_bytes()))
}

/// The output of a start: its process number, or 0 or less when it didn't start.
pub fn started(code: i32) -> &'static str {
    if code > 0 { "started" } else { "not started" }
}

/// The output of a stop: whether one of that name ran.
pub fn stopped(ran: bool) -> &'static str {
    if ran { "stopped" } else { "not running" }
}

pub const NOT_UNDERSTOOD: &str = "not understood";
pub const QUITTING: &str = "quitting";

/// Cuts what a stream gives into lines as .NET's readers did: a line ends at `\n`, at `\r`, or at the
/// two together, and the last one needn't end at all. A line longer than the most keeps its start.
#[derive(Debug)]
pub struct LineCutter {
    line: Vec<u8>,
    after_return: bool,
    most: usize,
}

impl LineCutter {
    pub fn new(most: usize) -> Self {
        Self { line: Vec::new(), after_return: false, most }
    }

    /// The lines that end in what was read, without their ends.
    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        for byte in data {
            match byte {
                b'\n' if self.after_return => self.after_return = false,
                b'\n' | b'\r' => {
                    self.after_return = *byte == b'\r';
                    lines.push(std::mem::take(&mut self.line));
                }
                _ => {
                    self.after_return = false;
                    if self.line.len() < self.most {
                        self.line.push(*byte);
                    }
                }
            }
        }
        lines
    }

    /// The line the stream's end cut short, if it had anything in it.
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        self.after_return = false;
        (!self.line.is_empty()).then(|| std::mem::take(&mut self.line))
    }
}

/// What a script wrote to one stream, a line at a time, each with `\r\n`, while there is less of it
/// than the most; the line that passes the most is kept whole, and what is past it cut at the end.
#[derive(Debug, Default)]
pub struct Collected {
    text: String,
    units: usize,
    most: usize,
}

impl Collected {
    pub fn new(most: usize) -> Self {
        Self { text: String::new(), units: 0, most }
    }

    pub fn add(&mut self, line: &str) {
        if self.units < self.most {
            self.text.push_str(line);
            self.text.push_str("\r\n");
            self.units += line.encode_utf16().count() + 2;
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

/// What goes back of a script's run: what it wrote, then the text of its errors, up to the most.
pub fn run_output(output: &str, errors: &str, most: usize) -> String {
    cut_utf16(&format!("{output}{}", clixml_errors(errors)), most)
}

/// The start of a text, of at most `most` UTF-16 units, as .NET's `ToString(0, most)`: a character
/// cut in half is left as the half, which .NET's UTF-8 makes U+FFFD.
pub fn cut_utf16(text: &str, most: usize) -> String {
    let mut cut = String::with_capacity(text.len().min(most * 3));
    let mut units = 0;
    for letter in text.chars() {
        let width = letter.len_utf16();
        if units + width > most {
            if units < most {
                cut.push(char::REPLACEMENT_CHARACTER);
            }
            break;
        }
        cut.push(letter);
        units += width;
    }
    cut
}

/// PowerShell with its error stream redirected writes it, and its progress, as CLIXML, which is no
/// one's to read: this is the errors' text, without the progress. What isn't CLIXML is as it was.
pub fn clixml_errors(written: &str) -> String {
    const MARKER: &str = "#< CLIXML";
    const OPEN: &str = "<S S=\"Error\">";
    const CLOSE: &str = "</S>";
    if !written.starts_with(MARKER) {
        return written.to_owned();
    }
    let mut text = String::new();
    let mut rest = written;
    while let Some(at) = rest.find(OPEN) {
        let inside = &rest[at + OPEN.len()..];
        let Some(end) = inside.find(CLOSE) else { break };
        text.push_str(&clixml_unescape(&inside[..end]));
        rest = &inside[end + CLOSE.len()..];
    }
    text
}

/// A string of CLIXML's: its own escapes of characters as `_xHHHH_`, inside XML's.
fn clixml_unescape(value: &str) -> String {
    let plain =
        value.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'");
    let letters: Vec<char> = plain.chars().collect();
    let mut units: Vec<u16> = Vec::with_capacity(plain.len());
    let mut at = 0;
    while at < letters.len() {
        if let Some(unit) = escaped_unit(&letters[at..]) {
            units.push(unit);
            at += 7;
        } else {
            let mut pair = [0u16; 2];
            units.extend_from_slice(letters[at].encode_utf16(&mut pair));
            at += 1;
        }
    }
    // A unit left half of a pair stays as it was in .NET until its UTF-8, which makes it U+FFFD.
    String::from_utf16_lossy(&units).replace("&amp;", "&")
}

/// The character `_xHHHH_` at the start stands for.
fn escaped_unit(letters: &[char]) -> Option<u16> {
    let escape = letters.get(..7)?;
    if escape[0] != '_' || escape[1] != 'x' || escape[6] != '_' {
        return None;
    }
    let mut unit = 0u16;
    for letter in &escape[2..6] {
        unit = unit << 4 | letter.to_digit(16)? as u16;
    }
    Some(unit)
}

#[cfg(test)]
mod tests;
