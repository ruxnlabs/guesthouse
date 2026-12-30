use guesthouse_daemon::jail::{Needs, lock_calls, lock_files};
use guesthouse_jail::Support;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

const CASE_VARIABLE: &str = "DAEMON_JAIL_CASE";
const FOLDER_VARIABLE: &str = "DAEMON_JAIL_FOLDER";

fn refused<T>(result: std::io::Result<T>) -> bool {
    matches!(result, Err(error) if error.kind() == ErrorKind::PermissionDenied)
}

fn last_error() -> Option<i32> {
    std::io::Error::last_os_error().raw_os_error()
}

/// What a guest that has the daemon would try first.
fn jailed(folder: &Path) {
    let own = folder.join("run-2");
    let locked = lock_files(&Needs { run_folder: own.clone(), ..Needs::default() }).unwrap();
    lock_calls(locked).unwrap();
    fs::write(own.join("note"), "its own folder").unwrap();
    assert!(refused(fs::read(folder.join("home/.ssh/id_ed25519"))), "a file in the home folder");
    let home = env::var_os("HOME").map(PathBuf::from).unwrap();
    assert!(refused(fs::read_dir(&home)), "the real home folder");
    assert!(refused(fs::read(folder.join("run-1/vgpu.sock"))), "another VM's run folder");
    assert!(refused(fs::write(folder.join("gpupv-ram-1"), "")), "another VM's memory");
    assert!(refused(TcpListener::bind(("127.0.0.1", 0))), "a TCP socket");
    let traced = unsafe { libc::ptrace(libc::PTRACE_ATTACH, libc::getppid(), 0, 0) };
    assert_eq!((traced, last_error()), (-1, Some(libc::ENOSYS)), "ptrace of its parent");
    let ran = Command::new("/usr/bin/true").status();
    assert!(ran.is_err(), "running a program");
    let status = fs::read_to_string("/proc/self/status").unwrap();
    for wanted in [["NoNewPrivs:", "1"], ["Seccomp:", "2"]] {
        assert!(status.lines().any(|line| line.split_whitespace().eq(wanted)), "{wanted:?}");
    }
}

/// The card's readings, as a daemon's jail has them: the snapshot opens to be read, and nothing of
/// the readings can be written, nor the writer's turn taken.
fn readings(folder: &Path) {
    use guesthouse_sensors::{SharedSnapshot, Snapshot, SnapshotReader, milliseconds_since_epoch};
    use std::os::unix::fs::OpenOptionsExt;

    let snapshot = folder.join("readings/gpupv-sensors");
    let table = folder.join("readings/gpupv-processes");
    // As the card's sensors publisher, outside the jail.
    guesthouse_sensors::words::make_private_folder(&folder.join("readings")).unwrap();
    let publisher = SharedSnapshot::open(&snapshot).unwrap();
    let reading =
        Snapshot { taken_at: milliseconds_since_epoch(), load_percent: Some(9), ..Snapshot::default() };
    publisher.publish(&reading);
    fs::write(&table, "").unwrap();
    let needs =
        Needs { run_folder: folder.join("run-2"), shared_files: vec![snapshot.clone()], ..Needs::default() };
    needs.prepare().unwrap();
    let locked = lock_files(&needs).unwrap();
    lock_calls(locked).unwrap();
    let read = SharedSnapshot::open_to_read(&snapshot).unwrap().latest();
    assert_eq!(read.and_then(|read| read.load_percent), Some(9), "the snapshot reads");
    let to_write = fs::OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(&snapshot);
    assert!(refused(to_write), "the snapshot opened to write");
    assert!(refused(SharedSnapshot::open(&snapshot)), "the snapshot opened as its writer");
    assert!(refused(fs::write(&table, "9")), "the table of the card's processes");
    let turn = guesthouse_sensors::words::wait_for_writers_turn(&snapshot);
    assert!(refused(turn), "the writer's turn");
}

