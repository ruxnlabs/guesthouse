//! Some of a drive's partitions given to a guest as a disk of their own, while the host keeps using the
//! drive's other partitions. A disk is made around them with a GPT of its own (`guesthouse-drive-layout`):
//! each partition at its own place with its type, GUID, flags and name, zeros between them, and the
//! drive's own GUID, as the system on them may look for any of those. Nothing outside the chosen
//! partitions can be read or written through it.
//!
//! The app opens each partition exclusively, as it does a whole drive, so the host can't mount one while
//! the machine runs, and hands them to [`PROGRAM`], which serves the made disk over a socket QEMU is
//! handed, in NBD. It ends when QEMU lets go of the socket.
//!
//! Only a GPT drive's partitions: an MBR's have no GUID for a system to find itself by, and a GPT made
//! around them would change how it starts.

use super::{busy_partition, cannot_open, missing, node};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::Drive;
use crate::usb::sysfs_text;
use guesthouse_daemon::handover::{KEPT_ABOVE, leave_open_at};
use guesthouse_drive_layout::{Layout, LayoutError, Partition};
use rustix::fs::OFlags;
use rustix::io::{Errno, fcntl_dupfd_cloexec};
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

/// What serves the made disk to QEMU.
pub const PROGRAM: &str = "guesthouse-partitions";
/// Where it finds the socket, and each partition from the next number on, in the drive's order.
pub const SOCKET_FD: RawFd = 3;
pub const FIRST_PART_FD: RawFd = 4;
/// Where it says what went wrong, in the run folder.
const LOG_FILE: &str = "partitions.log";
/// A sysfs start or size is always in these, whatever the drive's own blocks are.
const SECTOR_BYTES: u64 = 512;
const GPT: &str = "gpt";

/// The made disk, as the app works it out and the server is told it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Made {
    pub block_size: u32,
    /// The drive's own GUID.
    pub disk_guid: [u8; 16],
    pub partitions: Vec<MadePart>,
}

/// One partition of the made disk, at the same block as on the drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadePart {
    pub start: u64,
    pub blocks: u64,
    pub type_guid: [u8; 16],
    pub guid: [u8; 16],
    pub attributes: u64,
    pub name: String,
}

impl Made {
    pub fn layout(&self) -> std::result::Result<Layout, LayoutError> {
        let partitions = self.partitions.iter().map(|part| Partition {
            start: part.start,
            blocks: part.blocks,
            type_guid: part.type_guid,
            guid: part.guid,
            attributes: part.attributes,
            name: part.name.clone(),
        });
        Layout::new(self.block_size, self.disk_guid, partitions.collect())
    }
}

