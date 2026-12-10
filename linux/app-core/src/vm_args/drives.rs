//! The host's drives a guest has: the one it may start from in place of a disk image, and those beside
//! its disk, on the controller's free ports.

use super::arguments::{SYSTEM_NODE, words};
use super::disk_node::{Cache, DiskOptions, disk_node};
use super::{Boot, VmPlan};
use crate::host_drives::FIRST_DRIVE_FD;
use crate::machine::{Drive, ExtraDisk, Machine};
use crate::text::qemu_value;

/// The disk has the controller's first port, and the two discs the next two.
const FIRST_FREE_PORT: usize = 3;
const CONTROLLER: &str = "ahci";
/// A macOS guest's controller, where OpenCore, the disk and the installer have ports 2 to 4.
const MACOS_CONTROLLER: &str = "sata";
const MACOS_FIRST_FREE_PORT: usize = 5;
/// Begins the note on the system drive's set, after which come the machine's id and the drive's name.
/// The app finds which machine a QEMU runs by this, as nothing else in QEMU's words names the drive
/// then.
const SYSTEM_DRIVE_MARK: &str = "guesthouse-system-drive:";

/// A drive's node. Direct, as QEMU only finds the descriptor in its set for a block node that is
/// direct too.
fn host_device_node(name: &str, file: &str) -> String {
    format!("{}{file},cache.direct=on,discard=unmap", node_start(name))
}

/// A drive's node up to its file.
fn node_start(name: &str) -> String {
    format!("driver=host_device,node-name={name},filename=")
}

/// The node of a disk made around some of a drive's partitions: NBD, on the socket QEMU is handed at
/// `fd`, served by the app's helper (see [`crate::host_drives::partitions`]). The node can't be in a set:
/// QEMU closes what it puts in one before the disk is opened, and NBD takes the socket by its number.
fn partitions_node(name: &str, fd: i32, note: &str) -> String {
    format!("driver=nbd,node-name={name},server.type=fd,server.str={fd}{note}")
}

/// The mark of the system drive `id` of the machine `machine_id`, after the name of what carries it.
fn system_drive_mark(machine_id: &str, id: &str) -> String {
    format!("={SYSTEM_DRIVE_MARK}{}:{}", qemu_value(machine_id), qemu_value(id))
}

/// The note on the set of the system drive `id` of the machine `machine_id`.
fn system_drive_note(machine_id: &str, id: &str) -> String {
    format!(",opaque{}", system_drive_mark(machine_id, id))
}

/// The same for some of the drive's partitions, as the name of the export, which the helper takes
/// whatever it is.
fn system_partitions_note(machine_id: &str, id: &str) -> String {
    format!(",export{}", system_drive_mark(machine_id, id))
}

/// Whether one of QEMU's words opens the drive `id` as the machine's system disk: the note on its set or
/// its export, or for a QEMU that opens it by its path, the node, which has no machine's id.
pub fn names_system_drive(word: &[u8], machine_id: &str, id: &str) -> bool {
    let marked = system_drive_note(machine_id, id);
    let exported = system_partitions_note(machine_id, id);
    let id = qemu_value(id);
    let by_path = format!("/{id},");
    let has_path = word
        .windows(by_path.len())
        .enumerate()
        .any(|(at, part)| part == by_path.as_bytes() && word.get(at + by_path.len()) != Some(&b','));
    word.ends_with(marked.as_bytes())
        || word.ends_with(exported.as_bytes())
        || (word.starts_with(node_start(SYSTEM_NODE).as_bytes()) && has_path)
}

fn supports_extra_drives(machine: &Machine, boot: &Boot) -> bool {
    let has_controller =
        matches!(boot, Boot::Plain { .. } | Boot::Gpu | Boot::OwnLinux { .. } | Boot::Macos(_));
    !machine.installing && has_controller
}

