//! The timeline: what changed in this guest, a line each, in a file the host's report can take:
//! the link to the host lost and back, the display driver's state, the screen's mode, the viewer's
//! helpers up and down, Guesthouse Tools' version, and GPU resets from Windows' System log. It holds
//! states and versions only: never a window's title, a file's name, or a program's.

use std::collections::VecDeque;

use crate::facts::{self, Facts, ServiceState};

/// The file's most bytes; past it the file becomes `timeline.1.log` and a new one starts.
pub const MOST_BYTES: u64 = 1_000_000;
/// The most entries kept in memory for the window.
pub const MOST_KEPT: usize = 200;

/// One line: when, in local time as `2026-12-11 22:14:05`, what, and a word on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub at: String,
    pub what: String,
    pub detail: String,
}

fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

impl Entry {
    pub fn new(at: &str, what: &str, detail: &str) -> Entry {
        Entry { at: clean(at), what: clean(what), detail: clean(detail) }
    }

    /// As the file has it: three fields between tabs, and a newline.
    pub fn line(&self) -> String {
        format!("{}\t{}\t{}\n", self.at, self.what, self.detail)
    }

    pub fn parse(line: &str) -> Option<Entry> {
        let mut fields = line.trim_end_matches(['\r', '\n']).splitn(3, '\t');
        let (at, what) = (fields.next()?, fields.next()?);
        (at.len() >= 16 && !what.is_empty()).then(|| Entry {
            at: at.to_owned(),
            what: what.to_owned(),
            detail: fields.next().unwrap_or("").to_owned(),
        })
    }

    /// The day, as `2026-12-11`, and the time, as `22:14`.
    pub fn day(&self) -> &str {
        self.at.get(..10).unwrap_or("")
    }

    pub fn time(&self) -> &str {
        self.at.get(11..16).unwrap_or("")
    }
}

/// Whether a line of `adding` bytes would take the file past its size.
pub fn needs_rotation(size: u64, adding: u64) -> bool {
    size > 0 && size + adding > MOST_BYTES
}

/// The last entries, at most [`MOST_KEPT`].
#[derive(Clone, Debug, Default)]
pub struct Recent(VecDeque<Entry>);

impl Recent {
    pub fn push(&mut self, entry: Entry) {
        if self.0.len() == MOST_KEPT {
            self.0.pop_front();
        }
        self.0.push_back(entry);
    }

    /// The newest first, at most `count`.
    pub fn newest(&self, count: usize) -> Vec<Entry> {
        self.0.iter().rev().take(count).cloned().collect()
    }

