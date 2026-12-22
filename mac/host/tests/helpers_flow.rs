// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What serves a machine ends with it, also where no agent saw to that at the time. `fake_vmm` stands
//! in for `guesthouse-vmm`.
#![cfg(target_os = "macos")]

mod support;

use guesthouse_core::agent::{Agent, Config};
use guesthouse_core::process;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(15);

/// A folder with one Windows machine, `vm`, in it.
fn support() -> tempfile::TempDir {
    let dir = tempfile::Builder::new().prefix("ghl-").tempdir_in("/tmp").unwrap();
    let machine = dir.path().join("Machines/vm");
    fs::create_dir_all(&machine).unwrap();
    for file in ["code.fd", "vars.fd", "disk.img"] {
        fs::write(machine.join(file), b"").unwrap();
    }
    let json = r#"{"name": "vm", "kind": "windows", "cores": 2, "memory_mb": 512,
        "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"}"#;
    fs::write(machine.join("machine.json"), json).unwrap();
    fs::create_dir_all(run(&dir)).unwrap();
    dir
}

fn run(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("Run/vm")
}

fn agent(dir: &tempfile::TempDir) -> Agent {
    Agent::new(Config {
        machines: dir.path().join("Machines"),
        qemu: None,
        native_vmm: Some(support::vmm_binary(dir.path())),
        rmhost: None,
        pvg_host: Some(support::graphics_process(dir.path())),
        share: None,
        vdec: Some("/usr/bin/true".into()),
        install: Default::default(),
        signed: false,
        shutdown_timeout: Duration::from_secs(5),
        second_press_after: Duration::from_secs(2),
        start_timeout: Duration::from_secs(10),
    })
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A process of the test's own that `file` names. It is ended, and collected, with this.
struct Sleeper(Child);

impl Sleeper {
    fn named_in(file: &Path) -> Sleeper {
        let child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        process::write_file(file, &process::identify(child.id() as i32).unwrap()).unwrap();
        Sleeper(child)
    }

    fn end(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        self.end();
    }
}

#[test]
fn the_next_agent_ends_a_swtpm_whose_machine_has_gone() {
    let dir = support();
    let file = run(&dir).join("swtpm.pid");
    let mut swtpm = Sleeper::named_in(&file);
    drop(agent(&dir));
    wait_for("swtpm to end", || swtpm.0.try_wait().unwrap().is_some());
    assert!(!file.exists());
}

/// The agent was there all along, and could not clear up after the last run.
#[test]
fn a_start_ends_the_decoder_and_swtpm_the_last_run_left() {
    let dir = support();
    let agent = agent(&dir);
    let mut left = ["vdec.pid", "swtpm.pid"].map(|file| Sleeper::named_in(&run(&dir).join(file)));
    let reply = agent.handle(r#"{"v":1,"id":1,"op":"start","machine":"vm"}"#);
    assert!(reply.contains(r#""ok":true"#), "{reply}");
    for program in &mut left {
        wait_for("what was left to end", || program.0.try_wait().unwrap().is_some());
    }
    assert!(agent.handle(r#"{"v":1,"id":2,"op":"force_off","machine":"vm"}"#).contains(r#""ok":true"#));
    wait_for("the machine to end", || agent.handle(r#"{"v":1,"id":3,"op":"list"}"#).contains(r#""off""#));
}
