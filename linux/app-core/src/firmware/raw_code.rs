// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Firmware code a distribution has only as a qcow2, as the raw file the native backend takes: made at each start,
//! as an update can have brought another build, and gone once the VM has it open.

use super::MOST_SETTINGS_BYTES;
use crate::context::make_private_folder;
use crate::disk_image::convert::convert;
use crate::disk_image::format::DiskFormat;
use crate::disk_image::header::{check_stands_alone, virtual_size};
use crate::disk_image::whole::put_in_place;
use crate::failure::{Failure, Result};
use crate::own_files::{FileId, KnownFile};
use crate::paths::notes_beside;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

/// In the slot's notes, which no jail is given.
const RAW_CODE: &str = "uefi-code.fd";
/// One that is being written, by the process whose number comes next, and how its name ends.
const UNFINISHED: &str = "uefi-code.";
const UNFINISHED_END: &str = ".part";
/// What the native backend takes for its firmware at most, code and settings together.
const MOST_CODE_BYTES: u64 = MOST_SETTINGS_BYTES;
const PRIVATE: u32 = 0o600;

/// Refuses a qcow2 that names another file, whose content would go to the guest, or is larger than firmware can be.
pub(crate) fn check(code: &Path) -> Result<()> {
    if check_stands_alone(code).is_err() {
        return Err(Failure::new("it isn't a qcow2 that can be read by itself"));
    }
    let bytes = fs::metadata(code)?.len().max(virtual_size(code).unwrap_or(0));
    if bytes > MOST_CODE_BYTES {
        return Err(Failure::new("it is far larger than firmware can be"));
    }
    Ok(())
}

/// Writes `code`, a qcow2, as the raw file of the slot with this run folder. It takes its name only when it is
/// whole: a start that fails leaves the one before it, and one at the same time finds a whole one there.
pub(crate) fn make(code: &Path, run_folder: &Path) -> Result<MadeCode> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    check(code)?;
    let folder = notes_beside(run_folder);
    make_private_folder(&folder)?;
    remove_abandoned(&folder);
    let number = COUNT.fetch_add(1, Ordering::Relaxed);
    let part = folder.join(format!("{UNFINISHED}{}.{number}{UNFINISHED_END}", std::process::id()));
    // A process that had this one's number can have left it.
    let _ = fs::remove_file(&part);
    let raw = folder.join(RAW_CODE);
    let made = convert(code, DiskFormat::Qcow2, &part).and_then(|()| {
        fs::set_permissions(&part, Permissions::from_mode(PRIVATE))?;
        let made = MadeCode(KnownFile { path: raw.clone(), id: FileId::of(&part)? });
        put_in_place(&part, &raw)?;
        Ok(made)
    });
    if made.is_err() {
        let _ = fs::remove_file(&part);
    }
    made
}

/// Takes away what a start left that was ended while it wrote.
fn remove_abandoned(folder: &Path) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let writer = name.to_str().and_then(|name| {
            name.strip_prefix(UNFINISHED)?
                .strip_suffix(UNFINISHED_END)?
                .split('.')
                .next()?
                .parse::<u32>()
                .ok()
        });
        if writer.is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The raw code made for one start, which goes with it: by then the VM has it open, or there is none. One that
/// another start has put in its place since is that one's.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MadeCode(KnownFile);

impl MadeCode {
    pub(crate) fn path(&self) -> &Path {
        &self.0.path
    }
}

