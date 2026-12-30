//! `guesthouse-vm mcp-pair MACHINE [SECONDS]`: pairing for a machine's remote view with no window
//! of the app open, for `ruxn-mcp` to hand a machine to a person.
//!
//! A pairing lives in the process that opened it: the clock that closes it runs here, and so does
//! the reading of the device that comes. So this stays for as long as the pairing does. It says
//! where the pairing stands as one line of JSON whenever that changes (a `ShareInfo`: the device
//! that waits is in `pending` with its name and the six digits it shows), and takes `accept`,
//! `decline` or `close` on its input, a line each. It ends when the pairing has: a device was let
//! in or turned away, the time ran out, it was told to close, or its input ended.
//!
//! It opens pairing only for a machine whose remote view a person has switched on, and lets no
//! device in by itself: `accept` is for whoever runs this to send when a person has said so. It is for the
//! machine as it ran when pairing was opened, and ends with that run, or once MCP or the remote view is turned off.

use super::mcp_run::HeldRun;
use super::mcp_tries::NoMore;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::Machine;
use crate::remote_view;
use guesthouse_remote_view_core::share::ShareInfo;
use std::io::{self, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

const BETWEEN_LOOKS: Duration = Duration::from_millis(500);
/// No word it takes is longer; a longer line ends the reading, and the pairing with it.
const LONGEST_LINE: usize = 64;

/// What comes in on a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    Accept,
    Decline,
    Close,
}

fn asked(line: &str) -> Option<Asked> {
    match line.trim() {
        "accept" => Some(Asked::Accept),
        "decline" => Some(Asked::Decline),
        "close" => Some(Asked::Close),
        _ => None,
    }
}

/// Pairing is over: nothing is open and no device waits.
fn over(shown: &ShareInfo) -> bool {
    !shown.pairing && shown.pending.is_none()
}

/// Why the pairing can't go on, if it can't.
pub(super) fn stopped(run: &HeldRun) -> Option<String> {
    let machine = run.machine();
    match run.look() {
        Err(NoMore::Ended) => {
            Some(format!("{} was turned off, and its pairing ended with it.", machine.name))
        }
        Err(NoMore::Refused(refusal)) => Some(refusal.message),
        Ok(()) if !remote_view::allowed(run.context(), machine) => {
            Some(format!("Remote view was turned off for '{}'.", machine.name))
        }
        Ok(()) => None,
    }
}

pub(super) fn run(context: &Context, machine: &Machine, seconds: Option<u64>) -> Result<()> {
    let run = HeldRun::of(context, machine)?;
    if !remote_view::allowed(context, machine) {
        return Err(Failure(format!(
            "Remote view is off for '{}'. A person turns it on in the machine's settings.",
            machine.name
        )));
    }
    let (lines, asks) = mpsc::channel();
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        while let Ok(Some(line)) = guesthouse_basics::capped_line::read_capped_line(&mut input, LONGEST_LINE)
        {
            if let Some(asked) = asked(&line)
                && lines.send(asked).is_err()
            {
                break;
            }
        }
    });
    let mut out = io::stdout();
    let mut say = |shown: &ShareInfo| -> Result<()> {
        let line = serde_json::to_string(shown).map_err(|error| Failure(error.to_string()))?;
        writeln!(out, "{line}").and_then(|()| out.flush()).map_err(|error| Failure(error.to_string()))
    };
    let mut shown = remote_view::share(context, machine, true, true, seconds)?;
    say(&shown)?;
    loop {
        let asked = asks.recv_timeout(BETWEEN_LOOKS);
        if let Some(why) = stopped(&run) {
            if run.goes_on() {
                let _ = remote_view::pair_close(context, machine);
            }
            return Err(Failure(why));
        }
        let now = match asked {
            Ok(Asked::Accept) => remote_view::pair_accept(context, machine)?,
            Ok(Asked::Decline) => remote_view::pair_decline(context, machine)?,
            Ok(Asked::Close) | Err(RecvTimeoutError::Disconnected) => {
                let closed = remote_view::pair_close(context, machine)?;
                say(&closed)?;
                return Ok(());
            }
            Err(RecvTimeoutError::Timeout) => remote_view::info(context, machine),
        };
        if now != shown {
            say(&now)?;
            shown = now;
        }
        if over(&shown) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_remote_view_core::share::Pending;

    #[test]
    fn only_the_three_words_are_taken() {
        assert_eq!(asked(" accept\r"), Some(Asked::Accept));
        assert_eq!(asked("decline"), Some(Asked::Decline));
        assert_eq!(asked("close"), Some(Asked::Close));
        assert_eq!(asked("accept all"), None);
        assert_eq!(asked(""), None);
    }

    #[test]
    fn a_pairing_is_over_when_nothing_is_open_and_no_device_waits() {
        let mut shown = ShareInfo::off("vm");
        assert!(over(&shown));
        shown.pairing = true;
        assert!(!over(&shown));
        shown.pairing = false;
        shown.pending = Some(Pending {
            name: "phone".into(),
            fingerprint: "ab".into(),
            code: "123 456".into(),
            seconds: 60,
        });
        assert!(!over(&shown), "the host closes pairing when a device comes, and the device is its use");
    }
}
