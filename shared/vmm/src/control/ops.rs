// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! JSON-RPC dispatcher of the control server.

use serde_json::{Value, json};

use super::input::{parse_gamepad_state, parse_send_input_events};
use crate::os::OwnedObject;
use crate::traits::VmControlTarget;

fn ok_or_err(res: Result<(), String>) -> (Value, bool) {
    match res {
        Ok(()) => (json!({"ok": true}), false),
        Err(err) => (json!({"ok": false, "error": err}), false),
    }
}

/// Dispatch one parsed JSON-RPC object against `target`. Returns `(reply_json, invoke_quit_after_reply)`.
pub fn dispatch_rpc(req: &Value, target: &dyn VmControlTarget) -> (Value, bool) {
    dispatch_rpc_with_fd(req, None, target)
}

/// Only keep a descriptor in the worker queue if the operation will take it.
pub(super) fn takes_fd(req: &Value) -> bool {
    req["use_fd"] == true
        && (req["op"] == "disc_change" || (cfg!(target_os = "linux") && req["op"] == "usb_attach"))
}

/// Dispatch one parsed JSON-RPC object with an optional accompanying `SCM_RIGHTS` descriptor.
pub fn dispatch_rpc_with_fd(
    req: &Value,
    attached_fd: Option<OwnedObject>,
    target: &dyn VmControlTarget,
) -> (Value, bool) {
    let Some(op) = req["op"].as_str() else {
        drop(attached_fd);
        return (json!({"ok": false, "error": "missing 'op' field"}), false);
    };
    if let Some(why) = target.refuses(req) {
        return (json!({"ok": false, "error": why}), false);
    }
    let attached_fd = attached_fd.filter(|_| takes_fd(req));
    if op == "disc_change" && takes_fd(req) {
        let force = req["force"].as_bool().unwrap_or(false);
        return match attached_fd {
            Some(fd) => ok_or_err(target.change_disc_fd(fd, force).map_err(|e| e.to_string())),
            None => (
                json!({"ok": false, "error": "disc_change with use_fd=true requires an SCM_RIGHTS file descriptor"}),
                false,
            ),
        };
    }

    match op {
        "status" => {
            let st = target.status();
            let mut reply = st.to_rpc_json();
            reply["cpus"] = json!(st.total_vcpus);
            reply["tso"] = json!(target.tso_enabled());
            if req["memory"] == true
                && let Some(bytes) = target.guest_ram_resident_bytes()
            {
                reply["guest_ram_resident_bytes"] = json!(bytes);
            }
            if let Some(ago) = target.last_key() {
                reply["last_key_ms"] = json!(u64::try_from(ago.as_millis()).unwrap_or(u64::MAX));
            }
            if let Some(said) = target.system_said() {
                reply["system_said"] = json!(said);
            }
            let (sandbox_state, sandbox_reasons) = target.sandbox_status();
            reply["sandbox"] = json!(sandbox_state);
            if !sandbox_reasons.is_empty() {
                reply["sandbox_reasons"] = json!(sandbox_reasons);
            }
            if let Some(err) = target.gpupv_error() {
                reply["gpupv_error"] = json!(err);
            }
            if let Some(power) = target.power_state() {
                reply["power_state"] = json!(power);
            }
            (reply, false)
        }
        "stop" => {
            let (mut reply, quit) = ok_or_err(target.stop());
            if reply["ok"] == false {
                // A disk that would not flush leaves the guest held. Said here, as whoever asked may get
                // no answer to a second question.
                reply["paused"] = json!(target.status().paused);
            }
            (reply, quit)
        }
        "cont" => ok_or_err(target.cont()),
        "powerdown" if req["force"] == true => ok_or_err(target.powerdown_by_force()),
        "powerdown" => ok_or_err(target.powerdown()),
        "reset" => ok_or_err(target.reset()),
        "quit" => (json!({"ok": true}), true),
        "send_key" => match req["qcode"].as_str() {
            Some(qcode) => ok_or_err(target.send_key(qcode)),
            None => (json!({"ok": false, "error": "missing 'qcode' field"}), false),
        },
        "send_input" => match parse_send_input_events(req) {
            Ok(events) if events.is_empty() => (json!({"ok": true}), false),
            Ok(events) => ok_or_err(target.send_input(&events)),
            Err(err) => (json!({"ok": false, "error": err}), false),
        },
        "gamepad" => match parse_gamepad_state(req) {
            Ok(state) => ok_or_err(target.send_gamepad(state)),
            Err(err) => (json!({"ok": false, "error": err}), false),
        },
        "blockstats" => (target.block_stats().to_rpc_json(), false),
        "audio_mixer" => {
            let desired = match (req.get("level"), req.get("muted")) {
                (Some(lv), Some(mu)) => {
                    match (lv.as_u64().and_then(|v| u8::try_from(v).ok()), mu.as_bool()) {
                        (Some(l), Some(m)) => Some((l, m)),
                        _ => return (json!({"ok": false, "error": "invalid level or muted value"}), false),
                    }
                }
                (None, None) => None,
                _ => {
                    return (
                        json!({"ok": false, "error": "audio_mixer requires both level and muted"}),
                        false,
                    );
                }
            };
            match target.audio_mixer(desired) {
                Ok((level, muted)) => (json!({"ok": true, "level": level, "muted": muted}), false),
                Err(err) => (json!({"ok": false, "error": err}), false),
            }
        }
        "accel_stats" => (target.accel_stats().to_rpc_json(), false),
        "vcpus" => match target.vcpu_threads() {
            Ok(threads) => {
                let vcpus: Vec<Value> = threads
                    .iter()
                    .enumerate()
                    .map(|(index, thread)| json!({"index": index, "thread_id": thread}))
                    .collect();
                (json!({"ok": true, "vcpus": vcpus}), false)
            }
            Err(err) => (json!({"ok": false, "error": err}), false),
        },
        "disc_change" => {
            ok_or_err(target.change_disc(req["path"].as_str(), req["force"].as_bool().unwrap_or(false)))
        }
        "disc_eject" => ok_or_err(target.eject_disc()),
        "screendump" => match req["path"].as_str().map(|path| target.screendump(path)) {
            Some(Ok((width, height))) => (json!({"ok": true, "width": width, "height": height}), false),
            Some(Err(err)) => (json!({"ok": false, "error": err}), false),
            None => (json!({"ok": false, "error": "missing 'path' field"}), false),
        },
        "usb_list" => (json!({"ok": true, "devices": target.usb_list()}), false),
        "usb_attach" => {
            let Some(device_id) = req["device_id"].as_str() else {
                return (json!({"ok": false, "error": "missing 'device_id' field"}), false);
            };
            let (Some(vid), Some(pid)) = (
                req["vendor_id"].as_u64().and_then(|v| u16::try_from(v).ok()),
                req["product_id"].as_u64().and_then(|v| u16::try_from(v).ok()),
            ) else {
                return (json!({"ok": false, "error": "invalid 'vendor_id' or 'product_id'"}), false);
            };
            #[cfg(target_os = "linux")]
            match attached_fd {
                Some(device) => ok_or_err(target.usb_attach(device_id, vid, pid, device)),
                None => ok_or_err(Err("usb_attach requires the open USB device via SCM_RIGHTS".into())),
            }
            #[cfg(not(target_os = "linux"))]
            ok_or_err(target.usb_attach(device_id, vid, pid))
        }
        "usb_detach" => match req["device_id"].as_str() {
            Some(device_id) => ok_or_err(target.usb_detach(device_id)),
            None => (json!({"ok": false, "error": "missing 'device_id' field"}), false),
        },
        "power_state" => {
            let mut next = target.power_state().unwrap_or_default();
            if let Some(v) = req.get("ac_online") {
                let Some(b) = v.as_bool() else {
                    return (json!({"ok": false, "error": "invalid 'ac_online' field"}), false);
                };
                next.ac_online = b;
            }
            if let Some(v) = req.get("battery_present") {
                let Some(b) = v.as_bool() else {
                    return (json!({"ok": false, "error": "invalid 'battery_present' field"}), false);
                };
                next.battery_present = b;
            }
            if let Some(v) = req.get("battery_percent") {
                let Some(pct) = v.as_u64().filter(|&n| n <= 100).map(|n| n as u8) else {
                    return (
                        json!({"ok": false, "error": "invalid 'battery_percent' field (expected integer 0..=100)"}),
                        false,
                    );
                };
                next.battery_percent = pct;
            }
            if let Some(v) = req.get("charging") {
                let Some(b) = v.as_bool() else {
                    return (json!({"ok": false, "error": "invalid 'charging' field"}), false);
                };
                next.charging = b;
            }
            if let Some(v) = req.get("critical") {
                let Some(b) = v.as_bool() else {
                    return (json!({"ok": false, "error": "invalid 'critical' field"}), false);
                };
                next.critical = b;
            }
            match target.set_power_state(next) {
                Ok(updated) => (json!({"ok": true, "power_state": updated}), false),
                Err(err) => (json!({"ok": false, "error": err}), false),
            }
        }
        other => (json!({"ok": false, "error": format!("unknown op: {other}")}), false),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::traits::{AccelStats, BlockStats, PowerState, VmStatus};

    struct MockTarget {
        power: Option<Mutex<PowerState>>,
        gamepads: Mutex<Vec<crate::traits::VmmGamepadState>>,
    }

    impl MockTarget {
        fn new(power: Option<PowerState>) -> Self {
            Self { power: power.map(Mutex::new), gamepads: Mutex::new(Vec::new()) }
        }
    }

    impl VmControlTarget for MockTarget {
        fn status(&self) -> VmStatus {
            VmStatus { running: true, paused: false, online_vcpus: 2, total_vcpus: 2, exit_reason: None }
        }
        fn stop(&self) -> Result<(), String> {
            Ok(())
        }
        fn cont(&self) -> Result<(), String> {
            Ok(())
        }
        fn powerdown(&self) -> Result<(), String> {
            Ok(())
        }
        fn reset(&self) -> Result<(), String> {
            Ok(())
        }
        fn quit(&self) {}
        fn send_key(&self, _qcode: &str) -> Result<(), String> {
            Ok(())
        }
        fn send_gamepad(&self, state: crate::traits::VmmGamepadState) -> Result<(), String> {
            self.gamepads.lock().unwrap().push(state);
            Ok(())
        }
        fn block_stats(&self) -> BlockStats {
            BlockStats::default()
        }
        fn audio_mixer(&self, _desired: Option<(u8, bool)>) -> Result<(u8, bool), String> {
            Ok((255, false))
        }
        fn accel_stats(&self) -> AccelStats {
            AccelStats::default()
        }
        fn power_state(&self) -> Option<PowerState> {
            self.power.as_ref().map(|m| *m.lock().unwrap())
        }
        fn set_power_state(&self, mut state: PowerState) -> Result<PowerState, String> {
            let Some(ref m) = self.power else {
                return Err("power_state is not supported".to_owned());
            };
            state.battery_percent = state.battery_percent.min(100);
            if !state.battery_present {
                state.battery_percent = 100;
                state.charging = false;
                state.critical = false;
            }
            let mut guard = m.lock().unwrap();
            *guard = state;
            Ok(state)
        }
    }

    #[test]
    fn power_state_rpc_validates_partial_updates_and_status_inclusion() {
        let unsupported = MockTarget::new(None);
        let (st_no_power, quit) = dispatch_rpc(&json!({"op": "status"}), &unsupported);
        assert!(!quit);
        assert_eq!(st_no_power["ok"], true);
        assert!(st_no_power.get("power_state").is_none());

        let (err_reply, _) = dispatch_rpc(&json!({"op": "power_state", "ac_online": false}), &unsupported);
        assert_eq!(err_reply["ok"], false);

        let target = MockTarget::new(Some(PowerState::default()));
        let (st, _) = dispatch_rpc(&json!({"op": "status"}), &target);
        assert_eq!(st["ok"], true);
        assert_eq!(st["power_state"], json!(PowerState::default()));

        // Partial update overrides only specified fields.
        let (rep, quit) = dispatch_rpc(
            &json!({"op": "power_state", "ac_online": false, "battery_present": true, "battery_percent": 65}),
            &target,
        );
        assert!(!quit);
        assert_eq!(rep["ok"], true);
        assert_eq!(
            rep["power_state"],
            json!({
                "ac_online": false,
                "battery_present": true,
                "battery_percent": 65,
                "charging": false,
                "critical": false
            })
        );

        // Second partial update preserves prior fields (ac_online=false, battery_present=true, battery_percent=65).
        let (rep2, _) = dispatch_rpc(&json!({"op": "power_state", "critical": true}), &target);
        assert_eq!(rep2["ok"], true);
        assert_eq!(rep2["power_state"]["battery_percent"], 65);
        assert_eq!(rep2["power_state"]["ac_online"], false);
        assert_eq!(rep2["power_state"]["critical"], true);

        // Status reflects updated power_state.
        let (st2, _) = dispatch_rpc(&json!({"op": "status"}), &target);
        assert_eq!(st2["power_state"], rep2["power_state"]);

        // Strict validation rejects invalid types and out-of-range battery_percent.
        for bad in [
            json!({"op": "power_state", "battery_percent": 101}),
            json!({"op": "power_state", "battery_percent": -1}),
            json!({"op": "power_state", "battery_percent": 50.5}),
            json!({"op": "power_state", "battery_percent": "50"}),
            json!({"op": "power_state", "ac_online": "true"}),
            json!({"op": "power_state", "battery_present": 1}),
            json!({"op": "power_state", "charging": null}),
            json!({"op": "power_state", "critical": "false"}),
        ] {
            let (bad_rep, quit) = dispatch_rpc(&bad, &target);
            assert!(!quit);
            assert_eq!(bad_rep["ok"], false, "expected rejection for {bad}");
        }
    }

    #[test]
    fn gamepad_rpc_parses_valid_and_rejects_invalid() {
        let target = MockTarget::new(None);
        let (rep, quit) = dispatch_rpc(
            &json!({
                "op": "gamepad",
                "pad": 1,
                "connected": true,
                "buttons": 0x1055,
                "lx": -12000,
                "ly": 32767,
                "rx": 1234,
                "ry": -32768,
                "lt": 200,
                "rt": 255
            }),
            &target,
        );
        assert!(!quit);
        assert_eq!(rep["ok"], true);
        let got = target.gamepads.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0],
            crate::traits::VmmGamepadState {
                pad: 1,
                connected: true,
                buttons: 0x1055,
                lt: 200,
                rt: 255,
                lx: -12000,
                ly: 32767,
                rx: 1234,
                ry: -32768,
            }
        );
        drop(got);

        for bad in [
            json!({"op": "gamepad", "pad": 4, "connected": true}),
            json!({"op": "gamepad", "pad": -1, "connected": true}),
            json!({"op": "gamepad", "pad": 0, "connected": "yes"}),
            json!({"op": "gamepad", "pad": 0, "connected": true, "buttons": 70000}),
            json!({"op": "gamepad", "pad": 0, "connected": true, "lx": 40000}),
            json!({"op": "gamepad", "pad": 0, "connected": true, "lt": 256}),
        ] {
            let (bad_rep, quit) = dispatch_rpc(&bad, &target);
            assert!(!quit);
            assert_eq!(bad_rep["ok"], false, "expected rejection for {bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_gamepad_stays_when_only_an_earlier_connection_of_it_ends() {
        use std::io::{BufReader, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::time::Duration;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = dir.path().join("vmm.sock");
        let target = Arc::new(MockTarget::new(None));
        let vm = Arc::clone(&target) as Arc<dyn VmControlTarget>;
        let mut server = crate::control::ControlServer::start(sock.clone(), vm).unwrap();
        let ask = |client: &UnixStream, request: Value| {
            writeln!(&mut &*client, "{request}").unwrap();
            let reply = guesthouse_basics::capped_line::read_capped_line(&mut BufReader::new(client), 4096);
            assert!(reply.unwrap().unwrap().contains("\"ok\":true"));
        };
        let connect = || {
            let client = UnixStream::connect(&sock).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            client
        };
        let (first, second) = (connect(), connect());
        for client in [&first, &second] {
            ask(client, json!({"op": "gamepad", "pad": 0, "connected": true}));
        }
        drop(first);
        // The server takes the end of one connection before a later request of another.
        std::thread::sleep(Duration::from_millis(100));
        ask(&second, json!({"op": "status"}));
        assert_eq!(target.gamepads.lock().unwrap().len(), 2, "still plugged in");
        drop(second);
        server.shutdown();
        let states = target.gamepads.lock().unwrap();
        assert_eq!(states.iter().map(|s| s.connected).collect::<Vec<_>>(), [true, true, false]);
    }

    #[cfg(unix)]
    #[test]
    fn gamepad_disconnects_on_control_client_eof() {
        use std::io::{BufReader, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("gh-vmm-gp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("vmm.sock");

        let target = Arc::new(MockTarget::new(None));
        let mut srv = crate::control::ControlServer::start(
            sock.clone(),
            Arc::clone(&target) as Arc<dyn VmControlTarget>,
        )
        .unwrap();

        {
            let mut client = UnixStream::connect(&sock).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            writeln!(client, "{}", json!({"op": "gamepad", "pad": 2, "connected": true, "buttons": 1}))
                .unwrap();
            let mut reader = BufReader::new(&client);
            let line = guesthouse_basics::capped_line::read_capped_line(&mut reader, 4096).unwrap().unwrap();
            assert!(line.contains("\"ok\":true"), "unexpected reply: {line}");
        }

        // Wait briefly for server to notice client EOF and unplug pad 2.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let events = target.gamepads.lock().unwrap().clone();
            if events.len() >= 2 {
                assert_eq!(events[0].pad, 2);
                assert!(events[0].connected);
                assert_eq!(events[1].pad, 2);
                assert!(!events[1].connected);
                break;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for gamepad unplug on EOF");
            std::thread::sleep(Duration::from_millis(10));
        }

        srv.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
