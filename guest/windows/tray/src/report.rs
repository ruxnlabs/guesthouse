//! "Save report": the diagnostics and the tails of Guesthouse's logs in one text file, for a bug
//! report. Its scope is guest/windows/report.ps1's, the report the host takes from a guest: the same
//! logs, as many of their last lines, and only remoteman's lines about its pictures. Its names are
//! taken out the same way the host takes them out of that one: the computer's name and its own
//! accounts' become `<guest-pc>` and `<guest-user>` wherever they stand as words.

/// The most lines a log gives, as report.ps1's `$mostLines`.
pub const MOST_LINES: usize = 2000;
/// How far back remoteman's log is read for its lines about pictures.
const REMOTE_READ: usize = 20000;
const REMOTE_PARTS: [&str; 5] = ["pipeline", "encode", "capture", "display", "awake"];
/// The guest pieces' logs, in `C:\ProgramData\Guesthouse`, as report.ps1 lists them.
pub const LOGS: [(&str, &str); 5] = [
    ("setup-out.log", "setup-out.log"),
    ("setup.log", "setup.log"),
    ("nv-files.log", "nv-files.log"),
    ("agent-service.log", "agent-service.log"),
    ("console.log", r"cap\console.log"),
];
/// remoteman's host, when the machine can be viewed from other devices.
pub const REMOTE_LOG: &str = r"C:\ProgramData\remoteman\host\host.log";
pub const REMOTE_NAME: &str = "remote-view.log";

pub const GUEST_USER_MARK: &str = "<guest-user>";
pub const GUEST_PC_MARK: &str = "<guest-pc>";
/// Accounts every Windows has, which say nothing of whose it is.
const BUILT_IN_ACCOUNTS: [&str; 4] = ["Administrator", "Guest", "DefaultAccount", "WDAGUtilityAccount"];
/// Names shorter than this are words too often to take out, as the host has it.
const SHORTEST_NAME: usize = 3;

/// What became of a log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogText {
    Read(String),
    Missing,
    Unreadable,
}

/// A log's bytes as text: UTF-16 with its mark, as PowerShell 5 writes, or UTF-8, as the rest do,
/// with anything broken shown as U+FFFD.
pub fn decode(bytes: &[u8]) -> String {
    match bytes {
        [0xff, 0xfe, rest @ ..] => {
            let units: Vec<u16> =
                rest.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
            String::from_utf16_lossy(&units)
        }
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// The last `count` lines of a text.
pub fn tail(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(count);
    let mut out = lines[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// remoteman's lines about its pictures: how long each took, the encoder, what it did to the
/// screens. Its lines about a device name the device and its address, and stay in the guest.
pub fn remote_lines(text: &str) -> String {
    let read = tail(text, REMOTE_READ);
    let kept: Vec<&str> = read
        .lines()
        .filter(|line| REMOTE_PARTS.iter().any(|part| line.contains(&format!(" remoteman_host::{part}: "))))
        .collect();
    tail(&kept.join("\n"), MOST_LINES)
}

/// The names to take out: the computer's, then its accounts' that aren't Windows' own.
pub fn names(computer: Option<&str>, accounts: &[String]) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if let Some(computer) = computer.map(str::trim).filter(|c| !c.is_empty()) {
        out.push((GUEST_PC_MARK, computer.to_owned()));
    }
    for account in accounts.iter().map(|a| a.trim()).filter(|a| !a.is_empty()) {
        let built_in = BUILT_IN_ACCOUNTS.iter().any(|b| b.eq_ignore_ascii_case(account));
        if !built_in && !out.iter().any(|(_, known)| known.eq_ignore_ascii_case(account)) {
            out.push((GUEST_USER_MARK, account.to_owned()));
        }
    }
    out
}

/// One character in lower case, one for one, so positions in the text and its lowered copy agree.
fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Each name taken out where it stands as a word, whatever its case, in one pass, longest first, so
/// a mark that holds a name, as `<guest-user>` holds `Guest`, isn't taken apart.
pub fn scrub_names(text: &str, names: &[(&'static str, String)]) -> String {
    let mut kept: Vec<(&str, Vec<char>)> = names
        .iter()
        .filter(|(_, name)| name.chars().count() >= SHORTEST_NAME)
        .map(|(mark, name)| (*mark, name.chars().map(lower).collect()))
        .collect();
    if kept.is_empty() {
        return text.to_owned();
    }
    kept.sort_by_key(|(_, name)| std::cmp::Reverse(name.len()));
    let chars: Vec<char> = text.chars().collect();
    let lowered: Vec<char> = chars.iter().copied().map(lower).collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        let starts_word = at == 0 || !is_word(chars[at - 1]);
        let found = starts_word
            .then(|| {
                kept.iter().find(|(_, name)| {
                    let end = at + name.len();
                    end <= chars.len()
                        && lowered[at..end] == name[..]
                        && (end == chars.len() || !is_word(chars[end]))
                })
            })
            .flatten();
        match found {
            Some((mark, name)) => {
                out.push_str(mark);
                at += name.len();
            }
            None => {
                out.push(chars[at]);
                at += 1;
            }
        }
    }
    out
}

/// The report: a heading, the diagnostics, then each log's tail, names taken out.
pub fn text(diagnostics: &str, logs: &[(&str, LogText)], names: &[(&'static str, String)]) -> String {
    let mut out = String::from("Guesthouse guest report\n\n=== diagnostics\n");
    out.push_str(diagnostics);
    for (name, log) in logs {
        out.push_str(&format!("\n=== log {name}\n"));
        match log {
            LogText::Read(text) if text.is_empty() => out.push_str("(empty)\n"),
            LogText::Read(text) => out.push_str(text),
            LogText::Missing => out.push_str("(not there)\n"),
            LogText::Unreadable => out.push_str("(not readable by this user)\n"),
        }
    }
    out.push_str("=== end\n");
    redact(&out, names)
}

/// Everything that names this machine or its people taken out: the names, then any user's own
/// folder whose name wasn't among them, as `C:\Users\<guest-user>\`.
pub fn redact(text: &str, names: &[(&'static str, String)]) -> String {
    scrub_user_folders(&scrub_names(text, names))
}

/// Folders every Windows has under `C:\Users`, which name nobody.
const SHARED_PROFILES: [&str; 4] = ["Public", "Default", "Default User", "All Users"];

/// `\Users\<name>` with the name taken out, whatever it is, but for Windows' shared profiles.
pub fn scrub_user_folders(text: &str) -> String {
    const MARK: &str = r"\users\";
    let lower = text.to_lowercase();
    // Lower-casing can change lengths outside ASCII: then the text is left as the names left it.
    if lower.len() != text.len() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(found) = lower[at..].find(MARK) {
        let start = at + found + MARK.len();
        out.push_str(&text[at..start]);
        let end = text[start..].find(['\\', '"', '\'', '\n', '\r', ';']).map_or(text.len(), |n| start + n);
        let name = &text[start..end];
        let keep = name.is_empty()
            || name == GUEST_USER_MARK
            || SHARED_PROFILES.iter().any(|shared| shared.eq_ignore_ascii_case(name));
        out.push_str(if keep { name } else { GUEST_USER_MARK });
        at = end;
    }
    out.push_str(&text[at..]);
    out
}

/// The report's file name, by the local time it was saved at.
pub fn file_name(year: u16, month: u16, day: u16, hour: u16, minute: u16, second: u16) -> String {
    format!("guesthouse-guest-report-{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}.txt")
}

#[cfg(test)]
mod tests;
