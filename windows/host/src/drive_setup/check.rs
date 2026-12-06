//! What the system on a drive machine's partitions is, from what Windows can read without mounting
//! its root: the EFI partition's files (boot loader entries, GRUB's settings, kernel names) and the
//! first blocks of each other partition (its file system's signature and UUID). Pure: the reading
//! is `windows::drive_setup`'s.

use super::entry::Boot;
use super::grub_image::GrubImage;
use guesthouse_control::{DriveCheck, Support};
use std::collections::BTreeMap;

/// How much of a partition's start `file_system` needs: btrfs's superblock is at 64 KiB.
pub const HEAD_BYTES: usize = 0x10000 + 0x1000;

/// The files of an EFI partition that were read: every path seen (with `/` between its parts, as
/// on the partition), the text of the small settings files among them, and what its GRUB images
/// carry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EspTree {
    files: BTreeMap<String, Option<String>>,
    grub: BTreeMap<String, GrubImage>,
}

impl EspTree {
    pub fn add(&mut self, path: &str, text: Option<String>) {
        self.files.insert(path.trim_start_matches('/').replace('\\', "/"), text);
    }

    /// What the GRUB image at `path` carries, as `grub_image::read` found it.
    pub fn add_grub(&mut self, path: &str, image: GrubImage) {
        self.grub.insert(path.trim_start_matches('/').replace('\\', "/").to_ascii_lowercase(), image);
    }

    pub fn grub_image(&self, path: &str) -> Option<&GrubImage> {
        self.grub.get(&path.to_ascii_lowercase())
    }

    /// The path as the partition spells it, found without regard to case, as FAT keeps it.
    pub fn find(&self, path: &str) -> Option<&str> {
        self.files.keys().find(|key| key.eq_ignore_ascii_case(path)).map(String::as_str)
    }

    pub fn text(&self, path: &str) -> Option<&str> {
        let key = self.find(path)?;
        self.files.get(key)?.as_deref()
    }

    /// The paths directly in folder `folder`, as the partition spells them.
    pub fn in_folder<'a>(&'a self, folder: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        let prefix = format!("{}/", folder.trim_end_matches('/').to_ascii_lowercase());
        self.files.keys().map(String::as_str).filter(move |key| {
            let lower = key.to_ascii_lowercase();
            lower.strip_prefix(&prefix).is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
        })
    }

    /// The names of the folders under `EFI/`, lower-case: one per loader or distribution.
    pub fn efi_folders(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .files
            .keys()
            .filter_map(|key| {
                let lower = key.to_ascii_lowercase();
                let rest = lower.strip_prefix("efi/")?;
                rest.split_once('/').map(|(name, _)| name.to_owned())
            })
            .collect();
        names.dedup();
        names
    }
}

/// A partition's file system, as its first blocks say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fs {
    Ext(&'static str),
    Btrfs,
    Xfs,
    Luks,
    Vfat,
}

impl Fs {
    pub fn words(&self) -> &'static str {
        match self {
            Fs::Ext(name) => name,
            Fs::Btrfs => "btrfs",
            Fs::Xfs => "xfs",
            Fs::Luks => "LUKS",
            Fs::Vfat => "FAT",
        }
    }

    fn holds_linux(&self) -> bool {
        matches!(self, Fs::Ext(_) | Fs::Btrfs | Fs::Xfs)
    }
}

/// A file system and its UUID as `blkid` writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsFacts {
    pub kind: Fs,
    pub uuid: String,
}

/// One of the chosen partitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartFacts {
    pub number: u32,
    /// What its GPT type says, in `partition_disk::kind`'s words.
    pub kind: String,
    /// Its GPT GUID as `PARTUUID=` takes it, lower-case.
    pub part_uuid: String,
    pub fs: Option<FsFacts>,
}

/// A GPT GUID's bytes, as the partition table stores them (the first three parts little-endian), as
/// `PARTUUID=` writes it.
pub fn guid_words(bytes: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{}",
        bytes[3],
        bytes[2],
        bytes[1],
        bytes[0],
        bytes[5],
        bytes[4],
        bytes[7],
        bytes[6],
        bytes[8],
        bytes[9],
        bytes[10..].iter().map(|byte| format!("{byte:02x}")).collect::<String>()
    )
}

/// Sixteen bytes in order, as ext4's, btrfs's and xfs's UUIDs are written.
fn uuid_words(bytes: &[u8]) -> String {
    let hex: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        hex[..4].concat(),
        hex[4..6].concat(),
        hex[6..8].concat(),
        hex[8..10].concat(),
        hex[10..16].concat()
    )
}

/// A FAT volume serial as `blkid` writes it.
pub fn serial_words(serial: u32) -> String {
    format!("{:04X}-{:04X}", serial >> 16, serial & 0xFFFF)
}