/// Setup runs `nvidia-smi` with its input on `/dev/null`, after the files' jail and before the filter.
fn setup_runs_a_program(folder: &Path) {
    lock_files(&Needs { run_folder: folder.join("run-2"), ..Needs::default() }).unwrap();
    let ran = Command::new("/usr/bin/true").stdin(std::process::Stdio::null()).output();
    assert!(ran.unwrap().status.success());
}

/// The optional event log rotates its predecessor after Landlock and before seccomp, replaces a
/// symlink at `.1` without following it, tightens permissions to 0600, and writes events through
/// `log.full` once seccomp is active.
fn lens_log(folder: &Path) {
    use guesthouse_core::{SessionEvent, StampedEvent, VideoUse};
    use guesthouse_daemon::lens_log::{LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, LensLog, RotationMode};
    use std::os::unix::fs::{PermissionsExt, symlink};

    let own = folder.join("run-2");
    let log_path = own.join(LENS_EVENTS_FILE);
    let prev_path = own.join(LENS_EVENTS_PREVIOUS_FILE);
    let target = own.join("target.jsonl");
    fs::write(&log_path, "previous-run\n").unwrap();
    fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&target, "untouched\n").unwrap();
    symlink(&target, &prev_path).unwrap();

    let locked = lock_files(&Needs { run_folder: own.clone(), ..Needs::default() }).unwrap();
    let cap = 512;
    let mut log = LensLog::open(&own, "jailed-vm", cap)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false);
    lock_calls(locked).unwrap();

    for ts_ns in 1..=10 {
        log.write_events(&[StampedEvent { ts_ns, mono_ns: ts_ns, event: SessionEvent::VmPaused }]);
    }
    log.write_video_use(VideoUse { on_card: 1024, spilled: 0, cap: Some(4096) });
    drop(log);

    assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
    let prev_meta = fs::symlink_metadata(&prev_path).unwrap();
    assert!(prev_meta.file_type().is_file(), "symlink at .1 must be replaced by a regular file");
    assert_eq!(prev_meta.permissions().mode() & 0o7777, 0o600);
    assert_eq!(fs::read_to_string(&prev_path).unwrap(), "previous-run\n");

    let cur_meta = fs::symlink_metadata(&log_path).unwrap();
    assert!(cur_meta.file_type().is_file());
    assert_eq!(cur_meta.permissions().mode() & 0o7777, 0o600);
    let text = fs::read_to_string(&log_path).unwrap();
    assert!(text.len() as u64 <= cap, "{} > {cap}", text.len());
    let rows: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(rows.len() >= 2, "{text}");
    assert_eq!(rows.last().unwrap()["kind"], "log.full");
    assert_eq!(rows.last().unwrap()["data"]["max_bytes"], cap);
    let status = fs::read_to_string("/proc/self/status").unwrap();
    for wanted in [["NoNewPrivs:", "1"], ["Seccomp:", "2"]] {
        assert!(status.lines().any(|line| line.split_whitespace().eq(wanted)), "{wanted:?}");
    }
}