impl VmPlan {
    /// The drives this start gives the guest. Not during an install, so Windows setup can't offer a
    /// drive of the host's as a place to put Windows. Ubuntu's machine line has no controller for them.
    pub(super) fn drives_for(machine: &Machine, boot: &Boot) -> Vec<Drive> {
        if supports_extra_drives(machine, boot) { machine.drives.clone() } else { Vec::new() }
    }

    /// Extra virtual disks (`qcow2`), attached beside `drives` on the controller's free ports.
    pub(super) fn extra_disks_for(machine: &Machine, boot: &Boot) -> Vec<ExtraDisk> {
        if supports_extra_drives(machine, boot) { machine.extra_disks.clone() } else { Vec::new() }
    }

    /// The drives the app opens for QEMU, in the order of their numbers from [`FIRST_DRIVE_FD`]: the
    /// one it starts from, then those beside its disk.
    pub fn opened_drives(&self) -> Vec<Drive> {
        self.system_drive.iter().chain(&self.drives).cloned().collect()
    }

    /// The node named `name` for `drive`, which is at `at` in [`VmPlan::opened_drives`], as QEMU's
    /// words. A whole drive is a file the app handed over, which QEMU finds in a set of its own by
    /// number, or for a QEMU the app didn't start, a path. Some of its partitions are a socket.
    /// `system` marks it as the machine's system drive.
    fn drive_node(&self, name: &str, drive: &Drive, at: usize, system: bool) -> Vec<String> {
        let fd = FIRST_DRIVE_FD + at as i32;
        if !drive.partitions.is_empty() {
            let note = if system { system_partitions_note(&self.name, &drive.id) } else { String::new() };
            return words(&["-blockdev", &partitions_node(name, fd, &note)]);
        }
        if let Some(folder) = &self.drives_by_path {
            let file = qemu_value(&folder.join(&drive.id).to_string_lossy());
            return words(&["-blockdev", &host_device_node(name, &file)]);
        }
        let note = if system { system_drive_note(&self.name, &drive.id) } else { String::new() };
        let file = format!("/dev/fdset/{fd}");
        words(&["-add-fd", &format!("fd={fd},set={fd}{note}"), "-blockdev", &host_device_node(name, &file)])
    }

    /// The system disk's node for a machine that starts from a drive, as QEMU's words.
    pub(super) fn system_drive_arguments(&self) -> Option<Vec<String>> {
        let drive = self.system_drive.as_ref()?;
        Some(self.drive_node(SYSTEM_NODE, drive, 0, true))
    }

    /// Each drive as [`VmPlan::drive_node`] makes it. Extra virtual disks follow on the remaining ports.
    /// Last in the line, so every device a guest was installed with keeps its place.
    pub(super) fn drive_arguments(&self) -> Vec<String> {
        let mut arguments = Vec::new();
        let (controller, first_port) = match &self.boot {
            Boot::Macos(_) => (MACOS_CONTROLLER, MACOS_FIRST_FREE_PORT),
            _ => (CONTROLLER, FIRST_FREE_PORT),
        };
        let before = usize::from(self.system_drive.is_some());
        for (at, drive) in self.drives.iter().enumerate() {
            let number = at + 1;
            let device = format!("ide-hd,bus={controller}.{},drive=drive{number}", first_port + at);
            arguments.extend(self.drive_node(&format!("drive{number}"), drive, before + at, false));
            arguments.extend(words(&["-device", &device]));
        }
        let options = DiskOptions { cache: Some(Cache::Writeback), discard: true };
        for (at, disk) in self.extra_disks.iter().enumerate() {
            let number = at + 1;
            let node_name = format!("extra{number}");
            let port = first_port + self.drives.len() + at;
            let node = disk_node(&node_name, &disk.path, &[], options);
            let device = format!("ide-hd,bus={controller}.{port},drive={node_name}");
            arguments.extend(words(&["-blockdev", &node, "-device", &device]));
        }
        arguments
    }
}
