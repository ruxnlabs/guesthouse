// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Agent-side idle watcher ported from Linux `idle-watch`: checks running machines periodically,
//! requires two consecutive quiet readings, respects manual Resume grace periods and active
//! remote viewers, and tightens to auto-pause on battery / Low Power Mode when Travel Mode is on.

use super::shutdown::By;
use super::{Agent, Status, lock};
use crate::idle;
use crate::state::{self, Event};
use crate::store::{self, IdleAction};
use guesthouse_idle_core::{Limits, Verdict, judge};
use std::thread;
use std::time::{Duration, Instant};

/// How often each running machine with an active idle policy is sampled.
pub(super) const WATCH_INTERVAL: Duration = Duration::from_secs(60);
/// Consecutive quiet readings required before acting so a brief lull never pauses a busy guest.
const QUIET_TICKS_REQUIRED: u32 = 2;

/// Per-slot consecutive-idle tracker, matching Linux's `WatchTracker`.
#[derive(Debug, Default, Clone)]
pub(super) struct IdleWatchSlot {
    last_check: Option<Instant>,
    checking: bool,
    quiet_ticks: u32,
    /// When the machine was last paused or resumed; a resumed guest gets a full `idle_minutes`
    /// grace period before it can be auto-paused again.
    held_at: Option<Instant>,
}

impl IdleWatchSlot {
    pub(super) fn reset(&mut self) {
        self.quiet_ticks = 0;
        self.checking = false;
    }

    pub(super) fn record_held(&mut self, now: Instant) {
        self.quiet_ticks = 0;
        self.held_at = Some(now);
    }

    fn just_went_on(&self, now: Instant, limit: Duration) -> bool {
        self.held_at.is_some_and(|held| now.saturating_duration_since(held) < limit)
    }

    fn due(&mut self, now: Instant, interval: Duration) -> bool {
        if self.checking {
            return false;
        }
        if self.last_check.is_some_and(|last| now.saturating_duration_since(last) < interval) {
            return false;
        }
        self.last_check = Some(now);
        self.checking = true;
        true
    }

    fn step(&mut self, verdict: &Verdict, action: IdleAction) -> Option<IdleAction> {
        self.checking = false;
        if action == IdleAction::Off {
            self.quiet_ticks = 0;
            return None;
        }
        match verdict {
            Verdict::Idle => {
                self.quiet_ticks += 1;
                if self.quiet_ticks >= QUIET_TICKS_REQUIRED {
                    self.quiet_ticks = 0;
                    Some(action)
                } else {
                    None
                }
            }
            Verdict::Busy(_) | Verdict::CannotTell(_) => {
                self.quiet_ticks = 0;
                None
            }
        }
    }
}

/// Computes the effective `(IdleAction, idle_minutes)` given machine settings and host power state.
pub(super) fn effective_policy(
    idle_action: IdleAction,
    idle_minutes: u32,
    travel_mode: bool,
    travel_idle_minutes: u32,
    travel_power_active: bool,
) -> (IdleAction, u32) {
    if travel_mode && travel_power_active {
        match idle_action {
            IdleAction::Off => (IdleAction::Pause, travel_idle_minutes),
            other => (other, idle_minutes.min(travel_idle_minutes)),
        }
    } else {
        (idle_action, idle_minutes)
    }
}

impl Agent {
    /// Checks running machines for scheduled idle-watch sampling. Called once a second from
    /// `Agent::check_for_wake()` and directly with a fake clock in tests.
    pub(super) fn tick_idle_watch(&self, now: Instant) {
        let interval = self.shared.idle_watch_interval;
        let candidates: Vec<(String, u64, u64)> = {
            let mut slots = lock(&self.shared.slots);
            let mut out = Vec::new();
            for (id, slot) in slots.iter_mut() {
                if slot.status() == Status::Paused {
                    slot.idle_watch.record_held(now);
                    continue;
                }
                if slot.status() != Status::Running
                    || slot.resume_pending
                    || slot.install.is_running()
                    || slot.snapshotting
                {
                    slot.idle_watch.reset();
                    continue;
                }
                if slot.idle_watch.due(now, interval) {
                    out.push((id.clone(), slot.run, slot.ticket));
                }
            }
            out
        };

        let travel_power_active = self.is_travel_power_active();
        for (id, run, ticket) in candidates {
            let Ok(machine) = store::find(&self.shared.config.machines, &id) else {
                self.finish_idle_watch_noop(&id, run);
                continue;
            };
            let (action, minutes) = effective_policy(
                machine.idle_action,
                machine.idle_minutes,
                machine.travel_mode,
                machine.travel_idle_minutes,
                travel_power_active,
            );
            if action == IdleAction::Off {
                self.finish_idle_watch_noop(&id, run);
                continue;
            }
            let limit = Duration::from_secs(60 * u64::from(minutes));
            let in_grace = lock(&self.shared.slots)
                .get(&id)
                .is_some_and(|slot| slot.idle_watch.just_went_on(now, limit));
            if in_grace {
                self.finish_idle_watch_noop(&id, run);
                continue;
            }
            let agent = self.clone();
            thread::spawn(move || agent.sample_and_act_idle(&id, run, ticket, action, minutes));
        }
    }

