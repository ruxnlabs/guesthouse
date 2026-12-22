// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The guest's helper powers its machine off or restarts it.

use super::{Bounded, LINUX_POWER_HELPER, WINDOWS_POWER_HELPER, socket_path};
use serde_json::{Value, json};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// What the guest is asked to do with itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestPower {
    Off,
    Reboot,
}

impl GuestPower {
    fn word(self) -> &'static str {
        match self {
            GuestPower::Off => "off",
            GuestPower::Reboot => "reboot",
        }
    }
}

/// How the guest's helper took a `power` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerAsk {
    /// The helper answered ok; it acts about a second later.
    Taken,
    /// The helper answered with an error, given as it said it.
    Refused(String),
    /// The helper's `hello` said a version before the one that has `power`; nothing was asked.
    TooOld { version: u64 },
    /// No port, the port busy, or no answer in time.
    Absent,
}

/// Whether a helper of this guest kind and version takes `power`. A guest kind this Mac does not
/// know is asked, and says itself whether it can.
pub fn takes_power(guest: &str, version: u64) -> bool {
    match guest {
        "linux" => version >= LINUX_POWER_HELPER,
        "windows" => version >= WINDOWS_POWER_HELPER,
        _ => true,
    }
}

/// Asks machine `id`'s guest to power off or restart itself, the way its own system does it, so
/// no desktop asks first. Never takes longer than `wait` in all (connect, `hello` and the
/// request), holds nothing of the agent's, and may be called from any thread.
pub fn ask_power(machines: &Path, id: &str, what: GuestPower, wait: Duration) -> PowerAsk {
    let deadline = Instant::now() + wait;
    let socket = socket_path(machines, id);
    let Ok(stream) = UnixStream::connect(&socket) else {
        return PowerAsk::Absent;
    };
    let mut port = Bounded { stream, deadline, got: Vec::new() };
    let Some((guest, version)) = port.hello() else {
        return PowerAsk::Absent;
    };
    if !takes_power(&guest, version) {
        return PowerAsk::TooOld { version };
    }
    if !port.send(&json!({ "op": "power", "what": what.word() })) {
        return PowerAsk::Absent;
    }
    // A `hello` that timed out for somebody earlier may still be answered here, and that is ok too.
    let mut lines = 0..Bounded::MAX_STALE_LINES;
    let reply = loop {
        match lines.next().and_then(|_| port.line()) {
            Some(line) if line.get("guest").is_some() => {}
            Some(line) => break line,
            None => return PowerAsk::Absent,
        }
    };
    match reply.get("ok").and_then(Value::as_bool) {
        Some(true) => PowerAsk::Taken,
        Some(false) => PowerAsk::Refused(
            reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("The guest's helper refused the request.")
                .to_owned(),
        ),
        None => PowerAsk::Absent,
    }
}

/// How long a shutdown waits for the guest's helper before it presses the power button instead. A
/// guest without a helper costs a shutdown this much.
const POWER_OFF_WAIT: Duration = Duration::from_secs(2);
/// The port has one client, and a newer one puts the older off it. This long lets it finish.
const PORT_AGAIN: Duration = Duration::from_millis(150);

/// Asks the guest's helper to power the machine off, and says whether it will. The power button is
/// for when it will not: a desktop may take that as a question (Plasma shows its logout screen, and
/// passes over a second press), and then the machine runs on until somebody answers.
///
/// It asks again only while `still` holds: the machine's next run has the same socket, and its guest
/// was not asked to go.
pub fn powers_off(machines: &Path, id: &str, still: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + POWER_OFF_WAIT;
    while socket_path(machines, id).exists() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match ask_power(machines, id, GuestPower::Off, left) {
            PowerAsk::Taken => return true,
            PowerAsk::Refused(why) => {
                let why = guesthouse_basics::text::shown_short(&why, 200);
                eprintln!("{id}: the guest's helper did not power off: {why}");
                return false;
            }
            PowerAsk::TooOld { .. } => return false,
            PowerAsk::Absent => std::thread::sleep(PORT_AGAIN.min(left)),
        }
        if !still() {
            break;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    const HELLO: &str = "{\"ok\":true,\"guest\":\"linux\",\"version\":7}\n";
    const OK: &str = "{\"ok\":true}\n";
    const NO: &str = "{\"ok\":false,\"error\":\"An update is running.\"}\n";

    /// Serves one client after the other: each gets these answers to its lines, then is put off.
    /// Gives back what `ask` made of them, and how many clients there were.
    fn with_helper(clients: Vec<Vec<&'static str>>, ask: impl Fn(&Path) -> bool) -> (bool, usize) {
        let dir = tempfile::tempdir().unwrap();
        let machines = dir.path().join("Machines");
        let socket = socket_path(&machines, "test");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let served = count.clone();
        // Not waited for: a client that never comes would hold a failing test up for ever.
        thread::spawn(move || {
            for answers in clients {
                let (port, _) = listener.accept().unwrap();
                served.fetch_add(1, Ordering::SeqCst);
                let mut lines = BufReader::new(&port).lines();
                for answer in answers {
                    if lines.next().is_none() || (&port).write_all(answer.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });
        let said = ask(&machines);
        (said, count.load(Ordering::SeqCst))
    }

    fn asked(clients: Vec<Vec<&'static str>>) -> bool {
        with_helper(clients, |machines| powers_off(machines, "test", || true)).0
    }

    #[test]
    fn a_request_put_off_the_port_is_made_again() {
        assert!(asked(vec![vec![], vec![HELLO], vec![HELLO, OK]]));
    }

    #[test]
    fn a_machine_that_started_anew_is_not_asked_in_place_of_the_one_that_was() {
        let clients = vec![vec![HELLO], vec![HELLO, OK]];
        assert_eq!(with_helper(clients, |machines| powers_off(machines, "test", || false)), (false, 1));
    }

    #[test]
    fn a_refusal_stands_also_behind_a_late_hello() {
        assert!(!asked(vec![vec![HELLO, NO]]));
        let late: &str = Box::leak(format!("{HELLO}{HELLO}").into_boxed_str());
        assert!(!asked(vec![vec![late, NO]]));
        assert!(asked(vec![vec![late, OK]]));
    }

    #[test]
    fn a_guest_without_a_helper_is_not_waited_for_longer_than_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let machines = dir.path().join("Machines");
        let began = Instant::now();
        assert!(!powers_off(&machines, "test", || true));
        assert!(began.elapsed() < Duration::from_millis(500), "no port at all");

        let socket = socket_path(&machines, "test");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let _silent = UnixListener::bind(&socket).unwrap();
        assert!(!powers_off(&machines, "test", || true));
        assert!(began.elapsed() < POWER_OFF_WAIT * 2);
    }
}