/// Pre-opened 2-file ring rotation and 1-second `gpu.present` rollups succeed inside Landlock + seccomp
/// without opening, renaming, or unlinking files post-jail, and preserve late faults after rotation.
fn lens_log_ring2_rollup(folder: &Path) {
    use guesthouse_core::{SessionEvent, StampedEvent};
    use guesthouse_daemon::lens_log::{LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, LensLog};
    use std::os::unix::fs::PermissionsExt;

    let own = folder.join("run-2");
    let locked = lock_files(&Needs { run_folder: own.clone(), ..Needs::default() }).unwrap();
    // Small per-file cap forces multiple post-jail in-place rotations between slots[0] and slots[1].
    let cap = 900;
    let mut log = LensLog::open(&own, "jailed-ring2", cap).unwrap();
    lock_calls(locked).unwrap();

    let frame_ns = 8_333_333u64;
    let mut mono = 0u64;
    for i in 0..=480u64 {
        if i == 200 {
            mono += 50_000_000; // 50 ms spike passes through immediately
        } else if i > 0 {
            mono += frame_ns;
        }
        let ts_ns = 1_700_000_000_000_000_000 + mono;
        log.write_events(&[StampedEvent {
            ts_ns,
            mono_ns: mono,
            event: SessionEvent::FrameDone { windows_frame: i, present_time: mono, slot: Some(0) },
        }]);
    }
    log.write_events(&[StampedEvent {
        ts_ns: 1_700_000_010_000_000_000,
        mono_ns: mono + 1_000_000,
        event: SessionEvent::GpuFault { space: Some(9), stopped: true },
    }]);
    drop(log);

    let log_path = own.join(LENS_EVENTS_FILE);
    let prev_path = own.join(LENS_EVENTS_PREVIOUS_FILE);
    assert_eq!(fs::symlink_metadata(&log_path).unwrap().permissions().mode() & 0o7777, 0o600);
    assert_eq!(fs::symlink_metadata(&prev_path).unwrap().permissions().mode() & 0o7777, 0o600);
    let cur = fs::read_to_string(&log_path).unwrap();
    let prev = fs::read_to_string(&prev_path).unwrap();
    assert!(cur.len() as u64 <= cap, "cur {} > {cap}", cur.len());
    assert!(prev.len() as u64 <= cap, "prev {} > {cap}", prev.len());
    assert!(!prev.is_empty(), "expected rotated previous generation in .1.jsonl");
    let combined = format!("{prev}{cur}");
    let rows: Vec<serde_json::Value> = combined.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(rows.iter().any(|r| r["data"]["layer"] == "rollup"), "missing rollup rows:\n{combined}");
    assert!(rows.iter().any(|r| r["kind"] == "gpu.fault"), "late fault lost:\n{combined}");
    let status = fs::read_to_string("/proc/self/status").unwrap();
    for wanted in [["NoNewPrivs:", "1"], ["Seccomp:", "2"]] {
        assert!(status.lines().any(|line| line.split_whitespace().eq(wanted)), "{wanted:?}");
    }
}

/// The thread that writes the log starts between the jail's two steps, has both of them, and rotates the files
/// with no more than they allow.
fn lens_log_writer(folder: &Path) {
    use guesthouse_core::{SessionEvent, StampedEvent};
    use guesthouse_daemon::lens_log::{LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, LensLog, LensWriter};

    let own = folder.join("run-2");
    let locked = lock_files(&Needs { run_folder: own.clone(), ..Needs::default() }).unwrap();
    let cap = 900;
    let writer = LensWriter::start(LensLog::open(&own, "jailed-writer", cap).unwrap()).unwrap();
    lock_calls(locked).unwrap();

    let threads: Vec<PathBuf> =
        fs::read_dir("/proc/self/task").unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(threads.len(), 2, "{threads:?}");
    for thread in threads {
        let status = fs::read_to_string(thread.join("status")).unwrap();
        assert!(status.lines().any(|line| line.split_whitespace().eq(["Seccomp:", "2"])), "{status}");
    }

    for i in 1..=20u64 {
        writer.send(vec![StampedEvent { ts_ns: i, mono_ns: i, event: SessionEvent::VmPaused }], None);
    }
    let fault = SessionEvent::GpuFault { space: Some(9), stopped: true };
    writer.send(vec![StampedEvent { ts_ns: 21, mono_ns: 21, event: fault }], None);
    drop(writer);

    let current = fs::read_to_string(own.join(LENS_EVENTS_FILE)).unwrap();
    let previous = fs::read_to_string(own.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap();
    assert!(current.lines().last().unwrap().contains("gpu.fault"), "{current}");
    assert!(!previous.is_empty() && previous.len() as u64 <= cap, "{previous}");
}

#[cfg(all(feature = "stand-in", not(feature = "nvidia")))]
fn serving(folder: &Path) {
    serve_jailed(folder, &[]);
}

/// The real daemon with `GUESTHOUSE_LENS_EVENTS=1` rotates an existing log after Landlock and
/// writes events while serving under Landlock and seccomp.
#[cfg(all(feature = "stand-in", not(feature = "nvidia")))]
fn serving_with_lens_log(folder: &Path) {
    use guesthouse_daemon::lens_log::{LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE};
    use std::os::unix::fs::PermissionsExt;

    let own = folder.join("run-2");
    let log_path = own.join(LENS_EVENTS_FILE);
    let prev_path = own.join(LENS_EVENTS_PREVIOUS_FILE);
    fs::write(&log_path, "old-run\n").unwrap();
    fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).unwrap();

    serve_jailed(folder, &[("GUESTHOUSE_LENS_EVENTS", "1"), ("GUESTHOUSE_VM_NAME", "jailed-vm")]);

    let prev_meta = fs::symlink_metadata(&prev_path).unwrap();
    assert!(prev_meta.file_type().is_file());
    assert_eq!(prev_meta.permissions().mode() & 0o7777, 0o600);
    assert_eq!(fs::read_to_string(&prev_path).unwrap(), "old-run\n");

    let cur_meta = fs::symlink_metadata(&log_path).unwrap();
    assert!(cur_meta.file_type().is_file());
    assert_eq!(cur_meta.permissions().mode() & 0o7777, 0o600);
    let text = fs::read_to_string(&log_path).unwrap();
    let rows: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(
        rows.iter().any(|row| row["vm"] == "jailed-vm" && row["kind"] == "vm.pause"),
        "expected vm.pause event from jailed daemon: {text}"
    );
}

