// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A guest that restarts in the cases around the plain one (`agent_flow`): a disc that is still in, an
//! agent that only found the machine, and an app that quits meanwhile. `fake_vmm` stands in for
//! `guesthouse-vmm` and `fake_pvg_host` for the graphics process.
#![cfg(target_os = "macos")]

mod support;

use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_core::agent::{Agent, Config};
use guesthouse_core::process;
use guesthouse_core::protocol::{Response, ShareState};
use guesthouse_core::vmm::{NATIVE_GAVE_UP, NATIVE_RESTART_LINE, NativeControl, VmmControl};
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(15);

/// A folder with one machine, `vm`, in it.
struct Support(tempfile::TempDir);

impl Support {
    fn new(settings: serde_json::Value) -> Support {
        let support = Support(tempfile::Builder::new().prefix("ghr-").tempdir_in("/tmp").unwrap());
        fs::create_dir_all(support.machine()).unwrap();
        fs::create_dir_all(support.run()).unwrap();
        for file in ["code.fd", "vars.fd", "disk.img"] {
            fs::write(support.machine().join(file), b"").unwrap();
        }
        let mut json = serde_json::json!({"name": "vm", "kind": "windows", "cores": 2, "memory_mb": 512,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"});
        json.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
        fs::write(support.machine().join("machine.json"), json.to_string()).unwrap();
        support
    }

    fn machine(&self) -> PathBuf {
        self.0.path().join("Machines/vm")
    }

    fn run(&self) -> PathBuf {
        self.0.path().join("Run/vm")
    }

    fn config(&self) -> Config {
        Config {
            machines: self.0.path().join("Machines"),
            qemu: None,
            native_vmm: Some(support::vmm_binary(self.0.path())),
            rmhost: None,
            pvg_host: Some(support::graphics_process(self.0.path())),
            share: None,
            vdec: Some("/usr/bin/true".into()),
            install: Default::default(),
            signed: false,
            shutdown_timeout: Duration::from_secs(5),
            second_press_after: Duration::from_secs(2),
            start_timeout: Duration::from_secs(10),
        }
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.path().join(name);
        // It may be a link to a stand-in, which is not to be written over.
        let _ = fs::remove_file(&path);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn rmhost(&self) -> PathBuf {
        self.script("rmhost", r#"printf 'rmhost: remoteman host "vm" listening: 0.0.0.0:7800\tabcd1234abcd1234 (address, fingerprint), pairing off\n'
exec /bin/sleep 60"#)
    }

    /// The VMM of a machine whose agent is gone. This test is its parent, so it collects it.
    fn vmm_without_agent(&self) -> Running {
        let run = self.run();
        let log = fs::File::options().create(true).append(true).open(run.join("vmm.log")).unwrap();
        let child = Command::new(support::vmm_binary(self.0.path()))
            .args(["--disk", "disk.img", "--pid-file", "vmm.pid", "--vmm-sock", "vmm.sock"])
            .current_dir(&run)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        wait_for("the stand-in to start", || run.join("vmm.sock").exists());
        Running(child)
    }

    /// The guest restarts by itself: no one asks the agent.
    fn guest_restarts(&self) {
        NativeControl::new(self.run().join("vmm.sock")).reset().unwrap();
    }

    /// What the stand-in says it has of the Mac's USB devices.
    fn usb_devices(&self) -> Vec<String> {
        let Ok(mut stream) = UnixStream::connect(self.run().join("vmm.sock")) else { return Vec::new() };
        let asked = stream.write_all(b"{\"op\":\"usb_list\"}\n");
        let line = asked.and_then(|()| read_capped_line(&mut BufReader::new(stream), 4096));
        let line = line.ok().flatten().unwrap_or_default();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        serde_json::from_value(reply["devices"].clone()).unwrap_or_default()
    }

    fn args(&self) -> Vec<String> {
        let args = fs::read_to_string(self.run().join("fake-vmm.args")).unwrap_or_default();
        args.lines().map(String::from).collect()
    }

    fn vmm(&self) -> Option<process::Pid> {
        process::read_file(&self.run().join("machine.pid")).filter(process::is_running)
    }

    /// The guest restarts and its machine runs again.
    fn restart(&self, agent: &Agent) {
        let before = self.vmm();
        self.guest_restarts();
        wait_for("the machine to come back", || {
            assert!(!agent.is_idle(), "the agent would leave during the restart");
            assert_ne!(state_of(agent).0, "failed", "{:?}", state_of(agent).1);
            // Asked once: the old one may end at any time.
            let now = self.vmm();
            now.is_some() && now != before && state_of(agent).0 == "running"
        });
    }
}

fn sharing(agent: &Agent) -> bool {
    request(agent, "list")
        .shares
        .unwrap()
        .iter()
        .any(|s| s.machine == "vm" && s.state == ShareState::Listening)
}

#[test]
fn an_adopted_linux_restart_keeps_the_agent_alive_and_replaces_the_remote_viewer_host() {
    let support = Support::new(serde_json::json!({
        "kind": "linux", "allow_remote_view": true, "remote_port": 7800
    }));
    let run = support.run();
    let rmhost = support.rmhost();
    let config = Config { signed: true, rmhost: Some(rmhost.clone()), ..support.config() };
    // Both pid files are present after a detached guesthouse-vm start.
    let vmm = support.vmm_without_agent();
    let before = process::identify(vmm.0.id() as i32).unwrap();
    process::write_file(&run.join("machine.pid"), &before).unwrap();
    let host = Running(
        Command::new(rmhost).stdout(fs::File::create(run.join("rmhost.log")).unwrap()).spawn().unwrap(),
    );
    let old = process::identify(host.0.id() as i32).unwrap();
    let pid_file = run.join("rmhost.pid");
    process::write_file(&pid_file, &old).unwrap();
    let agent = Agent::new(config);
    wait_for("the adopted share", || sharing(&agent));
    assert_eq!(process::read_file(&pid_file), Some(old.clone()));
    assert_eq!(state_of(&agent).0, "running");

    // Keep the new start waiting so the state between VMMs is observable without a subscription.
    let snapshots = support.machine().join("Snapshots");
    fs::create_dir_all(&snapshots).unwrap();
    let held = fs::File::create(snapshots.join("lock")).unwrap();
    held.lock().unwrap();
    support.guest_restarts();
    wait_for("the restart to begin", || {
        assert!(!agent.is_idle(), "{:?}", state_of(&agent));
        state_of(&agent).0 == "starting"
    });
    let log = fs::read_to_string(run.join("vmm.log")).unwrap();
    assert!(log.contains(&format!("{NATIVE_RESTART_LINE}\nnvme0:")), "{log}");
    assert!(!process::is_running(&old) && !pid_file.exists());
    assert!(!sharing(&agent) && !agent.is_idle());
    held.unlock().unwrap();
    wait_for("the replacement VMM and share", || {
        assert!(!agent.is_idle(), "{:?}", state_of(&agent));
        support.vmm().is_some_and(|pid| pid != before) && state_of(&agent).0 == "running" && sharing(&agent)
    });
    let new = process::read_file(&pid_file).unwrap();
    assert_ne!(new, old);
    assert!(process::is_running(&new));
    ask(&agent, "force_off");
    wait_state(&agent, "off");
    assert!(!process::is_running(&new) && !pid_file.exists());
    assert!(agent.is_idle());
}

#[test]
fn an_agent_adopting_during_cli_start_observes_the_later_vmm_pid() {
    let support = Support::new(serde_json::json!({
        "kind": "linux", "allow_remote_view": true, "remote_port": 7800
    }));
    let config = Config { rmhost: Some(support.rmhost()), ..support.config() };
    let vmm = support.vmm_without_agent();
    let run = support.run();
    // The launcher publishes machine.pid before the VMM publishes vmm.pid and its socket.
    let pid = process::identify(vmm.0.id() as i32).unwrap();
    process::write_file(&run.join("machine.pid"), &pid).unwrap();
    fs::rename(run.join("vmm.pid"), run.join("pending.pid")).unwrap();
    fs::rename(run.join("vmm.sock"), run.join("pending.sock")).unwrap();
    let agent = Agent::new(config);
    assert!(agent.list()[0].monitor_unresponsive);
    assert!(!run.join("rmhost.pid").exists());
    fs::rename(run.join("pending.pid"), run.join("vmm.pid")).unwrap();
    fs::rename(run.join("pending.sock"), run.join("vmm.sock")).unwrap();
    wait_state(&agent, "running");
    wait_for("sharing once the monitor answers", || sharing(&agent));
    support.restart(&agent);
    wait_for("sharing after the restart", || sharing(&agent));
    ask(&agent, "force_off");
    wait_state(&agent, "off");
}

#[test]
fn an_adopted_restart_after_a_save_failure_or_external_signal_stays_failed() {
    let [before, after] = NATIVE_GAVE_UP;
    for (diagnostic, reason) in [
        (format!("{before}NVMe disk 0 15{after}"), "could not save everything"),
        ("guesthouse-vmm: terminating on signal 15".to_string(), "ended from outside"),
    ] {
        let support = Support::new(serde_json::json!({"kind": "linux"}));
        let config = support.config();
        let _vmm = support.vmm_without_agent();
        let agent = Agent::new(config);
        assert_eq!(state_of(&agent).0, "running");
        fs::write(support.run().join("vmm.log"), format!("{diagnostic}\n")).unwrap();
        support.guest_restarts();
        wait_for("the failed exit", || state_of(&agent).0 != "running");
        let (state, why) = state_of(&agent);
        assert_eq!(state, "failed");
        let why = why.unwrap();
        assert!(why.contains(reason) && why.contains(&diagnostic), "{why}");
        assert!(support.vmm().is_none() && agent.is_idle());
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn request(agent: &Agent, op: &str) -> Response {
    // Only `close` reads the last one, as an app sends it that quits with Shut Down All.
    let line = format!(r#"{{"v":1,"id":1,"op":"{op}","machine":"vm","shutdown_by_default":true}}"#);
    serde_json::from_str(&agent.handle(&line)).unwrap()
}

fn ask(agent: &Agent, op: &str) {
    let reply = request(agent, op);
    assert!(reply.ok, "{op}: {:?}", reply.error);
}

fn state_of(agent: &Agent) -> (String, Option<String>) {
    let list = request(agent, "list").machines.unwrap();
    let state = list.into_iter().find(|state| state.machine == "vm").unwrap();
    (state.state, state.reason)
}

fn wait_state(agent: &Agent, state: &str) {
    wait_for(state, || state_of(agent).0 == state);
}

/// The disc stays in until the user ejects it, and would begin the install again.
#[test]
fn a_linux_that_restarts_boots_its_disk_before_the_disc_it_was_installed_from() {
    let support =
        Support::new(serde_json::json!({"kind": "linux", "manual_linux": true, "installer": "any.iso"}));
    fs::write(support.machine().join("any.iso"), [0; 64 << 10]).unwrap();
    let agent = Agent::new(support.config());
    let boots = |order: &str| {
        let args = support.args();
        assert!(args.windows(2).any(|pair| pair == ["--boot-order", order]), "{order}: {args:?}");
        assert!(args.iter().any(|arg| arg == "--cdrom"));
    };
    ask(&agent, "start");
    wait_state(&agent, "running");
    boots("cd,hd");
    support.restart(&agent);
    boots("hd,cd");
    // The user's own start is one from the disc, as ever.
    ask(&agent, "force_off");
    wait_state(&agent, "off");
    ask(&agent, "start");
    wait_state(&agent, "running");
    boots("cd,hd");
    ask(&agent, "force_off");
    wait_state(&agent, "off");
}

/// As in an app without a Developer ID, whose agent knows a graphics process from requests only.
#[test]
fn an_agent_that_found_the_machine_brings_it_back_with_the_graphics_process_it_had() {
    let support = Support::new(serde_json::json!({}));
    let _vmm = support.vmm_without_agent();
    let mut config = support.config();
    let graphics = config.pvg_host.take().unwrap();
    fs::write(support.run().join("host.args"), format!("{}\n--socket\nhost.sock", graphics.display()))
        .unwrap();
    let agent = Agent::new(config);
    assert_eq!(state_of(&agent).0, "running");
    for _ in 0..2 {
        support.restart(&agent);
    }
    ask(&agent, "force_off");
    wait_state(&agent, "off");
}

#[test]
fn a_signed_agent_puts_its_own_graphics_process_in_the_place_of_one_that_ended() {
    let support = Support::new(serde_json::json!({}));
    let run = support.run();
    let _vmm = support.vmm_without_agent();
    let mut host = Running(Command::new("/bin/sleep").arg("60").spawn().unwrap());
    process::write_file(&run.join("host.pid"), &process::identify(host.0.id() as i32).unwrap()).unwrap();
    // What the file names is not the agent's own.
    let other = support.script("other", "touch other-ran\nexec sleep 60");
    let args = format!("{}\n--socket\n{}", other.display(), run.join("host.sock").display());
    fs::write(run.join("host.args"), args).unwrap();
    let _keeper = UnixListener::bind(run.join("host.keep")).unwrap();
    let agent = Agent::new(Config { signed: true, ..support.config() });
    host.0.kill().unwrap();
    host.0.wait().unwrap();
    let there = |file: &str| run.join(file).exists();
    wait_for("another in its place", || there("fake-pvg-host.args") || there("other-ran"));
    assert!(!there("other-ran"));
    assert_eq!(state_of(&agent).0, "running");
    ask(&agent, "force_off");
    wait_state(&agent, "off");
}

/// The app quits with Shut Down All while the guest restarts, or the machine for the user.
#[test]
fn a_machine_closed_during_a_restart_stays_off() {
    for by_user in [false, true] {
        let support = Support::new(serde_json::json!({}));
        let agent = Agent::new(support.config());
        ask(&agent, "start");
        wait_state(&agent, "running");
        // The next graphics process takes a moment, so there is a time between the two runs.
        let graphics = support.0.path().join("graphics/guesthouse-pvg-host");
        let real = support.0.path().join("graphics/real");
        fs::rename(&graphics, &real).unwrap();
        let slow = format!("sleep 1\nexec '{}' \"$@\"", real.display());
        support.script("graphics/guesthouse-pvg-host", &slow);
        if by_user {
            ask(&agent, "restart");
            assert_eq!(state_of(&agent).0, "stopping");
        } else {
            support.guest_restarts();
            wait_state(&agent, "starting");
        }
        ask(&agent, "close");
        wait_state(&agent, "off");
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(state_of(&agent).0, "off", "by the user: {by_user}");
        assert!(support.vmm().is_none());
    }
}

/// Its VMM runs and does not answer yet, so nobody can say how far the guest is.
#[test]
fn a_machine_closed_before_its_vmm_answers_is_asked_and_not_cut_off() {
    let support = Support::new(serde_json::json!({}));
    let mut config = support.config();
    let real = config.native_vmm.take().unwrap();
    let slow = format!("sleep 2\nexec '{}' \"$@\"", real.display());
    config.native_vmm = Some(support.script("vmm/slow-vmm", &slow));
    let agent = Agent::new(config);
    ask(&agent, "start");
    wait_for("the VMM", || support.vmm().is_some());
    assert_eq!(state_of(&agent).0, "starting");
    ask(&agent, "close");
    wait_state(&agent, "off");
    let presses = fs::read_to_string(support.run().join("fake-vmm.presses")).unwrap_or_default();
    assert_eq!(presses.lines().count(), 1, "it was not asked");
}

/// An early-adopting agent must adopt a launcher's live `rmhost.pid` instead of spawning a second
/// `rmhost` and orphaning the first.
#[test]
fn an_early_adopting_agent_adopts_the_launchers_rmhost_without_orphaning_it() {
    let support = Support::new(serde_json::json!({
        "kind": "linux", "allow_remote_view": true, "remote_port": 7800
    }));
    let run = support.run();
    let vmm = support.vmm_without_agent();
    let pid = process::identify(vmm.0.id() as i32).unwrap();
    process::write_file(&run.join("machine.pid"), &pid).unwrap();
    fs::rename(run.join("vmm.pid"), run.join("pending.pid")).unwrap();
    fs::rename(run.join("vmm.sock"), run.join("pending.sock")).unwrap();

    // App agent adopts while VMM is not yet answering and before `rmhost.pid` exists.
    let agent = Agent::new(Config { rmhost: Some(support.rmhost()), ..support.config() });
    assert!(agent.list()[0].monitor_unresponsive);

    // Simulate the CLI launcher spawning `rmhost` and writing `rmhost.pid` before the recheck confirms.
    let launcher_rmhost_log =
        fs::File::options().create(true).truncate(true).write(true).open(run.join("rmhost.log")).unwrap();
    let launcher_rmhost = Command::new(support.rmhost())
        .current_dir(&run)
        .stdout(launcher_rmhost_log.try_clone().unwrap())
        .stderr(launcher_rmhost_log)
        .spawn()
        .unwrap();
    let launcher_pid = process::identify(launcher_rmhost.id() as i32).unwrap();
    process::write_file(&run.join("rmhost.pid"), &launcher_pid).unwrap();
    let _launcher_rmhost = Running(launcher_rmhost);

    fs::rename(run.join("pending.pid"), run.join("vmm.pid")).unwrap();
    fs::rename(run.join("pending.sock"), run.join("vmm.sock")).unwrap();

    wait_state(&agent, "running");
    wait_for("adopted share listening", || sharing(&agent));
    assert_eq!(
        process::read_file(&run.join("rmhost.pid")).as_ref(),
        Some(&launcher_pid),
        "agent must adopt the launcher's live rmhost instead of replacing it"
    );

    ask(&agent, "force_off");
    wait_state(&agent, "off");
    wait_for("adopted launcher rmhost terminated", || !process::is_running(&launcher_pid));
}

/// A machine adopted while paused must start sharing once the user chooses Continue.
#[test]
fn a_machine_adopted_while_paused_shares_after_continue() {
    let support = Support::new(serde_json::json!({
        "kind": "linux", "allow_remote_view": true, "remote_port": 7800
    }));
    let _vmm = support.vmm_without_agent();
    NativeControl::new(support.run().join("vmm.sock")).stop().unwrap();

    let agent = Agent::new(Config { rmhost: Some(support.rmhost()), ..support.config() });
    assert_eq!(state_of(&agent).0, "paused");
    assert!(!sharing(&agent));

    ask(&agent, "continue");
    wait_state(&agent, "running");
    wait_for("share listening after continue", || sharing(&agent));

    ask(&agent, "force_off");
    wait_state(&agent, "off");
}

/// The VMM of the run before had them, and the next one starts with none.
#[test]
fn the_mac_s_usb_devices_come_back_when_the_guest_restarts() {
    use guesthouse_core::usb;
    let support = Support::new(serde_json::json!({}));
    let config = support.config();
    let machines = config.machines.clone();
    let agent = Agent::new(config);
    let (stays, goes) = ("usb-0781-5581-0x01210000", "usb-05ac-0322-0x01100000");
    let has = || support.usb_devices();
    ask(&agent, "start");
    wait_state(&agent, "running");
    usb::attach(&machines, "vm", 0x0781, 0x5581, stays).unwrap();
    usb::attach(&machines, "vm", 0x05ac, 0x0322, goes).unwrap();
    usb::detach(&machines, "vm", goes).unwrap();
    // macOS still has it from the VMM before at the first two tries.
    fs::write(support.run().join("usb-busy"), "1\n2\n").unwrap();
    for _ in 0..3 {
        support.restart(&agent);
        wait_for("the device", || has() == [stays]);
    }
    // Restart from the app counts as off and on, so manually attached devices stay with the Mac.
    let before = support.vmm();
    ask(&agent, "restart");
    wait_for("app restart replacement VMM", || {
        let now = support.vmm();
        now.is_some() && now != before && state_of(&agent).0 == "running"
    });
    thread::sleep(Duration::from_millis(700));
    assert!(has().is_empty());
    // Re-attach, then off and on again is a start of its own.
    usb::attach(&machines, "vm", 0x0781, 0x5581, stays).unwrap();
    ask(&agent, "force_off");
    wait_state(&agent, "off");
    ask(&agent, "start");
    wait_state(&agent, "running");
    thread::sleep(Duration::from_millis(700));
    assert!(has().is_empty());
    ask(&agent, "force_off");
    wait_state(&agent, "off");
}
