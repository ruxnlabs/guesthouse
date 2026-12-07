// Every test works in a folder of its own under the temporary folder, which on a Mac is on the
// system's APFS volume, so the clones are real ones.

use super::*;
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU32, Ordering};

const MIB: u64 = 1 << 20;
/// The test disk's size: large enough that a clone holding none of it on its own is plain to see.
const DISK_BYTES: u64 = 16 * MIB;

/// A machines folder with one stopped machine, `win`, removed when dropped.
struct Scratch {
    root: PathBuf,
    machines: PathBuf,
}

impl Scratch {
    fn new() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("gh-snapshots-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let machines = root.join("Machines");
        let folder = machines.join("win");
        fs::create_dir_all(&folder).unwrap();
        let settings = serde_json::json!({
            "name": "Windows 11", "kind": "windows", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
        });
        fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();
        fs::write(folder.join("code.fd"), "code").unwrap();
        let scratch = Scratch { root, machines };
        scratch.fill_disk(0x11);
        scratch.set_vars("first");
        scratch
    }

    fn folder(&self) -> PathBuf {
        self.machines.join("win")
    }

    fn disk(&self) -> PathBuf {
        self.folder().join("disk.img")
    }

    fn vars(&self) -> PathBuf {
        self.folder().join("vars.fd")
    }

    fn snapshots(&self) -> PathBuf {
        self.folder().join(FOLDER)
    }

    /// Writes the whole disk with `byte`, in place, as a guest writes it.
    fn fill_disk(&self, byte: u8) {
        let mut disk = File::options().create(true).write(true).truncate(false).open(self.disk()).unwrap();
        disk.write_all(&vec![byte; DISK_BYTES as usize]).unwrap();
        disk.sync_all().unwrap();
    }

    /// Writes `bytes` of `byte` at the start of the disk, in place.
    fn write_disk_start(&self, byte: u8, bytes: u64) {
        let mut disk = File::options().write(true).open(self.disk()).unwrap();
        disk.seek(SeekFrom::Start(0)).unwrap();
        disk.write_all(&vec![byte; bytes as usize]).unwrap();
        disk.sync_all().unwrap();
    }

    fn disk_holds(&self, byte: u8) -> bool {
        fs::read(self.disk()).unwrap().iter().all(|held| *held == byte)
    }

    fn set_vars(&self, text: &str) {
        fs::write(self.vars(), text).unwrap();
    }

    fn vars_say(&self) -> String {
        fs::read_to_string(self.vars()).unwrap()
    }

    fn take(&self, name: &str, now: u64) -> Result<u64, String> {
        take(&self.machines, "win", name, now)
    }

    fn names(&self) -> Vec<String> {
        list(&self.machines, "win").unwrap().into_iter().map(|shown| shown.name).collect()
    }

    fn index(&self) -> Index {
        read_index(&self.snapshots()).unwrap()
    }

    fn machine(&self) -> Machine {
        store::find(&self.machines, "win").unwrap()
    }