/// The memory comes as two files that the daemon makes, which the jail names neither of.
#[cfg(all(feature = "stand-in", not(feature = "nvidia")))]
fn serving_with_memory_files(folder: &Path) {
    use guesthouse_daemon::guest_memory::WINDOW_SIZE;
    use std::os::unix::fs::PermissionsExt;

    let (ram, window) = (folder.join("guest-ram"), folder.join("guest-window"));
    serve_jailed(
        folder,
        &[
            ("GUESTHOUSE_RAM", "1G"),
            ("GUESTHOUSE_RAM_FILE", ram.to_str().unwrap()),
            ("GUESTHOUSE_WINDOW_FILE", window.to_str().unwrap()),
        ],
    );
    for (file, size) in [(&ram, 1 << 30), (&window, WINDOW_SIZE)] {
        let found = fs::metadata(file).unwrap();
        assert_eq!((found.len(), found.permissions().mode() & 0o777), (size, 0o600), "{}", file.display());
    }
}

#[cfg(all(feature = "stand-in", not(feature = "nvidia")))]
fn serve_jailed(folder: &Path, environment: &[(&str, &str)]) {
    use guesthouse_daemon::park::Op;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    const PATIENCE: Duration = Duration::from_secs(20);
    let output = fs::File::create(folder.join("daemon.out")).unwrap();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_guesthouse-daemon"))
        .arg(folder)
        .env("GUESTHOUSE_SLOT", "2")
        // Its own store and home, so the test never reads the real ones.
        .env("GUESTHOUSE_STORE", folder.join("store"))
        .env("HOME", folder.join("home"))
        .envs(environment.iter().copied())
        .env_remove("GUESTHOUSE_JAIL")
        .stderr(output)
        .spawn()
        .unwrap();
    let socket = folder.join("run-2/vgpu.sock");
    let end = Instant::now() + PATIENCE;
    // The control socket is in the control folder beside the run folder, which the jail owns too.
    while !folder.join("run-2-control/control.sock").exists() {
        assert!(Instant::now() < end && daemon.try_wait().unwrap().is_none(), "{}", log_of(folder));
        std::thread::sleep(Duration::from_millis(50));
    }
    let connected = UnixStream::connect(&socket);
    // The app's file for the guest's video memory is made after Landlock and mapped before the filter.
    let use_file = guesthouse_sensors::guest_use::SharedGuestUse::open_to_read(&folder.join("run-2"));
    let told = use_file.ok().and_then(|file| file.read_from(daemon.id()));
    // The app's control socket answers from inside the filter, and the note can be written beside it.
    let run_folder = folder.join("run-2");
    let ask = |op| guesthouse_daemon::park::ask(&run_folder, op, Duration::from_secs(5)).ok();
    let parked = ask(Op::Park).map(|state| state.parked);
    let note = guesthouse_daemon::park::read_note(&run_folder);
    let unparked = ask(Op::Unpark).map(|state| state.parked);
    let status = fs::read_to_string(format!("/proc/{}/status", daemon.id())).unwrap();
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert_eq!((parked, unparked), (Some(true), Some(false)), "{}", log_of(folder));
    assert_eq!(note, Some(daemon.id()));
    assert!(connected.is_ok(), "QEMU's socket answers");
    assert!(told.is_some(), "the guest's video memory is kept for the app: {}", log_of(folder));
    for wanted in [["NoNewPrivs:", "1"], ["Seccomp:", "2"]] {
        assert!(
            status.lines().any(|line| line.split_whitespace().eq(wanted)),
            "{wanted:?}
{status}"
        );
    }
    assert!(log_of(folder).contains("jailed, with Landlock"), "{}", log_of(folder));
}

