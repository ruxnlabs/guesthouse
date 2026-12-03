//! A machine's log as the app keeps it: its lines, what kind each is, and when it came.

use guesthouse_control::{Event, State};

use super::LOG_LIMIT;
use crate::log::Log;

/// One line of a log.
#[derive(Clone, PartialEq, Eq)]
pub struct Line {
    pub kind: Kind,
    pub text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// What the service is doing, or where the machine stands.
    Note,
    /// Something that went wrong, shown so it stands out.
    Problem,
    /// What the guest wrote to its serial port.
    Guest,
    /// A line of the report a Windows guest left on its disk.
    Report,
}

impl Line {
    pub(super) fn of(event: Event) -> Line {
        let (kind, text) = match event {
            Event::Note(text) => (Kind::Note, text),
            Event::Problem(text) => (Kind::Problem, text),
            Event::Guest(text) => (Kind::Guest, text),
            Event::Report(text) => (Kind::Report, text),
            Event::State(State::Failed) => (Kind::Problem, "It failed.".to_owned()),
            Event::State(state) => (Kind::Note, format!("It's {}.", state.name().to_lowercase())),
        };
        Line { kind, text }
    }
}

/// Milliseconds since 1970, which the service's times are in.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

/// An empty log, which keeps up to [`LOG_LIMIT`] lines.
pub fn new_log() -> Log<Line> {
    Log::new(LOG_LIMIT)
}
