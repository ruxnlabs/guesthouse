// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Whether a machine's firmware settings have Secure Boot on. Firmware built without it starts from the same
//! file, checks nothing and says nothing of it.
//!
//! The file is EDK2's: a firmware volume, in it a store, and in that the variables one after another. The guest
//! can write any of it, so every length is checked against what is there.

use crate::disk_image::header::{QCOW2_MAGIC, check_for_storage, check_stands_alone, virtual_size};
use crate::disk_image::{limited_qemu_img, said_by};
use crate::firmware::MOST_SETTINGS_BYTES;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const VOLUME_MARK: &[u8] = b"_FVH";
const VOLUME_MARK_AT: usize = 40;
/// How long the volume's header is, which the store comes after.
const VOLUME_HEADER_LENGTH_AT: usize = 48;

/// The kind of store that says who may change a variable. Secure Boot's keys can be in no other.
const STORE_KIND: [u8; 16] =
    [0x78, 0x2c, 0xf3, 0xaa, 0x7b, 0x94, 0x9a, 0x43, 0xa1, 0x80, 0x2e, 0x14, 0x4e, 0xc3, 0x77, 0x92];
const STORE_HEADER_BYTES: usize = 28;

const VARIABLE_MARK: u16 = 0x55aa;
const VARIABLE_HEADER_BYTES: usize = 60;
const STATE_AT: usize = 2;
const NAME_LENGTH_AT: usize = 36;
const DATA_LENGTH_AT: usize = 40;
const VENDOR_AT: usize = 44;
const VARIABLE_ALIGNMENT: usize = 4;
/// A variable that counts, and one whose replacement was still being written, which counts until that is there.
const WRITTEN: u8 = 0x3f;
const BEING_REPLACED: u8 = 0x3e;

/// The platform key. With one there, the keys are in force.
const PLATFORM_KEY: &str = "PK";
const UEFI: [u8; 16] =
    [0x61, 0xdf, 0xe4, 0x8b, 0xca, 0x93, 0xd2, 0x11, 0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c];
/// The switch in the firmware's setup screen. The firmware makes it, turned on, at its first start with a
/// platform key.
const SWITCH: &str = "SecureBootEnable";
const SWITCH_VENDOR: [u8; 16] =
    [0xc7, 0x0b, 0xa3, 0xf0, 0x08, 0xaf, 0x56, 0x45, 0x99, 0xc4, 0x00, 0x10, 0x09, 0xc9, 0x3a, 0x44];

const QCOW2_CONVERT_SECONDS: u64 = 15;

/// What was found in a machine's firmware settings file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Off,
    On,
    /// The settings are in a qcow2 file that could not be safely read (e.g. backed, external data,
    /// oversized, encrypted, corrupt, or invalid for `qemu-img`).
    UnreadableQcow2,
}

/// Whether firmware with Secure Boot would have it on with these settings. Supports both raw `.fd`
/// images and standalone qcow2 firmware settings, read once and bounded by [`MOST_SETTINGS_BYTES`].
pub(super) fn check(settings: &Path) -> State {
    if settings.as_os_str().is_empty() {
        return State::Off;
    }
    let file = match File::open(settings) {
        Ok(file) => file,
        Err(_) => return State::Off,
    };
    let mut raw = Vec::new();
    if file.take(MOST_SETTINGS_BYTES + 1).read_to_end(&mut raw).is_err() {
        return if raw.starts_with(&QCOW2_MAGIC) { State::UnreadableQcow2 } else { State::Off };
    }
    if !raw.starts_with(&QCOW2_MAGIC) {
        let bounded = &raw[..raw.len().min(MOST_SETTINGS_BYTES as usize)];
        return if is_on_in(bounded).unwrap_or(false) { State::On } else { State::Off };
    }
    if raw.len() as u64 > MOST_SETTINGS_BYTES {
        return State::UnreadableQcow2;
    }
    let Some(volume) = convert_checked_qcow2(&raw) else {
        return State::UnreadableQcow2;
    };
    if is_on_in(&volume).unwrap_or(false) { State::On } else { State::Off }
}

struct PrivateTempDir(PathBuf);

