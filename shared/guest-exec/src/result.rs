//! How a command or a copy ended, the exit code of `guesthouse-vm` for it, and the bounded text of
//! what a command said.

use crate::lens::LensResult;
use crate::messages::{CpResultPayload, ExecResultPayload};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;

/// `timeout`'s own code for a command that ran out of time.
pub const CLI_TIMEOUT: u8 = 124;
/// Guesthouse itself couldn't do it.
pub const CLI_FAILED: u8 = 125;
/// 128 and SIGINT, as a shell says it.
pub const CLI_CANCELLED: u8 = 130;
/// The command ended with a code that the ones above, or a byte, leave no room for.
pub const CLI_OTHER_EXIT_CODE: u8 = 123;
/// The highest exit code of a command that is passed on as it is.
const HIGHEST_PASSED_ON: i64 = 122;

/// Why there is no exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecError {
    Timeout,
    VmNotRunning,
    /// Nothing was started, so trying again is safe.
    AgentUnreachable,
    NoDesktopSession,
    StartFailed,
    /// It was started, and nobody knows how it ended.
    ConnectionLost,
    Cancelled,
    /// As many streams as there may be are open.
    Busy,
    /// Nothing was started, as it was asked for without admin rights and that can't be had.
    PermissionDenied,
}

impl ExecError {
    pub fn cli_exit_code(self) -> u8 {
        match self {
            Self::Timeout => CLI_TIMEOUT,
            Self::Cancelled => CLI_CANCELLED,
            Self::VmNotRunning
            | Self::AgentUnreachable
            | Self::NoDesktopSession
            | Self::StartFailed
            | Self::ConnectionLost
            | Self::Busy
            | Self::PermissionDenied => CLI_FAILED,
        }
    }
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Timeout => "the time was up before it ended",
            Self::VmNotRunning => "the machine isn't running",
            Self::AgentUnreachable => "the guest's agent didn't answer, and nothing was started",
            Self::NoDesktopSession => "nobody is signed in to the guest's desktop",
            Self::StartFailed => "it couldn't be started",
            Self::ConnectionLost => "the connection to the guest was lost, and how it ended isn't known",
            Self::Cancelled => "it was cancelled",
            Self::Busy => "too much is running in the guest through its agent already",
            Self::PermissionDenied => "it may not have administrator rights, and can't be kept from them",
        })
    }
}

impl std::error::Error for ExecError {}

/// How a command ended. With an error there is never an exit code, which is why those two can only be
/// set through the constructors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecResult {
    exit_code: Option<i64>,
    error: Option<ExecError>,
    /// May be the guest's own words, so it is shown as plain text.
    pub message: Option<String>,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    /// Whether some of the output was left out of `stdout` or `stderr`.
    pub truncated: bool,
    pub killed_children: bool,
    /// On the heap, as few results have it, and a result is also what many a function fails with.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub lens: Option<Box<LensResult>>,
}

impl ExecResult {
    fn empty(exit_code: Option<i64>, error: Option<ExecError>) -> Self {
        Self {
            exit_code,
            error,
            message: None,
            duration_ms: 0,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            killed_children: false,
            lens: None,
        }
    }

    pub fn exited(exit_code: i64) -> Self {
        Self::empty(Some(exit_code), None)
    }

    pub fn failed(error: ExecError, message: impl Into<String>) -> Self {
        Self { message: Some(message.into()), ..Self::empty(None, Some(error)) }
    }

    /// What the guest said, whose exit code doesn't count beside an error.
    pub fn from_guest(said: ExecResultPayload) -> Self {
        let exit_code = said.exit_code.filter(|_| said.error.is_none());
        Self {
            message: said.message,
            duration_ms: said.duration_ms,
            killed_children: said.killed_children,
            lens: said.lens,
            ..Self::empty(exit_code, said.error)
        }
    }

    /// Copies Lens telemetry fields from `other` into `self` (for example when a host-side timeout
    /// or cancel replaces the top-level error while preserving a guest pre-timeout hang snapshot).
    pub fn take_lens_from(&mut self, other: &mut Self) {
        if other.lens.is_some() {
            self.lens = other.lens.take();
        }
    }

    pub fn with_output(mut self, stdout: BoundedStream, stderr: BoundedStream) -> Self {
        let (stdout, stderr) = (stdout.into_text(), stderr.into_text());
        self.truncated = stdout.truncated || stderr.truncated;
        (self.stdout, self.stderr) = (stdout.text, stderr.text);
        self
    }

    pub fn exit_code(&self) -> Option<i64> {
        self.exit_code
    }

    pub fn error(&self) -> Option<ExecError> {
        self.error
    }
}

/// How a copy ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CpResult {
    pub error: Option<ExecError>,
    pub message: Option<String>,
    pub files: u64,
    pub bytes: u64,
    /// The names of what wasn't copied. May come from the guest, so they are shown as plain text.
    pub skipped: Vec<String>,
}

impl From<CpResultPayload> for CpResult {
    fn from(said: CpResultPayload) -> Self {
        let CpResultPayload { error, message, files, bytes, skipped, failure_kind: _ } = said;
        Self { error, message, files, bytes, skipped }
    }
}

