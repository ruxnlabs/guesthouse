// SPDX-License-Identifier: GPL-2.0-or-later
//! HVF's virtual counter stops during sleep. On the Mac the two raw clocks advance
//! together except during sleep. Their difference lets both agent servers notice
//! a wake on their existing idle ticks, even without an AppKit run loop.

use super::{Agent, Status, lock};
use crate::guest_channel;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// Leave small offsets to the guest's own time service. Allow another half second
// for uncertainty on the serial channel and still aim for less than a second.
const THRESHOLD_MS: u64 = 500;
const TIMEOUT: Duration = Duration::from_secs(2);

fn slept_ms() -> u64 {
    fn millis(clock: libc::clockid_t) -> u64 {
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: both clock ids are valid on macOS and time is writable.
        unsafe { libc::clock_gettime(clock, &raw mut time) };
        time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000
    }
    // Read uptime last so descheduling between reads can only lower this sample.
    millis(libc::CLOCK_MONOTONIC_RAW).saturating_sub(millis(libc::CLOCK_UPTIME_RAW))
}

pub(super) struct Wake(AtomicU64);

impl Wake {
    pub(super) fn new() -> Self {
        Self(AtomicU64::new(slept_ms()))
    }

    fn noticed(&self, slept: u64) -> bool {
        let previous = self.0.fetch_max(slept, Ordering::Relaxed);
        slept.saturating_sub(previous) > THRESHOLD_MS
    }
}

impl Agent {
    pub(crate) fn check_for_wake(&self) {
        if self.shared.wake.noticed(slept_ms()) {
            self.sync_clock(None);
        }
    }

    /// Check all running guests on wake, or one after an external continue.
    /// Never wait for a guest on the server thread or while holding the slots.
    pub(super) fn sync_clock(&self, machine: Option<&str>) {
        for (id, slot) in lock(&self.shared.slots).iter_mut() {
            if machine.is_some_and(|name| name != id)
                || slot.status() != Status::Running
                || slot.clock_check == Some(slot.run)
            {
                continue;
            }
            let run = slot.run;
            slot.clock_check = Some(run);
            let agent = self.clone();
            let id = id.clone();
            thread::spawn(move || {
                // Missing and busy ports are normal, as are older agents without a clock sample.
                let _ = agent.check_clock(&id, run);
                if let Some(slot) = lock(&agent.shared.slots).get_mut(&id)
                    && slot.clock_check == Some(run)
                {
                    slot.clock_check = None;
                }
            });
        }
    }

    fn check_clock(&self, id: &str, run: u64) -> Result<(), String> {
        let socket = guest_channel::socket_path(&self.shared.config.machines, id);
        let mut port = guest_channel::connect(&socket, TIMEOUT)?;
        let before = SystemTime::now();
        let reply = guest_channel::exchange(&mut port, &json!({"op":"hello","clock":true}))?;
        let Some(request) = adjustment(&reply, before, SystemTime::now()) else {
            return Ok(());
        };
        let running =
            lock(&self.shared.slots).get(id).is_some_and(|s| s.run == run && s.status() == Status::Running);
        if running {
            guest_channel::exchange(&mut port, &request)?;
        }
        Ok(())
    }
}

