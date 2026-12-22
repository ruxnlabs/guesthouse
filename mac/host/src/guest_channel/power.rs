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
    let Some(reply) = port.line() else {
        return PowerAsk::Absent;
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
