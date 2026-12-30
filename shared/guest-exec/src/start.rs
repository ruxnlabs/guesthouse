//! How a session of [version 2](crate::v2) starts, on a channel that outlives both the host's broker and the
//! guest's agent. Neither is told when the other one is gone, and what the last one said may still be on its
//! way, cut off anywhere.
//!
//! The rule is the same for both: **a session starts with a whole HELLO and the answer to it, and until then all
//! else is thrown away.**
//!
//! - The broker says HELLO once it is connected, with a number that only this HELLO has, and nothing more before it
//!   has the answer. That is the guest's HELLO with the same number. One with another number answers a HELLO from
//!   before, maybe an earlier agent's, and is nothing.
//! - An agent without a session takes nothing but a HELLO, wherever it is among what comes. Whatever else comes is
//!   the end of an old session, be it half a frame or a header that promises more than there will ever be.
//!   As the broker waits for the answer, a HELLO with something behind it is no start either: it is in a file
//!   that somebody copies, or its broker has given up.
//! - An agent that has no HELLO in time throws away what it holds of one and [asks](Step::Ask) for a session, with
//!   a HELLO whose number is [`NO_SESSION`](crate::v2::NO_SESSION). A broker that waits for an answer says HELLO
//!   again, with a new number. One that has a session closes its connection at any HELLO, and starts anew. The
//!   agent asks again and again, as what it said may end up in a half frame of an earlier one's.
//!
//! Older ones don't know the number, and leave it out:
//!
//! - The broker takes a HELLO without one for the answer, once none with it has come for a second. It may be that of
//!   an older agent that is gone, and the one that is there has answered or [asked](Step::Ask) by then. As nothing
//!   tells whether it is, the broker takes no more from it than what each guest without the number can do, which
//!   isn't [`exec_unprivileged`](crate::v2::FEATURE_EXEC_UNPRIVILEGED) or anything newer.
//! - An older broker takes any HELLO for the answer, and closes its connection at the next. So an agent that asks
//!   says two at once, and no session goes on that only began at the broker's end.
//!
//! A HELLO has no magic, but it can be found: its header is nine bytes of which only the length differs, and that
//! has zeros in it, which JSON never has. So a header that only looks like one is found out by the next one's.

use crate::frame::{CONNECTION_STREAM, FrameType, HEADER_LEN, encode_frame, read_header_fields};
use crate::v2::HelloV2;
use serde::de::DeserializeOwned;
use std::time::{Duration, Instant};

/// How long a broker has for its HELLO, from when it is there and each time after it was asked. It says that as
/// soon as it connects, so one that says something else or nothing has an old session, or its HELLO was lost.
pub const HELLO_WITHIN: Duration = Duration::from_millis(500);
/// How long nothing comes once all is here that was on its way. That only has to come out of the VM's queues.
pub const QUIET: Duration = Duration::from_millis(50);

/// The least that shows whether this may be a HELLO: the header and the first byte of the payload.
const LEAST: usize = HEADER_LEN + 1;

/// Finds HELLOs among any other bytes. It holds one frame at most, whatever it is given.
#[derive(Debug, Clone, Default)]
pub struct HelloSearch {
    /// What may be the start of one.
    held: Vec<u8>,
}

/// What some bytes are the start of.
enum Start {
    /// Whatever it is, it is no HELLO.
    Other,
    /// It takes more of them to tell.
    Open,
    /// A frame that has the layout of a HELLO and is that long.
    Whole(usize),
}

fn look_at(held: &[u8]) -> Start {
    if held.len() < LEAST {
        return Start::Open;
    }
    let (header, payload) = held.split_at(HEADER_LEN);
    let Ok((FrameType::Hello, CONNECTION_STREAM, length)) = read_header_fields(header) else {
        return Start::Other;
    };
    let payload = &payload[..payload.len().min(length)];
    if payload.first() != Some(&b'{') || payload.contains(&0) {
        return Start::Other;
    }
    if payload.len() == length { Start::Whole(HEADER_LEN + length) } else { Start::Open }
}

impl HelloSearch {
    /// Takes bytes off the front of `input` until a HELLO ends there, or all of them if none does.
    pub fn next<T: DeserializeOwned>(&mut self, input: &mut &[u8]) -> Option<T> {
        let had = self.held.len();
        self.held.extend_from_slice(input);
        let mut at = 0;
        // Without the byte of its type no HELLO starts here. Most of the text in a file is passed at once with this.
        if !self.held.contains(&(FrameType::Hello as u8)) {
            at = self.held.len().saturating_sub(LEAST);
        }
        loop {
            match look_at(&self.held[at..]) {
                Start::Open => break,
                Start::Whole(length) => {
                    if let Ok(hello) = serde_json::from_slice(&self.held[at + HEADER_LEN..at + length]) {
                        // It wasn't whole before.
                        *input = &input[at + length - had..];
                        self.held.clear();
                        return Some(hello);
                    }
                }
                Start::Other => {}
            }
            at += 1;
        }
        self.held.drain(..at);
        *input = &[];
        None
    }
}

/// What an agent without a session is to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Wait until then for more of what the host says.
    WaitUntil(Instant),
    /// Tell the host that there is no session.
    Ask,
    /// Serve a session that begins with this frame.
    Begin(Vec<u8>),
}

/// An agent's wait for the start of a session, from when a host is there.
#[derive(Debug)]
pub struct SessionStart {
    search: HelloSearch,
    /// The last that came, with nothing behind it so far.
    hello: Option<HelloV2>,
    /// When something came the last time.
    heard: Instant,
    ask_at: Instant,
}

impl SessionStart {
    pub fn new(now: Instant) -> Self {
        Self { search: HelloSearch::default(), hello: None, heard: now, ask_at: now + HELLO_WITHIN }
    }

    /// Takes what came from the host.
    pub fn take(&mut self, mut piece: &[u8], now: Instant) {
        self.heard = now;
        while !piece.is_empty() {
            self.hello = self.search.next(&mut piece);
        }
    }

    /// To be asked again after each wait and each piece. A host that never stops talking isn't waited for any
    /// longer than one that says nothing.
    pub fn step(&mut self, now: Instant) -> Step {
        if let Some(hello) = &self.hello {
            let until = self.heard + QUIET;
            if now < until {
                return Step::WaitUntil(until);
            }
            if let Some(frame) = hello
                .encode()
                .ok()
                .and_then(|hello| encode_frame(FrameType::Hello, CONNECTION_STREAM, &hello).ok())
            {
                return Step::Begin(frame);
            }
        }
        if now < self.ask_at {
            return Step::WaitUntil(self.ask_at);
        }
        *self = Self::new(now);
        Step::Ask
    }
}

#[cfg(test)]
#[path = "start_tests.rs"]
mod tests;