/// A FAT UUID (`ABCD-1234`) as its volume serial.
pub fn serial_of(uuid: &str) -> Option<u32> {
    let (high, low) = uuid.split_once('-')?;
    if high.len() != 4 || low.len() != 4 {
        return None;
    }
    Some(u32::from_str_radix(high, 16).ok()? << 16 | u32::from_str_radix(low, 16).ok()?)
}

/// The file system whose signature is in `head`, a partition's first `HEAD_BYTES` (or fewer).
pub fn file_system(head: &[u8]) -> Option<FsFacts> {
    let at = |offset: usize, length: usize| head.get(offset..offset + length);
    if at(0, 6) == Some(b"LUKS\xba\xbe") {
        let uuid = at(168, 40).map(|text| String::from_utf8_lossy(text).trim_end_matches('\0').to_owned());
        return Some(FsFacts { kind: Fs::Luks, uuid: uuid.unwrap_or_default() });
    }
    if at(0, 4) == Some(b"XFSB") {
        return Some(FsFacts { kind: Fs::Xfs, uuid: uuid_words(at(32, 16)?) });
    }
    if at(0x10040, 8) == Some(b"_BHRfS_M") {
        return Some(FsFacts { kind: Fs::Btrfs, uuid: uuid_words(at(0x10020, 16)?) });
    }
    if at(1024 + 56, 2) == Some(&[0x53, 0xEF]) {
        let word = |offset: usize| at(1024 + offset, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let (compat, incompat) = (word(92)?, word(96)?);
        // Extents make it ext4; a journal without them, ext3.
        let name = if incompat & 0x40 != 0 {
            "ext4"
        } else if compat & 0x4 != 0 {
            "ext3"
        } else {
            "ext2"
        };
        return Some(FsFacts { kind: Fs::Ext(name), uuid: uuid_words(at(1024 + 104, 16)?) });
    }
    // FAT's volume serial, which `blkid` writes as its UUID (`ABCD-1234`), is at 67 in FAT32's boot
    // sector and at 39 in FAT12's and FAT16's.
    let serial = if at(82, 5) == Some(b"FAT32") {
        Some(67)
    } else if at(54, 3) == Some(b"FAT") {
        Some(39)
    } else {
        None
    };
    if let Some(offset) = serial {
        let uuid = at(offset, 4).map(|b| serial_words(u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        return Some(FsFacts { kind: Fs::Vfat, uuid: uuid.unwrap_or_default() });
    }
    None
}

/// What was found, and how the one-time boot that sets it up would boot, when it can.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub check: DriveCheck,
    pub boot: Option<Boot>,
    /// The number of the EFI partition, which the setup's boot copies from and leaves out.
    pub esp: Option<u32>,
    /// Its FAT volume serial, which the setup's disk takes for that boot, so the system's own
    /// `UUID=` line for its EFI partition mounts the setup's disk in its place.
    pub esp_serial: Option<u32>,
}

/// The distributions the setup knows, with the words for each.
const FAMILIES: [(&str, &str); 4] =
    [("arch", "Arch Linux"), ("fedora", "Fedora"), ("ubuntu", "Ubuntu"), ("debian", "Debian")];
/// Those built on one of them, which the setup would treat as it, untried: a folder or title word,
/// its name, its family.
const RELATIVES: [(&str, &str, &str); 7] = [
    ("endeavouros", "EndeavourOS", "arch"),
    ("manjaro", "Manjaro", "arch"),
    ("cachyos", "CachyOS", "arch"),
    ("pop", "Pop!_OS", "ubuntu"),
    ("mint", "Linux Mint", "ubuntu"),
    ("neon", "KDE neon", "ubuntu"),
    ("nobara", "Nobara", "fedora"),
];

/// A distribution named in `text` (an entry's title, a folder's name): its family, its name, and
/// whether it's one of the four or one built on them.
fn distribution_in(text: &str) -> Option<(&'static str, &'static str, bool)> {
    let lower = text.to_ascii_lowercase();
    let words: Vec<&str> = lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    if let Some((_, name, family)) = RELATIVES.iter().find(|(word, ..)| words.contains(word)) {
        return Some((family, name, false));
    }
    FAMILIES.iter().find(|(family, _)| words.contains(family)).map(|(family, name)| (*family, *name, true))
}

/// The kernel command line's value for `key`, as `root=UUID=...` gives `UUID=...` for `root`.
fn option<'a>(options: &'a str, key: &str) -> Option<&'a str> {
    options.split_whitespace().find_map(|word| word.strip_prefix(key)?.strip_prefix('='))
}