/// The guest sampled somewhere inside the round trip. Only step when the
/// whole interval is outside tolerance. Send a delta so time spent delivering
/// the second request does not put the guest behind again.
fn adjustment(reply: &Value, before: SystemTime, after: SystemTime) -> Option<Value> {
    let guest = reply["clock_ms"].as_u64()?;
    if after.duration_since(before).ok()? > Duration::from_millis(THRESHOLD_MS) {
        return None;
    }
    let start = before.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
    let end = after.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
    if (start.saturating_sub(THRESHOLD_MS)..=end.saturating_add(THRESHOLD_MS)).contains(&guest) {
        return None;
    }
    let delta = i64::try_from(start.midpoint(end)).ok()?.checked_sub(i64::try_from(guest).ok()?)?;
    Some(json!({"op":"adjust_clock","sample_ms":guest,"delta_ms":delta}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Config;
    use crate::guest_channel::scripts::{LINUX_AGENT_SCRIPT, WIN_AGENT_SCRIPT};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn one_check_per_wake_even_after_a_late_sample() {
        let wake = Wake(AtomicU64::new(7000));
        assert!(!wake.noticed(7001));
        assert!(wake.noticed(97001));
        assert!(!wake.noticed(97001));
        assert!(!wake.noticed(90000));
        assert!(!wake.noticed(97002));
        assert!(wake.noticed(99000));
    }

    fn at(ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(ms)
    }

    #[test]
    fn the_whole_round_trip_must_be_outside_tolerance() {
        for guest in [9500, 10020, 10540] {
            assert_eq!(adjustment(&json!({"clock_ms":guest}), at(10000), at(10040)), None);
        }
        for (guest, delta) in [(9499, 521), (10541, -521)] {
            assert_eq!(
                adjustment(&json!({"clock_ms":guest}), at(10000), at(10040)),
                Some(json!({"op":"adjust_clock","sample_ms":guest,"delta_ms":delta}))
            );
        }
        let behind = json!({"clock_ms":1000});
        assert_eq!(adjustment(&behind, at(10000), at(10501)), None);
        assert_eq!(adjustment(&behind, at(10000), at(9999)), None);
    }

    #[test]
    fn old_or_malformed_hello_never_sets_the_clock() {
        for reply in
            [json!({"guest":"linux","ok":true}), json!({"clock_ms":"wrong"}), json!({"clock_ms":u64::MAX})]
        {
            assert_eq!(adjustment(&reply, at(10000), at(10010)), None);
        }
    }

    #[test]
    fn both_guest_helpers_apply_milliseconds_and_ignore_stale_requests() {
        assert!(LINUX_AGENT_SCRIPT.contains(r#""clock_ms": time.time_ns() // 1_000_000"#));
        assert!(LINUX_AGENT_SCRIPT.contains(r#"if op == "adjust_clock":"#));
        assert!(LINUX_AGENT_SCRIPT.contains(r#"0 <= now // 1_000_000 - req["sample_ms"] <= 500"#));
        assert!(
            LINUX_AGENT_SCRIPT
                .contains(r#"time.clock_settime_ns(time.CLOCK_REALTIME, now + req["delta_ms"] * 1_000_000)"#)
        );
        assert!(WIN_AGENT_SCRIPT.contains("clock_ms = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()"));
        assert!(WIN_AGENT_SCRIPT.contains("'adjust_clock' {"));
        assert!(WIN_AGENT_SCRIPT.contains("$age -ge 0 -and $age -le 500"));
        assert!(
            WIN_AGENT_SCRIPT.contains("Set-Date -Adjust ([TimeSpan]::FromMilliseconds([long]$req.delta_ms))")
        );
    }

    #[test]
    fn continue_checks_one_running_machine_over_one_connection() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let socket = guest_channel::socket_path(&machines, "test");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(socket).unwrap();
        let agent = Agent::new(Config {
            machines,
            qemu: None,
            rmhost: None,
            pvg_host: None,
            share: None,
            vdec: None,
            install: Default::default(),
            signed: false,
            shutdown_timeout: TIMEOUT,
            second_press_after: TIMEOUT,
            start_timeout: TIMEOUT,
        });
        let ask = r#"{"v":1,"id":2,"op":"sync_clock","machine":"test"}"#;
        assert!(agent.handle(ask).contains(r#""ok":true"#));
        assert!(lock(&agent.shared.slots).is_empty());
        lock(&agent.shared.slots).entry("test".into()).or_default().status = Some(Status::Running);
        assert!(agent.handle(ask).contains(r#""ok":true"#));
        let (port, _) = listener.accept().unwrap();
        port.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut lines = BufReader::new(&port).lines();
        let mut next = || serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(next(), json!({"op":"hello","clock":true}));
        let sample = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64 - 90_000;
        writeln!(&port, "{}", json!({"ok":true,"guest":"linux","clock_ms":sample})).unwrap();
        let request = next();
        assert_eq!(request["op"], "adjust_clock");
        assert_eq!(request["sample_ms"], sample);
        assert!(request["delta_ms"].as_i64().unwrap().abs_diff(90_000) < 500);
        writeln!(&port, "{}", json!({"ok":true})).unwrap();
        assert!(lines.next().is_none());
    }
}