    pub fn contains(&self, at: &str, what: &str) -> bool {
        self.0.iter().any(|e| e.at == at && e.what == what)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

fn connected(facts: &Facts) -> Option<bool> {
    match (facts.service, facts.controller) {
        (Some(ServiceState::Running), Some(true)) => Some(true),
        (Some(_), Some(_)) => Some(false),
        _ => None,
    }
}

fn link_detail(facts: &Facts) -> String {
    let mut why = Vec::new();
    match facts.service {
        Some(ServiceState::Running) | None => {}
        Some(state) => {
            why.push(format!("agent service {}", facts::service_label(Some(state)).text.to_lowercase()))
        }
    }
    if facts.controller == Some(false) {
        why.push("serial controller gone".to_owned());
    }
    why.join(", ")
}

fn display_state(facts: &Facts) -> Option<String> {
    Some(facts::display_driver_label(Some(facts.adapters.as_deref()?)).text)
}

fn mode(facts: &Facts) -> Option<String> {
    facts.monitors.as_deref().and_then(facts::main_monitor).map(facts::mode_text)
}

fn version(facts: &Facts) -> Option<String> {
    match &facts.tools {
        Some(facts::Tools::Installed { version, .. }) => version.clone(),
        _ => None,
    }
}

/// What changed between two looks, as (what, detail); nothing for a fact either didn't know.
pub fn changes(before: &Facts, after: &Facts) -> Vec<(String, String)> {
    let mut out = Vec::new();
    match (connected(before), connected(after)) {
        (Some(true), Some(false)) => out.push(("Host link lost".to_owned(), link_detail(after))),
        (Some(false), Some(true)) => out.push((
            "Host link back".to_owned(),
            "Agent service running, serial controller present".to_owned(),
        )),
        _ => {}
    }
    let moved = [
        ("Display driver", display_state(before), display_state(after)),
        ("Screen mode", mode(before), mode(after)),
        ("Tools updated", version(before), version(after)),
    ];
    for (what, old, new) in moved {
        if let (Some(old), Some(new)) = (old, new)
            && old != new
        {
            out.push((what.to_owned(), format!("{old} → {new}")));
        }
    }
    let helpers = [
        ("Clipboard helper", before.helpers.map(|h| h.clipboard), after.helpers.map(|h| h.clipboard)),
        ("Files helper", before.helpers.map(|h| h.files), after.helpers.map(|h| h.files)),
        ("Window size helper", before.helpers.map(|h| h.window_size), after.helpers.map(|h| h.window_size)),
        ("App windows helper", before.helpers.map(|h| h.app_windows), after.helpers.map(|h| h.app_windows)),
    ];
    for (what, old, new) in helpers {
        if let (Some(old), Some(new)) = (old, new)
            && old != new
        {
            out.push((what.to_owned(), if new { "Started" } else { "Stopped" }.to_owned()));
        }
    }
    out
}

/// The first look's line: how things stand as the app starts, as at sign-in.
pub fn start_detail(facts: &Facts) -> String {
    let mut parts = Vec::new();
    if let Some(connected) = connected(facts) {
        parts.push(if connected {
            "host link up".to_owned()
        } else {
            format!("host link down ({})", link_detail(facts))
        });
    }
    if let Some(state) = display_state(facts) {
        parts.push(format!("display driver {}", state.to_lowercase()));
    }
    if let Some(version) = version(facts) {
        parts.push(format!("Tools {version}"));
    }
    parts.join(", ")
}

/// A GPU reset or driver error from the System log, as EvtRender's XML has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEvent {
    pub provider: String,
    pub id: u32,
    /// UTC, as (year, month, day, hour, minute, second).
    pub utc: (u16, u16, u16, u16, u16, u16),
}

/// The System log's query: the display's "stopped responding and recovered", and NVIDIA's driver.
pub const GPU_QUERY: &str =
    "*[System[(Provider[@Name='Display'] and EventID=4101) or Provider[@Name='nvlddmkm']]]";

fn attribute<'a>(xml: &'a str, element: &str, name: &str) -> Option<&'a str> {
    let at = xml.find(&format!("<{element} "))?;
    let rest = &xml[at..xml[at..].find('>').map_or(xml.len(), |end| at + end)];
    let key = format!("{name}='");
    let (start, quote) = match rest.find(&key) {
        Some(found) => (found + key.len(), '\''),
        None => (rest.find(&format!("{name}=\""))? + name.len() + 2, '"'),
    };
    Some(&rest[start..start + rest[start..].find(quote)?])
}

pub fn parse_event(xml: &str) -> Option<LogEvent> {
    let provider = attribute(xml, "Provider", "Name")?.to_owned();
    let id_at = xml.find("<EventID")?;
    let id_text = &xml[id_at..];
    let id = id_text[id_text.find('>')? + 1..id_text.find("</EventID>")?].trim().parse().ok()?;
    let time = attribute(xml, "TimeCreated", "SystemTime")?;
    let number = |range: std::ops::Range<usize>| time.get(range)?.parse::<u16>().ok();
    let utc =
        (number(0..4)?, number(5..7)?, number(8..10)?, number(11..13)?, number(14..16)?, number(17..19)?);
    Some(LogEvent { provider, id, utc })
}

/// A log event's words; never what the event's own text holds beyond its source and number.
pub fn event_entry(event: &LogEvent) -> (String, String) {
    if event.provider.eq_ignore_ascii_case("Display") {
        (
            "GPU reset".to_owned(),
            format!("The display driver stopped responding and recovered (Display event {})", event.id),
        )
    } else {
        (
            "GPU driver error".to_owned(),
            format!("NVIDIA's driver reported an error ({} event {})", event.provider, event.id),
        )
    }
}

/// `2026-12-11 22:14:05`.
pub fn stamp(year: u16, month: u16, day: u16, hour: u16, minute: u16, second: u16) -> String {
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// A day's heading, as `Friday 11 December`, from `2026-12-11`; the text itself when it isn't a date.
pub fn day_heading(day: &str) -> String {
    let mut parts = day.splitn(3, '-').map(|part| part.parse::<u32>().ok());
    let (Some(Some(year)), Some(Some(month)), Some(Some(date))) = (parts.next(), parts.next(), parts.next())
    else {
        return day.to_owned();
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&date) {
        return day.to_owned();
    }
    // Sakamoto's method: 0 is Sunday.
    const OFFSETS: [u32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if month < 3 { year - 1 } else { year };
    let weekday = (y + y / 4 - y / 100 + y / 400 + OFFSETS[month as usize - 1] + date) % 7;
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    format!("{} {date} {}", DAYS[weekday as usize], MONTHS[month as usize - 1])
}

#[cfg(test)]
mod tests;
