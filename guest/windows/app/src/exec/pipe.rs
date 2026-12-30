//! The agent's end of the private pipe to a command's worker, and the check that nobody else is at the
//! other one. What goes over it is in [`frames`](super::frames).

use super::command::pipe_name;
use super::frames::{Frames, STREAM};
use crate::broker::lines::Source;
use crate::broker::link::Wire;
use crate::broker::windows::pipe::Pipe;
use crate::broker::windows::sys::Event;
use crate::broker::windows::who::Token;
use crate::viewer::windows::nonce;
use guesthouse_guest_exec::{Frame, FrameType, encode_frame};
use std::io::{Error, ErrorKind, Result};
use std::time::Instant;

/// Who the worker is, by what Windows says of a pipe's client.
pub struct Expected<'a> {
    pub process: u32,
    pub session: u32,
    /// The SID of its user.
    pub account: &'a str,
}

pub struct PrivatePipe {
    pub name: String,
    pipe: Pipe,
    /// Ends the wait for a client.
    closed: Event,
}

impl PrivatePipe {
    /// Makes a pipe that nobody can know the name of, for one client, which only this user may be.
    pub fn new(account: &str) -> Result<Self> {
        let nonce = nonce().ok_or_else(|| Error::other("Windows gave no random number"))?;
        let name = pipe_name(&nonce);
        let pipe = Pipe::create_only(&name, &rules(account))?;
        Ok(Self { name, pipe, closed: Event::new()? })
    }

    /// Waits for the client and for its first word, and checks who it is. After an error the pipe is only
    /// good to be closed.
    ///
    /// Any program of the same user could have been faster than the worker. The process's number tells
    /// them apart, which is no other's as long as the agent has the worker's handle.
    pub fn accept(&self, frames: &mut Frames, expected: &Expected<'_>) -> Result<()> {
        let is_other =
            |what: &str| Error::new(ErrorKind::PermissionDenied, format!("another {what} connected"));
        if !self.pipe.wait_for_client(&self.closed)? {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        if self.pipe.client_process()? != expected.process {
            return Err(is_other("process"));
        }
        if self.pipe.client_session()? != expected.session {
            return Err(is_other("session's process"));
        }
        let first = self.next(frames)?;
        if first.is_none_or(|frame| frame.kind != FrameType::Hello) {
            return Err(ErrorKind::InvalidData.into());
        }
        if Token::of_client(&self.pipe)?.account()? != expected.account {
            return Err(is_other("user's process"));
        }
        Ok(())
    }

    /// The worker's next frame, or `None` once it closed its end.
    pub fn next(&self, frames: &mut Frames) -> Result<Option<Frame>> {
        frames.next(|buffer| self.pipe.read(buffer, None))
    }

    pub fn send(&self, kind: FrameType, payload: &[u8], until: Instant) -> Result<()> {
        let bytes = encode_frame(kind, STREAM, payload).map_err(Error::other)?;
        let mut left = &bytes[..];
        while !left.is_empty() {
            let written = self.pipe.write(left, until)?;
            left = &left[written..];
        }
        Ok(())
    }

    /// Ends every call on it, and all later ones.
    pub fn close(&self) {
        self.closed.set();
        self.pipe.close();
    }
}

/// SYSTEM, whose pipe it is, and the one user. The user may read and write, and not make an instance of
/// the pipe, as with the session broker's.
fn rules(account: &str) -> String {
    format!("O:SYG:SYD:P(A;;GA;;;SY)(A;;0x12008b;;;{account})")
}