/// A GUID as udev writes it, `c12a7328-f81f-11d2-ba4b-00a0c93ec93b`, as a GPT stores it: the first
/// three fields little-endian, the rest as written.
pub fn guid_bytes(text: &str) -> Option<[u8; 16]> {
    let fields: Vec<&str> = text.split('-').collect();
    let lengths: Vec<usize> = fields.iter().map(|field| field.len()).collect();
    if lengths != [8, 4, 4, 4, 12] {
        return None;
    }
    let hex: String = fields.concat();
    let mut bytes = [0u8; 16];
    for (at, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    bytes[0..4].reverse();
    bytes[4..6].reverse();
    bytes[6..8].reverse();
    Some(bytes)
}

/// What udev writes with `\xNN` for any byte it won't write plainly, as a space in a name.
pub(crate) fn unescape_udev(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let code = bytes
            .get(at..at + 4)
            .filter(|part| part.starts_with(b"\\x"))
            .and_then(|part| u8::from_str_radix(std::str::from_utf8(&part[2..]).ok()?, 16).ok());
        if let Some(byte) = code {
            out.push(byte);
            at += 4;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The kernel's name for a block device a link leads to.
fn kernel_name(path: &Path) -> Option<String> {
    let real = fs::canonicalize(path).ok()?;
    Some(real.file_name()?.to_string_lossy().into_owned())
}

pub(crate) fn partition_node(context: &Context, uuid: &str) -> std::path::PathBuf {
    context.partition_ids.join(uuid)
}

fn not_on_drive(drive: &Drive, uuid: &str) -> String {
    format!("The partition {uuid} is not on the drive {}.", drive.id)
}

pub(crate) fn missing_partition(drive: &Drive, uuid: &str) -> String {
    format!(
        "The partition {uuid} of the drive {} is missing. Plug the drive in again, or remove it in the settings.",
        drive.id
    )
}

/// The kernel names of the drive and of each of its chosen partitions, in the drive's order, or why
/// one isn't there or isn't the drive's.
pub(crate) fn kernel_names(context: &Context, drive: &Drive) -> Result<(String, Vec<String>)> {
    let disk = kernel_name(&node(context, drive)).ok_or_else(|| Failure(missing(&drive.id)))?;
    let mut parts = Vec::new();
    for uuid in &drive.partitions {
        let name = kernel_name(&partition_node(context, uuid))
            .ok_or_else(|| Failure(missing_partition(drive, uuid)))?;
        // The kernel lists a disk's partitions inside its folder: one that isn't there is another's.
        if !context.block_devices.join(&disk).join(&name).join(super::PARTITION_FILE).exists() {
            return Err(Failure(not_on_drive(drive, uuid)));
        }
        parts.push(name);
    }
    Ok((disk, parts))
}

/// The made disk for `drive`, from what sysfs and udev know of its partitions now.
pub fn made(context: &Context, drive: &Drive) -> Result<Made> {
    let (disk, parts) = kernel_names(context, drive)?;
    let queue = context.block_devices.join(&disk).join("queue");
    let block_size: u32 = sysfs_text(&queue.join("logical_block_size")).parse().unwrap_or(512);
    let mut disk_guid = None;
    let mut partitions = Vec::new();
    for (uuid, name) in drive.partitions.iter().zip(&parts) {
        let folder = context.block_devices.join(name);
        let device = sysfs_text(&folder.join("dev"));
        let value = |property: &str| super::udev_value(context, &device, property);
        if value("ID_PART_ENTRY_SCHEME") != GPT {
            return Err(Failure(format!(
                "The partition {uuid} of {} is in an MBR table. Only a GPT drive's partitions can be given.",
                drive.id
            )));
        }
        let unknown = || {
            Failure(format!("udev doesn't know the partition {uuid} of {} well enough to give it.", drive.id))
        };
        let guid = guid_bytes(&value("ID_PART_ENTRY_UUID")).ok_or_else(unknown)?;
        let type_guid = guid_bytes(&value("ID_PART_ENTRY_TYPE")).ok_or_else(unknown)?;
        disk_guid = disk_guid.or_else(|| guid_bytes(&value("ID_PART_TABLE_UUID")));
        let flags = value("ID_PART_ENTRY_FLAGS");
        let attributes = match flags.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).map_err(|_| unknown())?,
            None if flags.is_empty() => 0,
            None => return Err(unknown()),
        };
        let in_sectors = |file: &str| sysfs_text(&folder.join(file)).parse::<u64>().ok();
        let (start, size) = in_sectors("start").zip(in_sectors("size")).ok_or_else(unknown)?;
        let block = u64::from(block_size);
        let (start, size) = (start * SECTOR_BYTES, size * SECTOR_BYTES);
        if !start.is_multiple_of(block) || !size.is_multiple_of(block) {
            return Err(unknown());
        }
        let name = unescape_udev(&value("ID_PART_ENTRY_NAME"));
        partitions.push(MadePart {
            start: start / block,
            blocks: size / block,
            type_guid,
            guid,
            attributes,
            name,
        });
    }
    let disk_guid = disk_guid.ok_or_else(|| {
        Failure(format!("udev doesn't know the GPT of the drive {} well enough to give it.", drive.id))
    })?;
    let made = Made { block_size, disk_guid, partitions };
    made.layout()
        .map_err(|error| Failure(format!("The partitions of {} can't be made a disk: {error}.", drive.id)))?;
    Ok(made)
}

/// Opens one partition as a whole drive is opened: exclusive, so the kernel refuses it while the host has
/// it mounted, and a mount while this has it; past the system's cache, as the guest has its own.
fn open_partition(context: &Context, drive: &Drive, uuid: &str) -> Result<File> {
    let path = partition_node(context, uuid);
    if fs::metadata(&path).is_ok_and(|found| !found.file_type().is_block_device()) {
        return Err(Failure(format!("The partition {uuid} of {} is not a partition.", drive.id)));
    }
    let opened = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags((OFlags::EXCL | OFlags::DIRECT).bits() as i32)
        .open(&path);
    let file = opened.map_err(|error| match Errno::from_io_error(&error) {
        Some(Errno::BUSY) => Failure(busy_partition(context, drive, uuid)),
        Some(Errno::ACCESS | Errno::PERM) => Failure(cannot_open(&drive.title())),
        Some(Errno::NOENT) => Failure(missing_partition(drive, uuid)),
        _ => Failure(format!("Could not open the partition {uuid} of {}: {error}.", drive.id)),
    })?;
    if !file.metadata().is_ok_and(|found| found.file_type().is_block_device()) {
        return Err(Failure(format!("The partition {uuid} of {} is not a partition.", drive.id)));
    }
    Ok(file)
}

/// Opens the drive's chosen partitions and starts the server of the disk made around them. Returns
/// QEMU's end of the socket, kept above the numbers QEMU sees it at. The server ends when QEMU lets go of
/// it, or at once if this is dropped before a QEMU has it.
pub fn open(context: &Context, drive: &Drive) -> Result<OwnedFd> {
    let made = made(context, drive)?;
    let mut opened = Vec::new();
    for uuid in &drive.partitions {
        opened.push(OwnedFd::from(open_partition(context, drive, uuid)?));
    }
    let (theirs, qemus) = socketpair(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)
        .map_err(io::Error::from)?;
    let kept = |fd: &OwnedFd| fcntl_dupfd_cloexec(fd, KEPT_ABOVE).map_err(io::Error::from);
    let socket = kept(&theirs)?;
    let parts = opened.iter().map(kept).collect::<io::Result<Vec<OwnedFd>>>()?;
    let mut placed = vec![(&socket, SOCKET_FD)];
    placed.extend(parts.iter().zip(FIRST_PART_FD..));
    let program = context.paths.binary(PROGRAM);
    let said = serde_json::to_string(&made).map_err(|error| Failure(error.to_string()))?;
    let log = OpenOptions::new().create(true).append(true).open(context.run_folder(None).join(LOG_FILE));
    let mut command = Command::new(&program);
    command.arg(said).stdin(Stdio::null()).stdout(Stdio::null());
    command.stderr(log.map_or_else(|_| Stdio::null(), Stdio::from));
    leave_open_at(&mut command, &placed);
    let mut server = crate::daemon::detached(&mut command)
        .spawn()
        .map_err(|error| Failure(format!("Could not start {}: {error}.", program.display())))?;
    // Waited for, so it leaves nothing behind when it ends while the app runs.
    std::thread::spawn(move || server.wait());
    Ok(fcntl_dupfd_cloexec(&qemus, KEPT_ABOVE).map_err(io::Error::from)?)
}

#[cfg(test)]
pub(crate) mod tests;
