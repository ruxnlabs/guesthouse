// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `<run_dir>/lens-events.jsonl` as several processes write it and as a machine's life treats it.
//!
//! The first test has three processes write one log at once, without and with a tight cap. The
//! second runs a machine, with stand-ins for the VMM and the graphics process, off by default,
//! switched on, and once more switched off. The switches are environment variables, so each run is
//! a process of its own: this program again, told its part by [`ROLE`].
#![cfg(target_os = "macos")]

mod support;

use guesthouse_core::agent::{Agent, Config};
use guesthouse_core::protocol::Response;
use guesthouse_helper_mac::lens_log::{
    DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, LensEvent, LensLog,
    MAX_EVENT_LINE_BYTES, RotationMode, StampedEvent,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);
/// The part a process of this program has to play, and the folder it does so in.
const ROLE: &str = "LENS_FLOW_ROLE";
const ROOT: &str = "LENS_FLOW_ROOT";
const MAX_BYTES: &str = "LENS_FLOW_MAX_BYTES";
const LENS_EVENTS: &str = "GUESTHOUSE_LENS_EVENTS";
const LENS_VM_NAME: &str = "GUESTHOUSE_VM_NAME";

const WRITERS: usize = 3;
const EVENTS: u64 = 100;
/// The machine's id (always used as the `vm` label by the multi-VM agent), and an unrelated
/// `GUESTHOUSE_VM_NAME` env value that must NOT override the agent's per-VM label.
const VM: &str = "vm";
const IGNORED_VM_NAME: &str = "Lens Parity VM";

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0.as_mut().unwrap().try_wait()
    }

    fn wait_bounded(&mut self, timeout: Duration) -> std::io::Result<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait()? {
                self.0.take();
                return Ok(status);
            }
            if Instant::now() >= deadline {
                self.kill_and_reap();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("child did not exit within {timeout:?}"),
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Root {
        let root = Root(env::temp_dir().join(format!("ghlf-{name}-{}", std::process::id())));
        let _ = fs::remove_dir_all(&root.0);
        fs::create_dir_all(&root.0).unwrap();
        root
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// This program again as `role` of `test`, with neither switch. Its output goes to a file in `root`.
fn player(test: &str, role: &str, root: &Path, output: &str) -> Command {
    let output = File::create(root.join(output)).unwrap();
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.env_remove(LENS_EVENTS)
        .env_remove(LENS_VM_NAME)
        .env(ROLE, role)
        .env(ROOT, root)
        .args(["--exact", test, "--nocapture"])
        .stdout(output.try_clone().unwrap())
        .stderr(output);
    cmd
}

fn assert_played(mut child: ChildGuard, output: &Path) {
    let status = child.wait_bounded(WAIT).unwrap_or_else(|err| {
        let said = fs::read_to_string(output).unwrap_or_default();
        panic!("{} timed out ({err}):\n{said}", output.display());
    });
    let said = fs::read_to_string(output).unwrap_or_default();
    assert!(status.success(), "{} failed ({status:?}):\n{said}", output.display());
}

fn log_text(run_dir: &Path) -> String {
    fs::read_to_string(run_dir.join(LENS_EVENTS_FILE)).unwrap_or_default()
}

/// The log's rows, each held to the V1 envelope, and the numbers of each process's rows: 1, 2, 3
/// and so on, in the order they stand in the file.
fn rows_of(run_dir: &Path, vm: &str) -> (Vec<Value>, BTreeMap<u32, u64>) {
    let meta = fs::symlink_metadata(run_dir.join(LENS_EVENTS_FILE)).unwrap();
    assert!(meta.file_type().is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let text = log_text(run_dir);
    assert!(text.ends_with('\n'), "the log must end with a whole line");
    for banned in ["possible_causes", "NaN", "Infinity"] {
        assert!(!text.contains(banned), "{banned} in:\n{text}");
    }
    let mut counts = BTreeMap::new();
    let rows = text
        .lines()
        .map(|line| {
            assert!(line.len() <= MAX_EVENT_LINE_BYTES, "{} bytes: {line}", line.len());
            let row: Value = serde_json::from_str(line).unwrap_or_else(|why| panic!("{why}: {line}"));
            let mut keys: Vec<&str> = row.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(keys, ["data", "guest_ts_ns", "id", "kind", "pid", "proc", "source", "ts_ns", "vm"]);
            assert!(row["ts_ns"].as_u64().is_some_and(|ns| ns > 0), "{line}");
            assert!(row["guest_ts_ns"].is_null() && row["pid"].is_null() && row["proc"].is_null(), "{line}");
            assert_eq!((&row["source"], &row["vm"]), (&json!("host"), &json!(vm)), "{line}");
            assert!(row["kind"].is_string() && row["data"].is_object(), "{line}");
            let (pid, seq) = id_of(&row);
            let count = counts.entry(pid).or_insert(0);
            *count += 1;
            assert_eq!(seq, *count, "process {pid}'s rows must count up from 1: {line}");
            row
        })
        .collect();
    (rows, counts)
}

/// `h<pid>-<seq>`, spelled with nothing else in it.
fn id_of(row: &Value) -> (u32, u64) {
    let id = row["id"].as_str().unwrap();
    let (pid, seq) = id.strip_prefix('h').and_then(|rest| rest.split_once('-')).unwrap();
    let parsed = (pid.parse().unwrap(), seq.parse().unwrap());
    assert_eq!(id, format!("h{}-{}", parsed.0, parsed.1));
    parsed
}

/// A writer's `n`th event, with the kind and payload its row must have.
fn event(n: u64) -> (LensEvent, &'static str, Value) {
    match n % 7 {
        0 => (
            LensEvent::GpuPresent {
                seq: n,
                present_time: n * 16_666_667,
                slot: Some(2),
                width: 3840,
                height: 2160,
                zero_copy: true,
                gpu_ns: None,
            },
            "gpu.present",
            json!({"layer": "frame_done", "seq": n, "present_time": n * 16_666_667, "slot": 2,
                "width": 3840, "height": 2160, "zero_copy": true, "gpu_ns": null}),
        ),
        1 => (
            LensEvent::GpuVram {
                used_bytes: Some(n << 20),
                cap_bytes: None,
                recommended_max_bytes: Some(n << 21),
                footprint_bytes: Some(n),
                hostmem_bytes: 0,
            },
            "gpu.vram",
            json!({"used_bytes": n << 20, "cap_bytes": null, "recommended_max_bytes": n << 21,
                "footprint_bytes": n, "hostmem_bytes": 0}),
        ),
        2 => (
            LensEvent::VramCapExceeded { wanted_bytes: n, used_bytes: u64::MAX, cap_bytes: 1 },
            "gpu.vram",
            json!({"cap_exceeded": true, "wanted_bytes": n, "used_bytes": u64::MAX, "cap_bytes": 1}),
        ),
        3 => (
            LensEvent::GpuFault { space: Some(n), stopped: true, reason: "metal_page_fault", code: Some(-3) },
            "gpu.fault",
            json!({"space": n, "stopped": true, "reason": "metal_page_fault", "code": -3}),
        ),
        4 => (
            LensEvent::GpuQueueStall {
                space: None,
                queue: Some(0),
                fence_value: Some(n),
                reason: "reader_fence_timeout",
                slot: Some(1),
                timeout_ms: Some(150),
            },
            "gpu.queue_stall",
            json!({"queue": 0, "fence_value": n, "reason": "reader_fence_timeout", "slot": 1,
                "timeout_ms": 150}),
        ),
        5 => (LensEvent::VmPaused, "vm.pause", json!({"state": "paused"})),
        _ => (
            LensEvent::VmResumed { paused_ms: Some(n) },
            "vm.pause",
            json!({"state": "resumed", "paused_ms": n}),
        ),
    }
}

/// One of the processes that write at once: opens the log, says so, and starts when all have.
fn write_at_once(root: &Path) {
    let max_bytes: u64 = env::var(MAX_BYTES).unwrap().parse().unwrap();
    let mut log = LensLog::open(root, VM, max_bytes)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false);
    fs::write(root.join(format!("ready-{}", std::process::id())), b"").unwrap();
    let go = root.join("go");
    let deadline = Instant::now() + WAIT;
    while !go.exists() {
        assert!(Instant::now() < deadline, "the other writers never came");
        std::hint::spin_loop();
    }
    for n in 1..=EVENTS {
        let written = log.write_event(StampedEvent::now(event(n).0));
        assert!(written || max_bytes < DEFAULT_MAX_FILE_BYTES, "event {n} was not written");
        if !written {
            return;
        }
    }
    assert_eq!(max_bytes, DEFAULT_MAX_FILE_BYTES, "the cap was never met");
}

/// Has [`WRITERS`] processes write a new log in `root` at once. Returns their process ids, sorted.
fn run_writers(test: &str, root: &Path, max_bytes: u64) -> Vec<u32> {
    let output = |n: usize| format!("writer-{n}.txt");
    let mut writers: Vec<ChildGuard> = (0..WRITERS)
        .map(|n| {
            ChildGuard::new(
                player(test, "writer", root, &output(n))
                    .env(MAX_BYTES, max_bytes.to_string())
                    .spawn()
                    .unwrap(),
            )
        })
        .collect();
    let mut pids: Vec<u32> = writers.iter().map(ChildGuard::id).collect();
    pids.sort_unstable();
    wait_for("the writers", || {
        for (n, writer) in writers.iter_mut().enumerate() {
            let said = || fs::read_to_string(root.join(output(n))).unwrap_or_default();
            assert!(writer.try_wait().unwrap().is_none(), "writer {n} ended early:\n{}", said());
        }
        pids.iter().all(|pid| root.join(format!("ready-{pid}")).exists())
    });
    fs::write(root.join("go"), b"").unwrap();
    for (n, writer) in writers.into_iter().enumerate() {
        assert_played(writer, &root.join(output(n)));
    }
    pids
}

fn assert_events_whole(rows: &[Value], expected_full_cap: Option<u64>) {
    let mut full_count = 0usize;
    for row in rows {
        if row["kind"] == "log.full" {
            let cap = expected_full_cap.expect("unexpected log.full row in uncapped log");
            assert_eq!(row["data"], json!({"max_bytes": cap}));
            full_count += 1;
            continue;
        }
        let (_, kind, data) = event(id_of(row).1);
        assert_eq!((&row["kind"], &row["data"]), (&json!(kind), &data));
    }
    assert!(
        full_count <= usize::from(expected_full_cap.is_some()),
        "unexpected number of log.full rows: {full_count}"
    );
}

#[test]
fn multiprocess_concurrent_writers_produce_valid_v1_jsonl_with_zero_interleaving() {
    const NAME: &str = "multiprocess_concurrent_writers_produce_valid_v1_jsonl_with_zero_interleaving";
    if env::var_os(ROLE).is_some() {
        write_at_once(&PathBuf::from(env::var_os(ROOT).unwrap()));
        return;
    }

    let root = Root::new("all");
    let pids = run_writers(NAME, &root.0, DEFAULT_MAX_FILE_BYTES);
    let (rows, counts) = rows_of(&root.0, VM);
    assert_eq!(rows.len() as u64, WRITERS as u64 * EVENTS);
    assert_eq!(counts, pids.iter().map(|&pid| (pid, EVENTS)).collect());
    assert_events_whole(&rows, None);

    const CAP: u64 = 8192;
    let root = Root::new("cap");
    let pids = run_writers(NAME, &root.0, CAP);
    let (rows, counts) = rows_of(&root.0, VM);
    let bytes = log_text(&root.0).len() as u64;
    assert!(bytes <= CAP, "{bytes} bytes are over the shared cap");
    assert!(bytes > CAP - 512, "{bytes} bytes: the writers stopped before the cap");
    assert!(counts.keys().all(|pid| pids.contains(pid)), "{counts:?} of {pids:?}");
    assert_events_whole(&rows, Some(CAP));
}

const LIFECYCLE: &str =
    "agent_lifecycle_forwards_env_records_pause_resume_preserves_on_stop_and_rotates_on_fresh_start";

/// A machine and the stand-ins it runs on, in `root`.
struct Machine {
    root: PathBuf,
    agent: Agent,
}

impl Machine {
    fn new(root: &Path) -> Machine {
        let folder = root.join("Machines").join(VM);
        fs::create_dir_all(&folder).unwrap();
        for file in ["code.fd", "vars.fd", "disk.img"] {
            fs::write(folder.join(file), b"").unwrap();
        }
        let json = r#"{"name": "vm", "kind": "windows", "cores": 2, "memory_mb": 512,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"}"#;
        fs::write(folder.join("machine.json"), json).unwrap();
        let agent = Agent::new(Config {
            machines: root.join("Machines"),
            qemu: None,
            native_vmm: Some(support::vmm_binary(root)),
            rmhost: None,
            pvg_host: Some(graphics_wrapper(root)),
            share: None,
            vdec: None,
            install: Default::default(),
            signed: false,
            shutdown_timeout: Duration::from_secs(5),
            second_press_after: Duration::from_secs(2),
            start_timeout: Duration::from_secs(10),
        });
        Machine { root: root.to_owned(), agent }
    }

    fn run_dir(&self) -> PathBuf {
        self.root.join("Run").join(VM)
    }

    fn state(&self) -> String {
        let list = self.agent.handle(r#"{"v":1,"id":1,"op":"list"}"#);
        let list: Response = serde_json::from_str(&list).unwrap();
        list.machines.unwrap().into_iter().find(|state| state.machine == VM).unwrap().state
    }

    /// Asks for `op` and waits until the machine is in `state`.
    fn go(&self, op: &str, state: &str) {
        let line = format!(r#"{{"v":1,"id":1,"op":"{op}","machine":"{VM}"}}"#);
        let reply: Response = serde_json::from_str(&self.agent.handle(&line)).unwrap();
        assert!(reply.ok, "{op}: {:?}", reply.error);
        wait_for(&format!("{state} after {op}"), || self.state() == state);
    }

    /// Ends the run. The agent says `off` only once it has cleared up after it.
    fn end(&self) {
        self.go("force_off", "off");
        assert!(!self.run_dir().join("machine.pid").exists(), "the run was not cleared up");
    }

    /// The switches the graphics process was started with, one `NAME=value` a line.
    fn graphics_saw(&self) -> String {
        fs::read_to_string(self.root.join("graphics/seen.env")).unwrap()
    }
}

/// The stand-in graphics process behind a script that notes the switches it got and, if told to
/// log, first has this program write a row, as the real one does from a process of its own.
fn graphics_wrapper(root: &Path) -> PathBuf {
    let program = support::graphics_process(root);
    let folder = program.parent().unwrap();
    let behind = folder.join("stand-in");
    fs::rename(&program, &behind).unwrap();
    let script = format!(
        "#!/bin/sh\n\
         env | grep -E '^({LENS_EVENTS}|{LENS_VM_NAME})=' | sort > '{folder}/seen.env'\n\
         if [ \"${LENS_EVENTS}\" = 1 ]; then\n\
         {ROLE}=graphics {ROOT}='{root}' '{exe}' --exact {LIFECYCLE} --nocapture || exit 1\n\
         fi\n\
         exec '{behind}' \"$@\"\n",
        folder = folder.display(),
        root = root.display(),
        exe = env::current_exe().unwrap().display(),
        behind = behind.display(),
    );
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    program
}

/// The graphics process's own row, in the run folder it is started in and under the name it is given.
fn write_graphics_row(root: &Path) {
    let name = env::var(LENS_VM_NAME).unwrap();
    let mut log = LensLog::open(&env::current_dir().unwrap(), &name, DEFAULT_MAX_FILE_BYTES)
        .unwrap()
        .with_present_rollup(false);
    assert!(log.write_event(StampedEvent::now(event(7).0)));
    fs::write(root.join("graphics/writer.pid"), std::process::id().to_string()).unwrap();
}

/// Not asked for: a whole life of the machine leaves no log and tells the graphics process nothing.
fn live_without_lens(root: &Path) {
    let machine = Machine::new(root);
    let log = machine.run_dir().join(LENS_EVENTS_FILE);
    machine.go("start", "running");
    machine.go("pause", "paused");
    machine.go("continue", "running");
    assert!(!log.exists());
    machine.end();
    assert_eq!(machine.graphics_saw(), "");
    assert!(!log.exists());
}

/// Asked for: both processes write to one log, and it outlives the run.
fn live_with_lens(root: &Path) {
    let machine = Machine::new(root);
    let run_dir = machine.run_dir();
    machine.go("start", "running");
    assert_eq!(machine.graphics_saw(), format!("{LENS_EVENTS}=1\n{LENS_VM_NAME}={VM}\n"));
    // The state is told before the VMM has answered; the row is written after.
    machine.go("pause", "paused");
    wait_for("the pause's row", || log_text(&run_dir).contains(r#""state":"paused""#));
    thread::sleep(Duration::from_millis(25));
    machine.go("continue", "running");
    wait_for("the resume's row", || log_text(&run_dir).contains(r#""state":"resumed""#));
    machine.end();

    let (rows, counts) = rows_of(&run_dir, VM);
    let writer: u32 = fs::read_to_string(root.join("graphics/writer.pid")).unwrap().parse().unwrap();
    let agent = std::process::id();
    assert_ne!(writer, agent);
    assert!(counts.keys().all(|pid| [writer, agent].contains(pid)), "{counts:?}");
    let of = |pid: u32, kind: &str| -> Vec<&Value> {
        rows.iter().filter(|row| id_of(row).0 == pid && row["kind"] == kind).map(|row| &row["data"]).collect()
    };
    assert_eq!(of(writer, "gpu.present"), [&event(7).2]);
    let pauses = of(agent, "vm.pause");
    assert_eq!(pauses.len(), 2, "{pauses:?}");
    assert_eq!(pauses[0], &json!({"state": "paused"}));
    assert_eq!(pauses[1]["state"], "resumed");
    assert!(pauses[1]["paused_ms"].as_u64().is_some_and(|ms| ms >= 10), "{}", pauses[1]);
}

/// The next fresh start, no longer asked for: the last run's log rotates to `.1.jsonl` and no active log takes its place.
fn start_fresh_without_lens(root: &Path) {
    let machine = Machine::new(root);
    let log = machine.run_dir().join(LENS_EVENTS_FILE);
    let prev = machine.run_dir().join(LENS_EVENTS_PREVIOUS_FILE);
    assert!(log.is_file(), "the last run's log must still be there");
    machine.go("start", "running");
    assert!(!log.exists(), "a fresh start must rotate the last run's log away");
    assert!(prev.is_file(), "a fresh start must preserve the last run's non-empty log in .1.jsonl");
    assert_eq!(machine.graphics_saw(), "");
    machine.end();
    assert!(!log.exists());
}

#[test]
fn agent_lifecycle_forwards_env_records_pause_resume_preserves_on_stop_and_rotates_on_fresh_start() {
    if let Ok(role) = env::var(ROLE) {
        let root = PathBuf::from(env::var_os(ROOT).unwrap());
        match role.as_str() {
            "off" => live_without_lens(&root),
            "on" => live_with_lens(&root),
            "fresh" => start_fresh_without_lens(&root),
            "graphics" => write_graphics_row(&root),
            other => panic!("no part called {other}"),
        }
        return;
    }

    // A machine of its own, so it runs beside the other two.
    let off_root = Root::new("off");
    let off = ChildGuard::new(player(LIFECYCLE, "off", &off_root.0, "off.txt").spawn().unwrap());

    let root = Root::new("on");
    let on = ChildGuard::new(
        player(LIFECYCLE, "on", &root.0, "on.txt")
            .env(LENS_EVENTS, "1")
            .env(LENS_VM_NAME, IGNORED_VM_NAME)
            .spawn()
            .unwrap(),
    );
    assert_played(on, &root.0.join("on.txt"));
    // Its agent has gone too, and the log is still there for whoever wants to read it.
    assert!(!rows_of(&root.0.join("Run").join(VM), VM).0.is_empty());
    let fresh = ChildGuard::new(player(LIFECYCLE, "fresh", &root.0, "fresh.txt").spawn().unwrap());
    assert_played(fresh, &root.0.join("fresh.txt"));
    assert_played(off, &off_root.0.join("off.txt"));
}