#[cfg(all(feature = "stand-in", not(feature = "nvidia")))]
fn log_of(folder: &Path) -> String {
    fs::read_to_string(folder.join("daemon.out")).unwrap_or_default()
}

fn set_up(folder: &Path) {
    for name in ["home/.ssh", "run-1", "run-2"] {
        fs::create_dir_all(folder.join(name)).unwrap();
    }
    fs::write(folder.join("home/.ssh/id_ed25519"), "a key").unwrap();
    fs::write(folder.join("run-1/vgpu.sock"), "").unwrap();
    fs::write(folder.join("gpupv-ram-1"), "").unwrap();
}

/// A case's name, and what the jailed child does.
type Case = (&'static str, fn(&Path));

const CASES: &[Case] = &[
    ("jailed", jailed),
    ("setup_runs_a_program", setup_runs_a_program),
    ("readings", readings),
    ("lens_log", lens_log),
    ("lens_log_ring2_rollup", lens_log_ring2_rollup),
    ("lens_log_writer", lens_log_writer),
    #[cfg(all(feature = "stand-in", not(feature = "nvidia")))]
    ("serving", serving),
    #[cfg(all(feature = "stand-in", not(feature = "nvidia")))]
    ("serving_with_lens_log", serving_with_lens_log),
    #[cfg(all(feature = "stand-in", not(feature = "nvidia")))]
    ("serving_with_memory_files", serving_with_memory_files),
];

#[path = "../../../../shared/vmm/src/skipped.rs"]
mod skipped;

pub fn main() {
    if let (Ok(case), Some(folder)) = (env::var(CASE_VARIABLE), env::var_os(FOLDER_VARIABLE)) {
        let (_, run) = CASES.iter().find(|(name, _)| *name == case).unwrap();
        run(Path::new(&folder));
        return;
    }
    if let Some(refusal) = Support::probe().refusal() {
        skipped::skipped(refusal);
        return;
    }
    let mut failed = Vec::new();
    for (name, _) in CASES {
        let folder = env::temp_dir().join(format!("gh-daemon-jail-{}-{name}", process::id()));
        set_up(&folder);
        let done = Command::new(env::current_exe().unwrap())
            .env(CASE_VARIABLE, name)
            .env(FOLDER_VARIABLE, &folder)
            .env_remove("GUESTHOUSE_JAIL")
            .status()
            .unwrap();
        let _ = fs::remove_dir_all(&folder);
        println!("{name} ... {}", if done.success() { "ok" } else { "FAILED" });
        if !done.success() {
            failed.push(name);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}