impl Drop for MadeCode {
    fn drop(&mut self) {
        self.0.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use std::os::unix::fs::FileExt;
    use std::path::PathBuf;
    use std::process::Command;

    const FIRMWARE_BYTES: usize = 4 << 20;

    fn made(scratch: &Scratch, name: &str, size: &str, options: &[&str]) -> PathBuf {
        let path = scratch.path(name);
        let mut create = Command::new("qemu-img");
        create.args(["create", "-q", "-f", "qcow2"]).args(options).arg(&path).arg(size);
        assert!(create.status().unwrap().success());
        path
    }

    fn firmware(scratch: &Scratch, name: &str, byte: u8) -> PathBuf {
        let (raw, to) = (scratch.write("as-raw", vec![byte; FIRMWARE_BYTES]), scratch.path(name));
        convert(&raw, DiskFormat::Raw, &to).unwrap();
        to
    }

    fn in_notes(run: &Path) -> Vec<String> {
        let entries = fs::read_dir(notes_beside(run)).into_iter().flatten().flatten();
        entries.map(|entry| entry.file_name().into_string().unwrap()).collect()
    }

    #[test]
    fn a_qcow2_that_leads_elsewhere_or_is_no_firmware_never_reaches_a_guest() {
        let scratch = Scratch::new();
        let run = scratch.path("run");
        let secret = scratch.write("secret", vec![7; 65536]).display().to_string();
        let data = format!("data_file={}", scratch.path("data").display());
        let cases = [
            made(&scratch, "backed.qcow2", "4M", &["-F", "raw", "-b", &secret]),
            made(&scratch, "external.qcow2", "4M", &["-o", &data]),
            made(&scratch, "huge.qcow2", "64M", &[]),
            scratch.write("none.qcow2", "nothing"),
        ];
        for code in cases {
            assert!(check(&code).is_err(), "{}", code.display());
            assert!(make(&code, &run).is_err(), "{}", code.display());
            assert_eq!(in_notes(&run), [""; 0]);
        }
    }

    #[test]
    fn a_start_that_fails_leaves_the_whole_one_and_nothing_else() {
        let scratch = Scratch::new();
        let run = scratch.path("run");
        let raw = make(&firmware(&scratch, "code.qcow2", 1), &run).unwrap();
        // Its header puts a table where none can be, which only shows once it is to be read.
        const TABLE_AT: u64 = 40;
        let broken = firmware(&scratch, "broken.qcow2", 2);
        let file = fs::File::options().write(true).open(&broken).unwrap();
        file.write_all_at(&1u64.to_be_bytes(), TABLE_AT).unwrap();
        check(&broken).unwrap();
        assert!(make(&broken, &run).is_err());
        assert_eq!(fs::read(raw.path()).unwrap(), vec![1; FIRMWARE_BYTES]);
        assert_eq!(fs::metadata(raw.path()).unwrap().permissions().mode() & 0o777, PRIVATE);
        // Left by a process that has gone, and by one that still writes it.
        let left = |pid: u32| notes_beside(&run).join(format!("{UNFINISHED}{pid}.0{UNFINISHED_END}"));
        fs::write(left(u32::MAX), "half").unwrap();
        fs::write(left(1), "half").unwrap();
        let _next = make(&firmware(&scratch, "next.qcow2", 3), &run).unwrap();
        assert!(!left(u32::MAX).exists() && left(1).exists());
        assert_eq!(in_notes(&run).len(), 2);
    }

    #[test]
    fn starts_at_the_same_time_each_find_whole_code() {
        let scratch = Scratch::new();
        let run = scratch.path("run");
        let code = firmware(&scratch, "code.qcow2", 5);
        let start = || {
            for _ in 0..4 {
                let made = make(&code, &run).unwrap();
                // Another's start can have ended since, and its code with it, but what is there is whole.
                if let Ok(found) = fs::read(made.path()) {
                    assert_eq!(found, vec![5; FIRMWARE_BYTES]);
                }
            }
        };
        std::thread::scope(|threads| [(); 3].map(|()| threads.spawn(start)).map(|one| one.join().unwrap()));
        assert_eq!(in_notes(&run), [""; 0]);
    }

    #[test]
    fn a_start_takes_its_own_code_away_and_no_other_starts() {
        let scratch = Scratch::new();
        let run = scratch.path("run");
        let code = firmware(&scratch, "code.qcow2", 1);
        let first = make(&code, &run).unwrap();
        let second = make(&code, &run).unwrap();
        drop(first);
        assert_eq!(in_notes(&run), [RAW_CODE]);
        drop(second);
        assert_eq!(in_notes(&run), [""; 0]);
    }
}