    /// Marks the machine running as the agent does, with this test's own process as its QEMU.
    fn mark_running(&self) {
        let run = store::run_folder(&self.machines, "win");
        fs::create_dir_all(&run).unwrap();
        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run.join(PID_FILE), &me).unwrap();
    }

    fn set_setting(&self, key: &str, value: serde_json::Value) {
        let path = self.folder().join(store::MACHINE_FILE);
        let mut settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        settings[key] = value;
        fs::write(path, settings.to_string()).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn going_back_puts_the_disk_and_the_firmware_settings_back_and_keeps_every_snapshot() {
    let scratch = Scratch::new();
    assert!(scratch.names().is_empty());
    let clean = scratch.take(" Clean ", 100).unwrap();
    scratch.fill_disk(0x22);
    scratch.set_vars("second");
    let later = scratch.take("Later", 200).unwrap();
    scratch.fill_disk(0x33);
    scratch.set_vars("third");
    assert_eq!(scratch.names(), ["Clean", "Later"]);

    go_back(&scratch.machines, "win", clean).unwrap();
    assert!(scratch.disk_holds(0x11) && scratch.vars_say() == "first", "going back must be complete");
    assert_eq!(scratch.names(), ["Clean", "Later"], "other snapshots stay");
    go_back(&scratch.machines, "win", later).unwrap();
    assert!(scratch.disk_holds(0x22) && scratch.vars_say() == "second");
    // The machine's disk is its own file again: writing it leaves the snapshot as it was.
    scratch.fill_disk(0x44);
    go_back(&scratch.machines, "win", later).unwrap();
    assert!(scratch.disk_holds(0x22), "a snapshot is not changed by going back to it");

    let beside = |file: PathBuf| with_suffix(&file, GOING_BACK_SUFFIX).exists();
    assert!(!beside(scratch.disk()) && !beside(scratch.vars()));
    assert_eq!(scratch.index().going_back, None);
    let settings = fs::read_to_string(scratch.folder().join(store::MACHINE_FILE)).unwrap();
    assert!(settings.contains("Windows 11"), "machine.json is the person's and stays");
}

#[test]
fn a_disk_grown_since_shrinks_back() {
    let scratch = Scratch::new();
    let before = scratch.take("Before growing", 1).unwrap();
    File::options().write(true).open(scratch.disk()).unwrap().set_len(DISK_BYTES * 4).unwrap();
    go_back(&scratch.machines, "win", before).unwrap();
    assert_eq!(fs::metadata(scratch.disk()).unwrap().len(), DISK_BYTES);
}

#[test]
fn a_snapshot_shares_its_blocks_with_the_disk_until_the_guest_writes() {
    let scratch = Scratch::new();
    let disk_own = private_bytes(&scratch.disk()).expect("APFS says what a file holds of its own");
    assert!(disk_own >= DISK_BYTES, "the disk holds all of itself before it is cloned");
    let id = scratch.take("Shared", 1).unwrap();
    let kept = scratch.snapshots().join(id.to_string()).join(DISK);
    assert!(private_bytes(&kept).unwrap() < MIB, "a fresh clone holds nothing of its own");
    assert!(private_bytes(&scratch.disk()).unwrap() < MIB, "nor does the disk it shares with");
    assert!(list(&scratch.machines, "win").unwrap()[0].own_bytes.unwrap() < MIB);

    scratch.write_disk_start(0x55, 4 * MIB);
    let own = list(&scratch.machines, "win").unwrap()[0].own_bytes.unwrap();
    assert!((4 * MIB..DISK_BYTES).contains(&own), "the snapshot keeps what the guest wrote over: {own}");
}

#[test]
fn deleting_removes_the_snapshot_and_its_files_and_is_allowed_while_running() {
    let scratch = Scratch::new();
    let first = scratch.take("First", 1).unwrap();
    let second = scratch.take("Second", 2).unwrap();
    scratch.mark_running();
    delete(&scratch.machines, "win", second).unwrap();
    assert_eq!(scratch.names(), ["First"]);
    assert!(!scratch.snapshots().join(second.to_string()).exists());
    assert!(scratch.snapshots().join(first.to_string()).join(FIRMWARE_VARS).is_file());
    assert_eq!(delete(&scratch.machines, "win", second), Err(GONE.into()));
    fs::remove_file(store::run_folder(&scratch.machines, "win").join(PID_FILE)).unwrap();
    assert_eq!(go_back(&scratch.machines, "win", second), Err(GONE.into()));
    assert!(scratch.take("Third", 3).unwrap() > second, "an ID is never given twice");
}

#[test]
fn a_running_machine_or_an_unfinished_install_is_refused_and_nothing_changes() {
    let scratch = Scratch::new();
    let id = scratch.take("Clean", 1).unwrap();
    scratch.fill_disk(0x22);
    scratch.mark_running();
    assert_eq!(scratch.take("Running", 2), Err("Shut Windows 11 down first.".into()));
    assert_eq!(go_back(&scratch.machines, "win", id), Err("Shut Windows 11 down first.".into()));
    assert!(scratch.disk_holds(0x22) && scratch.names() == ["Clean"]);
    // A pid file the machine's QEMU left when it ended doesn't count.
    let run = store::run_folder(&scratch.machines, "win");
    process::write_file(
        &run.join(PID_FILE),
        &process::Pid { pid: std::process::id() as i32, started: "1.0".into() },
    )
    .unwrap();
    scratch.take("Stopped", 3).unwrap();

    scratch.set_setting("installer", "installer.iso".into());
    assert_eq!(scratch.take("Installing", 4), Err("Windows 11 has not finished installing.".into()));
    assert_eq!(go_back(&scratch.machines, "win", id), Err("Windows 11 has not finished installing.".into()));
    assert_eq!(scratch.names(), ["Clean", "Stopped"]);
}

#[test]
fn names_and_the_count_follow_the_shared_rules() {
    let scratch = Scratch::new();
    scratch.take("Clean", 1).unwrap();
    assert_eq!(scratch.take("Clean ", 2), Err(mac_host::NAME_TAKEN.into()));
    assert!(scratch.take("", 2).unwrap_err().contains("needs a name"));
    while scratch.names().len() < MOST {
        let name = format!("n{}", scratch.names().len());
        scratch.take(&name, 3).unwrap();
    }
    assert!(scratch.take("one more", 4).unwrap_err().contains("Delete one first"));
    assert_eq!(scratch.names().len(), MOST);
}

#[test]
fn a_going_back_cut_short_after_the_mark_is_finished_before_a_start() {
    let scratch = Scratch::new();
    let id = scratch.take("Clean", 1).unwrap();
    scratch.fill_disk(0x22);
    scratch.set_vars("later");
    // As a crash leaves it after the firmware settings were renamed into place but not the disk.
    let kept = scratch.snapshots().join(id.to_string());
    fs::copy(kept.join(DISK), with_suffix(&scratch.disk(), GOING_BACK_SUFFIX)).unwrap();
    fs::copy(kept.join(FIRMWARE_VARS), scratch.vars()).unwrap();
    write_index(&scratch.snapshots(), &Index { going_back: Some(id), ..scratch.index() }).unwrap();

    finish_going_back(&scratch.machine()).unwrap();
    assert!(scratch.disk_holds(0x11) && scratch.vars_say() == "first");
    assert!(!with_suffix(&scratch.disk(), GOING_BACK_SUFFIX).exists());
    assert_eq!(scratch.index().going_back, None);
}

#[test]
fn a_going_back_cut_short_before_the_mark_leaves_the_machine_as_it_was() {
    let scratch = Scratch::new();
    scratch.take("Clean", 1).unwrap();
    scratch.fill_disk(0x22);
    for file in [scratch.disk(), scratch.vars()] {
        fs::write(with_suffix(&file, GOING_BACK_SUFFIX), "half made").unwrap();
    }
    finish_going_back(&scratch.machine()).unwrap();
    assert!(scratch.disk_holds(0x22) && scratch.vars_say() == "first");
    for file in [scratch.disk(), scratch.vars()] {
        assert!(!with_suffix(&file, GOING_BACK_SUFFIX).exists());
    }
}

#[test]
fn a_machine_with_no_snapshots_starts_without_a_snapshots_folder_being_made() {
    let scratch = Scratch::new();
    finish_going_back(&scratch.machine()).unwrap();
    assert!(!scratch.snapshots().exists());
}

#[test]
fn what_a_crash_left_while_taking_or_deleting_is_cleared_by_the_next_snapshot() {
    let scratch = Scratch::new();
    let kept = scratch.take("Kept", 1).unwrap();
    for leftover in ["7", "8.taking"] {
        fs::create_dir_all(scratch.snapshots().join(leftover)).unwrap();
        fs::write(scratch.snapshots().join(leftover).join(DISK), "x").unwrap();
    }
    fs::write(scratch.snapshots().join("notes.txt"), "the person's").unwrap();
    scratch.take("Next", 2).unwrap();
    assert!(!scratch.snapshots().join("7").exists() && !scratch.snapshots().join("8.taking").exists());
    assert!(scratch.snapshots().join(kept.to_string()).is_dir());
    assert!(scratch.snapshots().join("notes.txt").exists(), "what isn't ours is left alone");
}

#[test]
fn a_missing_disk_takes_no_snapshot_and_leaves_nothing_behind() {
    let scratch = Scratch::new();
    fs::remove_file(scratch.disk()).unwrap();
    assert!(scratch.take("No disk", 1).unwrap_err().contains("is not there"));
    assert!(scratch.names().is_empty());
    let left: Vec<_> =
        fs::read_dir(scratch.snapshots()).unwrap().flatten().map(|entry| entry.file_name()).collect();
    assert_eq!(left, [LOCK], "only the lock is left");
}

#[test]
fn a_snapshot_whose_files_are_gone_leaves_the_machine_as_it_is() {
    let scratch = Scratch::new();
    let id = scratch.take("Clean", 1).unwrap();
    scratch.fill_disk(0x22);
    fs::remove_file(scratch.snapshots().join(id.to_string()).join(DISK)).unwrap();
    assert!(go_back(&scratch.machines, "win", id).unwrap_err().contains("files are gone"));
    assert!(scratch.disk_holds(0x22) && scratch.vars_say() == "first");
    assert!(!with_suffix(&scratch.vars(), GOING_BACK_SUFFIX).exists());
}

/// A Linux machine's reported driver version goes with its disk: the machine's graphics device is
/// chosen by it, and a disk from before a driver has the older module again.
#[test]
fn going_back_puts_a_linux_guests_reported_driver_version_back_with_its_disk() {
    let scratch = Scratch::new();
    let file = scratch.folder().join(store::MACHINE_FILE);
    fs::write(&file, fs::read_to_string(&file).unwrap().replace("windows", "linux")).unwrap();
    let reported = || driver_version::reported_version(&scratch.folder());
    let before = take(&scratch.machines, "win", "no driver reported", 1).unwrap();
    driver_version::record_reported(&scratch.folder(), "0.1.15").unwrap();
    let older = take(&scratch.machines, "win", "older driver", 2).unwrap();
    driver_version::record_reported(&scratch.folder(), "0.1.16").unwrap();
    go_back(&scratch.machines, "win", older).unwrap();
    assert_eq!(reported().as_deref(), Some("0.1.15"));
    go_back(&scratch.machines, "win", before).unwrap();
    assert_eq!(reported(), None, "a snapshot that kept none leaves it unknown");
}

#[test]
fn going_back_leaves_a_windows_machines_reported_driver_version_alone() {
    let scratch = Scratch::new();
    let snapshot = take(&scratch.machines, "win", "first", 1).unwrap();
    driver_version::record_reported(&scratch.folder(), "0.3.220").unwrap();
    go_back(&scratch.machines, "win", snapshot).unwrap();
    assert_eq!(driver_version::reported_version(&scratch.folder()).as_deref(), Some("0.3.220"));
}