/// The partition the system's root is on: the one the kernel command line names, or the only Linux
/// file system among them but a separate /boot's (`boot_uuid`), or the one of Linux root's type.
fn root_of<'a>(
    parts: &'a [PartFacts],
    options: Option<&str>,
    boot_uuid: Option<&str>,
) -> Option<&'a PartFacts> {
    if let Some(root) = options.and_then(|options| option(options, "root")) {
        let lower = root.to_ascii_lowercase();
        let named = parts.iter().filter(|part| part.kind != "EFI system").find(|part| {
            let fs_uuid = part.fs.as_ref().map(|fs| fs.uuid.as_str()).unwrap_or_default();
            lower.strip_prefix("uuid=").is_some_and(|uuid| !fs_uuid.is_empty() && uuid == fs_uuid)
                || lower.strip_prefix("partuuid=").is_some_and(|uuid| uuid == part.part_uuid)
        });
        if named.is_some() {
            return named;
        }
    }
    let linux: Vec<&PartFacts> = parts
        .iter()
        .filter(|part| part.fs.as_ref().is_some_and(|fs| fs.kind.holds_linux() || fs.kind == Fs::Luks))
        .filter(|part| boot_uuid.is_none_or(|uuid| part.fs.as_ref().is_none_or(|fs| fs.uuid != uuid)))
        .collect();
    match linux.as_slice() {
        [only] => Some(only),
        _ => linux.iter().find(|part| part.kind == "Linux root").copied(),
    }
}

/// Whether the command line asks for an encrypted root.
fn encrypted(options: &str) -> bool {
    options.split_whitespace().any(|word| {
        word.starts_with("rd.luks")
            || word.starts_with("cryptdevice=")
            || word.starts_with("root=/dev/mapper/")
    })
}

fn verdict(
    system: &str,
    family: &str,
    loader: &str,
    file_system: &str,
    support: Support,
    reason: &str,
) -> DriveCheck {
    DriveCheck {
        system: system.to_owned(),
        family: family.to_owned(),
        loader: loader.to_owned(),
        file_system: file_system.to_owned(),
        support,
        reason: reason.to_owned(),
    }
}

/// What is on the chosen partitions, and whether Guesthouse can set it up. `esp` is the EFI
/// partition's files, if one was chosen and could be read.
pub fn classify(esp: Option<&EspTree>, parts: &[PartFacts]) -> Found {
    let esp_number = parts.iter().find(|part| part.kind == "EFI system").map(|part| part.number);
    let Some(esp) = esp.filter(|_| esp_number.is_some()) else {
        let check = verdict(
            "",
            "other",
            "",
            "",
            Support::NotSupported,
            "No EFI partition is among the chosen partitions, and the machine boots from it.",
        );
        return Found { check, boot: None, esp: None, esp_serial: None };
    };
    let esp_serial = parts
        .iter()
        .find(|part| part.kind == "EFI system")
        .and_then(|part| part.fs.as_ref())
        .and_then(|fs| serial_of(&fs.uuid));
    let found = super::entry::boot_of(esp, parts);
    let (loader, boot, title) = match &found {
        Ok((boot, title)) => (boot.loader_words(), Some(boot.clone()), title.clone()),
        Err(problem) => (problem.loader, None, problem.title.clone()),
    };
    let folders = esp.efi_folders();
    let named = distribution_in(&title).or_else(|| folders.iter().find_map(|folder| distribution_in(folder)));
    let (family, system, ours) = named.unwrap_or(("other", "", false));
    let options = boot.as_ref().and_then(Boot::options);
    let root = root_of(parts, options.as_deref(), boot.as_ref().and_then(Boot::separate_boot));
    let fs = root.and_then(|part| part.fs.as_ref());
    let fs_words = fs.map(|fs| fs.kind.words()).unwrap_or_default();
    let check = |support, reason: &str| verdict(system, family, loader, fs_words, support, reason);

    let luks = fs.is_some_and(|fs| fs.kind == Fs::Luks) || options.as_deref().is_some_and(encrypted);
    let check = if luks {
        verdict(
            system,
            family,
            loader,
            "LUKS",
            Support::NotSupported,
            "Its system is encrypted (LUKS), which Guesthouse can't set up yet.",
        )
    } else if fs.is_none() {
        check(
            Support::NotSupported,
            "No Linux file system (ext4, btrfs or xfs) was found on the chosen partitions.",
        )
    } else if let Err(problem) = &found {
        check(problem.support, &problem.reason)
    } else if family == "other" {
        check(
            Support::Unknown,
            "Its EFI partition doesn't say which distribution it is. Guesthouse's setup knows Arch, Fedora, Ubuntu and Debian.",
        )
    } else if !ours {
        check(
            Support::Unknown,
            &format!(
                "It's built on {}, which the setup would treat it as; that hasn't been tried.",
                FAMILIES.iter().find(|(f, _)| *f == family).map(|(_, name)| *name).unwrap_or(family)
            ),
        )
    } else {
        check(Support::Supported, "")
    };
    let boot = boot.map(|boot| boot.with_root(fs));
    Found { check, boot, esp: esp_number, esp_serial }
}

/// Why the setup's boot can't be made, as `entry::boot_of` finds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoBoot {
    pub loader: &'static str,
    pub support: Support,
    pub reason: String,
    /// The title of the entry it would have copied, which may name the distribution.
    pub title: String,
}