    fn finish_idle_watch_noop(&self, id: &str, run: u64) {
        if let Some(slot) = lock(&self.shared.slots).get_mut(id).filter(|s| s.run == run) {
            slot.idle_watch.reset();
        }
    }

    fn sample_and_act_idle(&self, id: &str, run: u64, ticket: u64, action: IdleAction, minutes: u32) {
        if self.has_remote_viewer(id) {
            self.finish_idle_watch_noop(id, run);
            return;
        }
        let reading = match idle::read_idle(&self.shared.config.machines, id, self.shared.rest_cpu_window) {
            Ok((_, reading)) => reading,
            Err(_) => {
                self.finish_idle_watch_noop(id, run);
                return;
            }
        };
        let limits = Limits::new(u64::from(minutes));
        let verdict = judge(&reading, &limits);

        let committed = {
            let mut slots = lock(&self.shared.slots);
            let Some(slot) = slots.get_mut(id) else { return };
            let still_eligible = slot.run == run
                && slot.ticket == ticket
                && slot.status() == Status::Running
                && !slot.resume_pending
                && !slot.install.is_running()
                && !slot.snapshotting;
            if !still_eligible {
                slot.idle_watch.reset();
                None
            } else if let Some(fired) = slot.idle_watch.step(&verdict, action) {
                let event = match fired {
                    IdleAction::Pause => Event::Pause,
                    IdleAction::Shutdown => Event::ShutDown,
                    IdleAction::Off => unreachable!(),
                };
                match state::next(&slot.status(), &event) {
                    Ok(new) if new != slot.status() => {
                        slot.ticket += 1;
                        slot.resume_pending = false;
                        if fired == IdleAction::Shutdown {
                            slot.again = None;
                        }
                        self.set(id, slot, new);
                        Some((slot.ticket, fired))
                    }
                    _ => None,
                }
            } else {
                None
            }
        };

        match committed {
            Some((new_ticket, IdleAction::Pause)) => {
                eprintln!("guesthouse-agent: {id}: paused because it was idle");
                self.tell(id, new_ticket, "stop");
            }
            Some((new_ticket, IdleAction::Shutdown)) => {
                eprintln!("guesthouse-agent: {id}: asking to shut down because it was idle");
                self.begin_power_off(id, new_ticket, false, By::Button);
            }
            Some((_, IdleAction::Off)) | None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::PID_FILE;
    use crate::agent::pause::tests::config;
    use crate::process;
    use guesthouse_idle_core::Busy;
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc::{self, Receiver};

    const WAIT: Duration = Duration::from_secs(5);
    const NOTHING_POWER: &str = "DISPLAY:\nNone.\n\nSYSTEM:\nNone.\n\nAWAYMODE:\nNone.\n\nEXECUTION:\nNone.\n\nPERFBOOST:\nNone.\n\nACTIVELOCKSCREEN:\nNone.\n";

    #[test]
    fn tracker_requires_two_consecutive_idle_readings_and_respects_grace() {
        let mut tracker = IdleWatchSlot::default();
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::Busy(vec![Busy::RemoteSessions(1)]), IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::CannotTell(vec!["quiet".into()]), IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), Some(IdleAction::Pause));
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), None);

        let t0 = Instant::now();
        assert!(!tracker.just_went_on(t0, Duration::from_secs(600)));
        tracker.record_held(t0);
        assert!(tracker.just_went_on(t0 + Duration::from_secs(300), Duration::from_secs(600)));
        assert!(!tracker.just_went_on(t0 + Duration::from_secs(600), Duration::from_secs(600)));
    }

    #[test]
    fn travel_mode_tightens_policy_only_when_on_battery_or_low_power() {
        assert_eq!(effective_policy(IdleAction::Off, 30, true, 10, false), (IdleAction::Off, 30));
        assert_eq!(effective_policy(IdleAction::Off, 30, true, 10, true), (IdleAction::Pause, 10));
        assert_eq!(effective_policy(IdleAction::Shutdown, 30, true, 10, true), (IdleAction::Shutdown, 10));
        assert_eq!(effective_policy(IdleAction::Pause, 5, true, 10, true), (IdleAction::Pause, 5));
        assert_eq!(effective_policy(IdleAction::Off, 30, false, 10, true), (IdleAction::Off, 30));
    }

    fn setup_idle_rig(
        settings: Value,
        guest_replies: Vec<Value>,
    ) -> (tempfile::TempDir, Agent, Receiver<String>, std::process::Child) {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let folder = machines.join("win");
        let run = store::run_folder(&machines, "win");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();

        let sleeper = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = process::identify(sleeper.id() as i32).unwrap();

        let vmm_listener = UnixListener::bind(run.join(crate::vmm::NATIVE_CONTROL_SOCKET)).unwrap();
        let (vmm_tx, vmm_rx) = mpsc::channel();
        thread::spawn(move || {
            for stream in vmm_listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let op = req["op"].as_str().unwrap_or_default().to_owned();
                let reply = if op == "status" { r#"{"ok":true,"running":true}"# } else { r#"{"ok":true}"# };
                let _ = writeln!(stream, "{reply}");
                if op != "status" {
                    let _ = vmm_tx.send(op);
                }
            }
        });

        let guest_listener = UnixListener::bind(run.join("agent.sock")).unwrap();
        thread::spawn(move || {
            for reply in guest_replies {
                let Ok((mut stream, _)) = guest_listener.accept() else { return };
                let mut line = String::new();
                let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
                let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                let mut resp = reply;
                if let Some(sid) = req.get("sync_id") {
                    resp["sync_id"] = sid.clone();
                }
                let _ = writeln!(stream, "{resp}");
            }
        });

        let agent = Agent::with_idle_watch_options(
            config(machines),
            Duration::from_millis(20),
            Duration::from_millis(10),
        );
        process::write_file(&run.join(PID_FILE), &pid).unwrap();
        {
            let mut slots = lock(&agent.shared.slots);
            let slot = slots.entry("win".into()).or_default();
            slot.status = Some(Status::Running);
            slot.pid = Some(pid);
        }
        (dir, agent, vmm_rx, sleeper)
    }

    fn quiet_guest() -> Value {
        json!({
            "ok": true,
            "input_seconds": 3600,
            "sessions": "0|0|services\n1|0|console\n",
            "power": NOTHING_POWER,
            "network_bytes": 1000
        })
    }

    fn wait_idle_check_done(agent: &Agent) {
        let deadline = Instant::now() + WAIT;
        while lock(&agent.shared.slots)["win"].idle_watch.checking && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn idle_watch_pauses_after_two_consecutive_quiet_samples() {
        let settings = json!({
            "name": "Windows 11",
            "kind": "windows",
            "cores": 4,
            "memory_mb": 4096,
            "disk": "win.img",
            "idle_action": "pause",
            "idle_minutes": 15,
        });
        let (_dir, agent, vmm, mut sleeper) = setup_idle_rig(settings, vec![quiet_guest(), quiet_guest()]);
        let t0 = Instant::now();
        // First quiet reading records tick 1 without pausing yet.
        agent.tick_idle_watch(t0);
        wait_idle_check_done(&agent);
        assert_eq!(lock(&agent.shared.slots)["win"].status(), Status::Running);

        // Second quiet reading pauses the VM.
        agent.tick_idle_watch(t0 + Duration::from_millis(30));
        assert_eq!(vmm.recv_timeout(WAIT).unwrap(), "stop");
        let _ = sleeper.kill();
        let _ = sleeper.wait();
    }

    #[test]
    fn travel_mode_auto_pauses_on_battery_even_when_ac_idle_action_is_off() {
        let settings = json!({
            "name": "Windows 11",
            "kind": "windows",
            "cores": 4,
            "memory_mb": 4096,
            "disk": "win.img",
            "idle_action": "off",
            "travel_mode": true,
            "travel_idle_minutes": 10,
        });
        let (_dir, agent, vmm, mut sleeper) = setup_idle_rig(settings, vec![quiet_guest(), quiet_guest()]);
        agent.set_host_power_source(true, false, 65, false);

        let t0 = Instant::now();
        agent.tick_idle_watch(t0);
        wait_idle_check_done(&agent);
        assert_eq!(lock(&agent.shared.slots)["win"].status(), Status::Running);

        agent.tick_idle_watch(t0 + Duration::from_millis(30));
        assert_eq!(vmm.recv_timeout(WAIT).unwrap(), "stop");
        let _ = sleeper.kill();
        let _ = sleeper.wait();
    }
}