impl PrivateTempDir {
    fn create() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("guesthouse-sb-{pid}-{n}"));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Some(Self(dir)),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Validates a private copy of a qcow2 settings file (standalone, unencrypted, not marked corrupt,
/// and virtual size within [`MOST_SETTINGS_BYTES`]) via [`crate::disk_image::header`], then
/// converts it to raw with a memory- and time-limited `qemu-img` without touching or locking the
/// original file.
fn convert_checked_qcow2(bytes: &[u8]) -> Option<Vec<u8>> {
    let temp = PrivateTempDir::create()?;
    let input = temp.0.join("vars.qcow2");
    let output = temp.0.join("vars.raw");
    let mut writer = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&input).ok()?;
    writer.write_all(bytes).ok()?;
    drop(writer);

    check_stands_alone(&input).ok()?;
    let copy = File::open(&input).ok()?;
    check_for_storage(&copy).ok()?;
    drop(copy);
    if virtual_size(&input)? > MOST_SETTINGS_BYTES {
        return None;
    }

    let mut command = limited_qemu_img(QCOW2_CONVERT_SECONDS);
    command.args(["convert", "-f", "qcow2", "-O", "raw"]).args([&input, &output]);
    said_by(command).ok()?;

    let mut raw = Vec::new();
    File::open(&output).ok()?.take(MOST_SETTINGS_BYTES + 1).read_to_end(&mut raw).ok()?;
    (raw.len() as u64 <= MOST_SETTINGS_BYTES).then_some(raw)
}

fn is_on_in(volume: &[u8]) -> Option<bool> {
    if volume.get(VOLUME_MARK_AT..)?.get(..VOLUME_MARK.len())? != VOLUME_MARK {
        return None;
    }
    let store = volume.get(usize::from(u16_at(volume, VOLUME_HEADER_LENGTH_AT)?)..)?;
    if !store.starts_with(&STORE_KIND) {
        return None;
    }
    let has_key = value_of(store, PLATFORM_KEY, &UEFI).is_some_and(|key| !key.is_empty());
    let turned_off = value_of(store, SWITCH, &SWITCH_VENDOR).is_some_and(|value| value == [0]);
    Some(has_key && !turned_off)
}

fn value_of<'a>(store: &'a [u8], name: &str, vendor: &[u8; 16]) -> Option<&'a [u8]> {
    let wanted: Vec<u8> = name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    let mut replaced = None;
    let mut rest = store.get(STORE_HEADER_BYTES..)?;
    while let Some(variable) = Variable::first_of(rest) {
        if variable.name == wanted && variable.vendor == vendor {
            match variable.state {
                WRITTEN => return Some(variable.data),
                BEING_REPLACED => replaced = Some(variable.data),
                _ => {}
            }
        }
        rest = rest.get(variable.bytes..).unwrap_or_default();
    }
    replaced
}

struct Variable<'a> {
    state: u8,
    vendor: &'a [u8],
    name: &'a [u8],
    data: &'a [u8],
    /// From its beginning to the next one's.
    bytes: usize,
}

impl<'a> Variable<'a> {
    fn first_of(rest: &'a [u8]) -> Option<Self> {
        if u16_at(rest, 0)? != VARIABLE_MARK {
            return None;
        }
        let (header, after) = rest.split_at_checked(VARIABLE_HEADER_BYTES)?;
        let (name, after) = after.split_at_checked(length_at(header, NAME_LENGTH_AT)?)?;
        let (data, _) = after.split_at_checked(length_at(header, DATA_LENGTH_AT)?)?;
        let bytes = (header.len() + name.len() + data.len()).next_multiple_of(VARIABLE_ALIGNMENT);
        Some(Self { state: header[STATE_AT], vendor: &header[VENDOR_AT..], name, data, bytes })
    }
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

/// All bits are set in one that was never written, whose variable then has nothing there.
fn length_at(bytes: &[u8], at: usize) -> Option<usize> {
    let length = u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?);
    if length == u32::MAX { Some(0) } else { usize::try_from(length).ok() }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::Scratch;

    const DELETED: u8 = 0x3c;
    const SPACE: usize = 0x1000;

