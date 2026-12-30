//! Sealed `gh-agent-2` exchange on the guest side: proof reply, header verification before
//! claiming a request slot, piecewise script reading, and sealing the answer.

use super::Token;
use super::door::{ANSWER_TIME, CLOSE_TIME, Counted, Place, Timed};
use guesthouse_agent_link_core::{
    GuestSession, MAX_ANSWER_BYTES, MAX_SCRIPT_BYTES, Sealer, WORD_FAILED, WORD_RUN, WORD_SAID, truncate_utf8,
};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Instant;

/// A verified `gh-agent-2` request waiting for its turn in PowerShell. Intentionally lacks `Debug`
/// so the token snapshot, script and one-use answer sealer are never logged.
pub(super) struct SealedRequest {
    pub(super) token: String,
    pub(super) script: String,
    pub(super) answer: Sealer,
    pub(super) counted: Counted,
}

/// Finishes a `gh-agent-2` handshake and reads the `run` frame under `timed`.
///
/// The caller stays among the waiting slots until the `run` frame header is authenticated and
/// within bounds, and only then moves to a counted request slot so silent callers cannot evict a
/// verified upload and the agent will not exit mid-receive.
pub(super) fn receive(
    timed: &mut Timed<'_>,
    token: &Token,
    host_line: &[u8],
    place: Place,
    nonce: fn() -> Option<String>,
) -> Option<SealedRequest> {
    let snapshot = token.now();
    let guest_nonce = nonce()?;
    let (line2, session) = GuestSession::start(snapshot.as_bytes(), host_line, &guest_nonce).ok()?;
    timed.write_all(line2.as_bytes()).ok()?;
    let (run_opener, answer) = session.into_parts();
    let head = run_opener.read_head(timed, &[WORD_RUN], MAX_SCRIPT_BYTES).ok()?;
    let counted = place.into_counted()?;
    let frame = head.read_body(timed).ok()?;
    let script = String::from_utf8(frame.body).ok()?;
    Some(SealedRequest { token: snapshot, script, answer, counted })
}

/// Seals and sends either `said` (truncated to 4 MiB on a UTF-8 boundary) or `failed` (empty),
/// then shuts down writes and waits briefly for the caller to close.
pub(super) fn send_answer(stream: &TcpStream, answer: Sealer, said: Option<&str>) -> io::Result<()> {
    let mut out = Timed { stream, until: Instant::now() + ANSWER_TIME };
    let sealed = match said {
        Some(text) => answer.seal_to(&mut out, WORD_SAID, truncate_utf8(text, MAX_ANSWER_BYTES).as_bytes()),
        None => answer.seal_to(&mut out, WORD_FAILED, b""),
    };
    if let Err(error) = sealed {
        return Err(io::Error::other(error));
    }
    let _ = stream.shutdown(Shutdown::Write);
    let mut rest = Timed { stream, until: Instant::now() + CLOSE_TIME };
    let mut piece = [0u8; 1024];
    while rest.read(&mut piece)? > 0 {}
    Ok(())
}