/// A Windows exit code as a number of its own, so a crash is 3221225477 and not a negative number.
pub fn windows_exit_code(code: u32) -> i64 {
    i64::from(code)
}

/// The exit code of `guesthouse-vm`, and beside it the command's own when the first can't say it.
pub fn map_cli_exit_code(result: &ExecResult) -> (u8, Option<i64>) {
    match (result.error, result.exit_code) {
        (Some(error), _) => (error.cli_exit_code(), None),
        (None, Some(code @ 0..=HIGHEST_PASSED_ON)) => (code as u8, None),
        (None, code) => (CLI_OTHER_EXIT_CODE, code),
    }
}

/// The most of one stream that a result holds for `--json`.
pub const DEFAULT_JSON_STREAM_LIMIT: usize = 1024 * 1024;
/// The most of one stream that a tool's answer holds, which goes to a model as text.
pub const MCP_STREAM_LIMIT: usize = 32 * 1024;

/// What is left of a stream as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedText {
    /// Never longer than the stream's limit, in bytes of UTF-8.
    pub text: String,
    /// Whether anything of the stream isn't in the text.
    pub truncated: bool,
}

/// The start and the end of a stream that may be of any length. It never holds more than its limit,
/// and neither does the text that is made of it.
#[derive(Debug, Clone)]
pub struct BoundedStream {
    head: Vec<u8>,
    head_limit: usize,
    /// The newest bytes after the head.
    tail: VecDeque<u8>,
    tail_limit: usize,
    dropped: u64,
}

impl Default for BoundedStream {
    fn default() -> Self {
        Self::new(DEFAULT_JSON_STREAM_LIMIT)
    }
}

impl BoundedStream {
    pub fn new(limit: usize) -> Self {
        let head_limit = limit / 2;
        Self {
            head: Vec::new(),
            head_limit,
            tail: VecDeque::new(),
            tail_limit: limit - head_limit,
            dropped: 0,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        let (first, rest) = bytes.split_at(bytes.len().min(self.head_limit - self.head.len()));
        self.head.extend_from_slice(first);
        // Only the end of a piece longer than the whole tail can stay.
        let (skipped, kept) = rest.split_at(rest.len().saturating_sub(self.tail_limit));
        let pushed_out = (self.tail.len() + kept.len()).saturating_sub(self.tail_limit);
        self.tail.drain(..pushed_out);
        self.tail.extend(kept);
        self.dropped = self.dropped.saturating_add((skipped.len() + pushed_out) as u64);
    }

    /// How many bytes are kept, which is never more than the limit.
    pub fn kept(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The text, with U+FFFD where the bytes aren't UTF-8. A character that the cut in the middle went
    /// through is left out, as it was whole in the stream.
    ///
    /// U+FFFD takes three bytes for as little as one that it stands for, so text can be too long where
    /// the bytes weren't. Then more of the middle is left out.
    pub fn into_text(self) -> BoundedText {
        let Self { mut head, head_limit, tail, tail_limit, dropped } = self;
        let mut tail = Vec::from(tail);
        if dropped == 0 {
            head.append(&mut tail);
            let text = lossy(head);
            if text.len() <= head_limit + tail_limit {
                return BoundedText { text, truncated: false };
            }
            let text = [start_of(&text, head_limit), end_of(&text, tail_limit)].concat();
            return BoundedText { text, truncated: true };
        }
        head.truncate(head.len() - cut_character_at_end(&head));
        let continued = tail.iter().take(LONGEST_CHARACTER - 1).take_while(|byte| is_continuation(**byte));
        let start = continued.count();
        let mut text = lossy(head);
        text.truncate(start_of(&text, head_limit).len());
        text.push_str(end_of(&String::from_utf8_lossy(&tail[start..]), tail_limit));
        BoundedText { text, truncated: true }
    }
}

/// As many whole characters from the start as `limit` bytes have room for.
fn start_of(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

/// The same from the end.
fn end_of(text: &str, limit: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(limit))..]
}

/// In bytes of UTF-8.
const LONGEST_CHARACTER: usize = 4;

fn is_continuation(byte: u8) -> bool {
    byte & 0b1100_0000 == 0b1000_0000
}

/// How many bytes at the end are the start of a character whose rest is missing.
fn cut_character_at_end(bytes: &[u8]) -> usize {
    let end = &bytes[bytes.len().saturating_sub(LONGEST_CHARACTER - 1)..];
    let Some(start) = end.iter().rposition(|byte| !is_continuation(*byte)) else { return 0 };
    match std::str::from_utf8(&end[start..]) {
        Err(error) if error.valid_up_to() == 0 && error.error_len().is_none() => end.len() - start,
        _ => 0,
    }
}

fn lossy(bytes: Vec<u8>) -> String {
    match String::from_utf8_lossy(&bytes) {
        Cow::Owned(text) => text,
        // It was valid as it is, so its bytes are the text.
        Cow::Borrowed(_) => String::from_utf8(bytes).unwrap_or_default(),
    }
}

#[cfg(test)]
#[path = "result_tests.rs"]
mod tests;