    fn variable(name: &str, vendor: &[u8; 16], state: u8, data: &[u8]) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        let mut bytes = VARIABLE_MARK.to_le_bytes().to_vec();
        bytes.extend([state, 0]);
        bytes.resize(NAME_LENGTH_AT, 0);
        bytes.extend((name.len() as u32).to_le_bytes());
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(vendor);
        bytes.extend([&name, data].concat());
        bytes.resize(bytes.len().next_multiple_of(VARIABLE_ALIGNMENT), 0xff);
        bytes
    }

    fn settings_sized(variables: &[Vec<u8>], total: usize) -> Vec<u8> {
        let mut volume = vec![0; 72];
        volume[VOLUME_MARK_AT..][..VOLUME_MARK.len()].copy_from_slice(VOLUME_MARK);
        volume[VOLUME_HEADER_LENGTH_AT] = 72;
        volume.extend(STORE_KIND);
        volume.resize(72 + STORE_HEADER_BYTES, 0);
        volume.extend(variables.concat());
        assert!(volume.len() <= total);
        volume.resize(total, 0xff);
        volume
    }

    fn settings(variables: &[Vec<u8>]) -> Vec<u8> {
        settings_sized(variables, SPACE)
    }

    fn key(state: u8) -> Vec<u8> {
        variable(PLATFORM_KEY, &UEFI, state, b"certificate")
    }

    fn switch(state: u8, on: u8) -> Vec<u8> {
        variable(SWITCH, &SWITCH_VENDOR, state, &[on])
    }

    /// Firmware settings with a platform key, as after an owner enrolled their own.
    pub(crate) fn with_keys() -> Vec<u8> {
        settings(&[key(WRITTEN), switch(WRITTEN, 1)])
    }

    #[test]
    fn it_is_on_with_a_platform_key_unless_its_switch_is_off() {
        let other_vendor = variable(PLATFORM_KEY, &SWITCH_VENDOR, WRITTEN, b"certificate");
        let boot = variable("Boot0001", &UEFI, WRITTEN, &[7; 33]);
        for (what, variables, on) in [
            ("nothing", vec![], false),
            ("other variables", vec![boot.clone(), switch(WRITTEN, 1)], false),
            ("another's PK", vec![other_vendor], false),
            ("a key, before the first start with it", vec![boot.clone(), key(WRITTEN)], true),
            ("a key and the switch on", vec![key(WRITTEN), boot, switch(WRITTEN, 1)], true),
            ("a key and the switch off", vec![key(WRITTEN), switch(WRITTEN, 0)], false),
            ("a key that was taken out", vec![key(DELETED), switch(WRITTEN, 1)], false),
            ("a key whose replacement was cut short", vec![key(BEING_REPLACED), key(0x7f)], true),
            (
                "the switch turned off after it was on",
                vec![key(WRITTEN), switch(DELETED, 1), switch(WRITTEN, 0)],
                false,
            ),
            (
                "the switch turned on again",
                vec![switch(BEING_REPLACED, 0), switch(WRITTEN, 1), key(WRITTEN)],
                true,
            ),
        ] {
            assert_eq!(is_on_in(&settings(&variables)), Some(on), "{what}");
        }
    }

    #[test]
    fn whatever_a_guest_writes_there_is_read_within_the_file() {
        let whole = with_keys();
        for end in 0..200 {
            let _ = is_on_in(&whole[..end]);
        }
        // Each length there is, as large as can be, one less, and past the end.
        for at in [VOLUME_HEADER_LENGTH_AT, 100 + NAME_LENGTH_AT, 100 + DATA_LENGTH_AT] {
            for value in [u32::MAX, u32::MAX - 1, SPACE as u32, 0] {
                let mut changed = whole.clone();
                changed[at..at + 4].copy_from_slice(&value.to_le_bytes());
                assert_ne!(is_on_in(&changed), Some(true), "{at} {value:x}");
            }
        }
        assert_eq!(is_on_in(&vec![0xff; SPACE]), None);
        let scratch = Scratch::new();
        assert_eq!(check(&scratch.path("missing.fd")), State::Off);
        assert_eq!(check(&scratch.write("vars.fd", whole)), State::On);
    }

    fn qcow2_from(scratch: &Scratch, name: &str, holds: &[u8], extra_args: &[&str]) -> PathBuf {
        let raw = scratch.write(&format!("{name}.raw"), holds);
        let to = scratch.path(name);
        let mut command = std::process::Command::new("qemu-img");
        command.args(["convert", "-f", "raw", "-O", "qcow2"]).args(extra_args).args([&raw, &to]);
        assert!(command.status().unwrap().success());
        to
    }

    fn qcow2_created(scratch: &Scratch, name: &str, size: &str, options: &[&str]) -> PathBuf {
        let to = scratch.path(name);
        let mut command = std::process::Command::new("qemu-img");
        command.args(["create", "-q", "-f", "qcow2"]).args(options).arg(&to).arg(size);
        assert!(command.status().unwrap().success());
        to
    }

    #[test]
    fn qcow2_settings_with_or_without_keys_are_checked_safely() {
        let scratch = Scratch::new();
        let keys = with_keys();
        let no_keys = settings(&[variable("Boot0001", &UEFI, WRITTEN, &[7; 33])]);

        for (label, extra) in [
            ("v3", &[][..]),
            ("v2", &["-o", "compat=0.10"][..]),
            ("compressed", &["-c"][..]),
            ("extended-l2", &["-o", "extended_l2=on"][..]),
        ] {
            let on = qcow2_from(&scratch, &format!("{label}-on.qcow2"), &keys, extra);
            let off = qcow2_from(&scratch, &format!("{label}-off.qcow2"), &no_keys, extra);
            assert_eq!(check(&on), State::On, "{label} on");
            assert_eq!(check(&off), State::Off, "{label} off");
        }

        // Place the platform key past 40 KiB so it sits well beyond cluster 0 for 4 KiB clusters
        // and past the first 32 KiB L1 entry for 512-byte clusters (64 L2 entries * 512 B = 32 KiB).
        let mut vars: Vec<Vec<u8>> =
            (0..40).map(|i| variable(&format!("Pad{i:04}"), &UEFI, WRITTEN, &[0x5a; 1024])).collect();
        let pk_offset = 72 + STORE_HEADER_BYTES + vars.iter().map(Vec::len).sum::<usize>();
        assert!(pk_offset > 40 * 1024, "PK must sit past cluster 0 and first 512-byte L1 entry");
        vars.push(key(WRITTEN));
        vars.push(switch(WRITTEN, 1));
        let cross_l1 = settings_sized(&vars, 128 << 10);
        assert_eq!(is_on_in(&cross_l1), Some(true));

        let small_clusters = qcow2_from(&scratch, "c512.qcow2", &cross_l1, &["-o", "cluster_size=512"]);
        let mid_clusters = qcow2_from(&scratch, "c4096.qcow2", &cross_l1, &["-o", "cluster_size=4096"]);
        assert_eq!(check(&small_clusters), State::On);
        assert_eq!(check(&mid_clusters), State::On);

        // Unallocated (all-zero) standalone qcow2 is safely recognized as off.
        let empty = qcow2_created(&scratch, "empty.qcow2", "4M", &[]);
        assert_eq!(check(&empty), State::Off);
    }

    #[test]
    fn qcow2_settings_that_name_other_files_are_oversized_or_corrupt_fail_closed() {
        const VERSION_AT: usize = 4;
        const CRYPT_METHOD_AT: usize = 32;
        const L1_SIZE_AT: usize = 36;
        const L1_OFFSET_AT: usize = 40;
        const INCOMPAT_AT: usize = 72;
        const INCOMPAT_CORRUPT: u64 = 1 << 1;

        let scratch = Scratch::new();
        let secret = scratch.write("secret.raw", with_keys()).display().to_string();
        let data = format!("data_file={}", scratch.path("ext-data.raw").display());

        let backed = qcow2_created(&scratch, "backed.qcow2", "4M", &["-F", "raw", "-b", &secret]);
        let external = qcow2_created(&scratch, "external.qcow2", "4M", &["-o", &data]);
        let huge = qcow2_created(&scratch, "huge.qcow2", "64M", &[]);
        let truncated = scratch.write("truncated.qcow2", QCOW2_MAGIC);

        let base_bytes = fs::read(qcow2_from(&scratch, "base.qcow2", &with_keys(), &[])).unwrap();

        // A truncated L1 table (l1_size = 0 for a 4 KiB image with PK) must fail closed as
        // UnreadableQcow2, never silently read as all-zero / State::Off.
        let mut short_l1 = base_bytes.clone();
        short_l1[L1_SIZE_AT..L1_SIZE_AT + 4].copy_from_slice(&0u32.to_be_bytes());
        let short_l1_path = scratch.write("short-l1.qcow2", &short_l1);

        let mut bad_l1_off = base_bytes.clone();
        bad_l1_off[L1_OFFSET_AT..L1_OFFSET_AT + 8].copy_from_slice(&1u64.to_be_bytes());
        let bad_l1_off_path = scratch.write("corrupt-l1-off.qcow2", &bad_l1_off);

        let mut corrupt_flag = base_bytes.clone();
        corrupt_flag[INCOMPAT_AT..INCOMPAT_AT + 8].copy_from_slice(&INCOMPAT_CORRUPT.to_be_bytes());
        let corrupt_flag_path = scratch.write("incompat-corrupt.qcow2", &corrupt_flag);

        let mut encrypted = base_bytes.clone();
        encrypted[CRYPT_METHOD_AT..CRYPT_METHOD_AT + 4].copy_from_slice(&1u32.to_be_bytes());
        let encrypted_path = scratch.write("encrypted.qcow2", &encrypted);

        let mut bad_version = base_bytes;
        bad_version[VERSION_AT..VERSION_AT + 4].copy_from_slice(&1u32.to_be_bytes());
        let bad_version_path = scratch.write("bad-version.qcow2", &bad_version);

        for bad in [
            &backed,
            &external,
            &huge,
            &truncated,
            &short_l1_path,
            &bad_l1_off_path,
            &corrupt_flag_path,
            &encrypted_path,
            &bad_version_path,
        ] {
            assert_eq!(check(bad), State::UnreadableQcow2, "{}", bad.display());
        }
    }
}
