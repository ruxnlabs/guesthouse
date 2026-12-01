//! Intel's Windows driver, for Windows machines on an Intel card: checking Intel's installer, and
//! taking the user-mode drivers out of it.
//!
//! The installer is a program with Intel's whole package attached as a RAR5 archive, which this
//! module reads directly without needing a RAR plugin in `7z` (falling back to `7z` only for other
//! archive formats, such as test fixtures). In the archive, two INFs in the `Graphics` folder serve
//! every Intel card between them, one for integrated cards and one for cards with memory of their
//! own, and the driver's files sit beside them in that folder.
//! The files a card gets are the ones that INF copies for it (see `intel_inf`), so the guest gets
//! them and not the firmware or the media software. Of the kernel driver's files it gets only the
//! one the daemon names as the adapter's image path, which Windows wants to find in the folder.

use super::driver::Extraction;
use super::guest_files::{GuestFile, file_list};
use super::inf::inf_driver_version;
use super::intel::{SYSTEM_LIST, card_kinds, folder_problem, write_intel_setup};
use super::intel_inf::{decode, guest_files, lists_device, system_files};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::vm_args::on_path;
use rar_rs::{ArchiveReader, ExtractOptions, RarError};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The release of Intel's Windows driver the Intel daemon takes, which refuses any other. Intel's
/// package for it is `gfx_win_101.9175.exe`.
pub const INTEL_WINDOWS_DRIVER: &str = "32.0.101.9175";
/// The folder of the package that holds the driver, and the INFs that name its files: the one for
/// integrated cards, then the one for cards with memory of their own.
const DRIVER_ENTRY: &str = "Graphics";
const INF_FILES: [&str; 2] = ["iigd_dch.inf", "iigd_dch_d.inf"];
const PATH_LINE: &str = "Path = ";
const READ_SECONDS: &str = "120";
const SFX_SCAN_BYTES: usize = 8 * 1024 * 1024;
const RAR5_MAGIC: &[u8] = b"Rar!\x1a\x07\x01\x00";
const RAR4_MAGIC: &[u8] = b"Rar!\x1a\x07\x00";
/// What `timeout` exits with.
const TIMED_OUT: i32 = 124;
/// What 7z says about an archive it has no code for.
const NO_METHOD: &str = "Unsupported Method";
const NO_RAR: &str = "This copy of 7z can't unpack Intel's installer, which keeps its files in a RAR archive. \
                      7z from 7-zip.org can, and many distributions' builds leave that part out. Install it as \
                      `7z`, or put it first on your PATH, and try again.";

/// What is known of an installer before it is unpacked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntelPackage {
    pub version: String,
    /// The driver's files this card needs, by their paths in the archive. That is its own folder's
    /// files, and the files the INF renames into Windows' system folders.
    pub entries: Vec<String>,
    /// What goes to System32 and SysWOW64, from which of the entries and under what name.
    pub system_files: Vec<GuestFile>,
}

fn inf_entry(inf_file: &str) -> String {
    format!("{DRIVER_ENTRY}/{inf_file}")
}

/// The package's INF for the card `device`: the one that lists it, or the first there is, whose
/// problem is then the package's.
fn inf_for_device(path: &str, paths: &[&str], device: u32) -> Result<String> {
    let mut first = None;
    for inf_path in INF_FILES.map(inf_entry) {
        if !paths.contains(&inf_path.as_str()) {
            continue;
        }
        let inf = decode(&seven_zip(&["e", "-so", path, &inf_path])?);
        if lists_device(&inf, device) {
            return Ok(inf);
        }
        first.get_or_insert(inf);
    }
    first.ok_or_else(|| {
        let message =
            if has_rar_signature(path) { NO_RAR } else { "This file is not Intel's driver installer." };
        Failure::new(message)
    })
}

/// Opens `path` as a RAR archive when it carries one; returns `None` for non-RAR formats (so the
/// caller falls back to `7z`) or unsupported variants so the existing fallback error path still runs.
fn open_rar(path: &str) -> Result<Option<ArchiveReader>> {
    match ArchiveReader::open(path) {
        Ok(reader) => Ok(Some(reader)),
        Err(RarError::Format(_) | RarError::Unsupported(_)) => Ok(None),
        Err(RarError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Failure(format!("Could not read Intel's installer: {err}"))),
    }
}

/// Whether `path` starts with (or carries inside an SFX stub) a RAR4 or RAR5 archive signature.
fn has_rar_signature(path: &str) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut prefix = Vec::new();
    if file.take(SFX_SCAN_BYTES as u64).read_to_end(&mut prefix).is_err() {
        return false;
    }
    contains_bytes(&prefix, RAR5_MAGIC) || contains_bytes(&prefix, RAR4_MAGIC)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

fn build_package(inf: &str, paths: &[&str], device: u32) -> Result<IntelPackage> {
    if let Some(problem) = package_problem(inf, device) {
        return Err(Failure(problem));
    }
    let system = system_files(inf, device);
    let mut names = guest_files(inf, device);
    names.extend(kernel_driver(&names).map(str::to_owned));
    names.extend(system.iter().map(|file| file.source.clone()));
    let mut seen = BTreeSet::new();
    names.retain(|name| seen.insert(name.to_lowercase()));
    let entries: Vec<String> = names.iter().map(|name| format!("{DRIVER_ENTRY}/{name}")).collect();
    if let Some(absent) = entries.iter().find(|entry| !paths.contains(&entry.as_str())) {
        return Err(Failure(format!("Intel's package lacks {absent}, which its INF lists for this card.")));
    }
    Ok(IntelPackage { version: inf_driver_version(inf)?, entries, system_files: system })
}

fn read_rar_installer(reader: &mut ArchiveReader, device: u32) -> Result<IntelPackage> {
    let file_entries: Vec<(rar_rs::EntryId, String)> = reader
        .entries()
        .filter(|entry| !entry.metadata().is_dir())
        .map(|entry| (entry.id(), entry.metadata().name().to_owned()))
        .collect();
    let mut first = None;
    let mut chosen = None;
    for inf_path in INF_FILES.map(inf_entry) {
        let Some(&(id, _)) = file_entries.iter().find(|(_, name)| name == &inf_path) else {
            continue;
        };
        let bytes = reader
            .read_entry(id)
            .map_err(|err| Failure(format!("Could not read Intel's installer: {err}")))?;
        let inf = decode(&bytes);
        if lists_device(&inf, device) {
            chosen = Some(inf);
            break;
        }
        first.get_or_insert(inf);
    }
    let inf = chosen.or(first).ok_or_else(|| Failure::new("This file is not Intel's driver installer."))?;
    let paths: Vec<&str> = file_entries.iter().map(|(_, name)| name.as_str()).collect();
    build_package(&inf, &paths, device)
}

#[allow(clippy::too_many_arguments)]
fn unpack_rar_entries(
    reader: &mut ArchiveReader,
    extraction: &Extraction,
    context: &Context,
    entries: &[&str],
    target: &Path,
    check: &dyn Fn(&Path) -> Option<String>,
    progress: &(impl Fn(u32) + ?Sized),
) -> Result<()> {
    if extraction.cancelled() {
        return Err(Failure::new("Stopped."));
    }
    reader.set_cancel_flag(Some(extraction.cancel_flag()));
    let wanted: HashSet<&str> = entries.iter().copied().collect();
    let mut matched = HashSet::with_capacity(wanted.len());
    let mut selected = Vec::new();
    let mut cum = 0u64;
    // Iterate in archive order so rar-rs advances any solid decoder in one single pass.
    for entry in reader.entries() {
        let meta = entry.metadata();
        if meta.is_dir() {
            continue;
        }
        cum = cum.saturating_add(meta.size());
        if wanted.contains(meta.name()) {
            matched.insert(meta.name().to_owned());
            selected.push((entry.id(), cum));
        }
    }
    if let Some(missing) = entries.iter().find(|&&wanted_entry| !matched.contains(wanted_entry)) {
        return Err(Failure(format!("Intel's package lacks {missing}, which its INF lists for this card.")));
    }
    let total_bytes = selected.last().map_or(0, |&(_, done)| done);
    let new = crate::settings::with_suffix(target, ".new");
    let _ = fs::remove_dir_all(&new);
    fs::create_dir_all(&new)?;
    let options = ExtractOptions { safe_paths: true, skip_links: true, ..ExtractOptions::default() };
    for (id, done) in selected {
        if extraction.cancelled() {
            let _ = fs::remove_dir_all(&new);
            return Err(Failure::new("Stopped."));
        }
        match reader.extract_entry_with_options(id, &new, options.clone()) {
            Ok(_) => {
                let percent =
                    done.saturating_mul(100).checked_div(total_bytes).map_or(100, |p| p.min(100) as u32);
                progress(percent);
            }
            Err(RarError::Cancelled) => {
                let _ = fs::remove_dir_all(&new);
                return Err(Failure::new("Stopped."));
            }
            Err(err) => {
                let _ = write_log(context, &format!("setup: rar extract failed: {err}"));
                let _ = fs::remove_dir_all(&new);
                return Err(Failure(format!("Could not unpack Intel's installer: {err}")));
            }
        }
    }
    if extraction.cancelled() {
        let _ = fs::remove_dir_all(&new);
        return Err(Failure::new("Stopped."));
    }
    if let Some(problem) = check(&new) {
        let _ = write_log(context, &format!("setup: {problem}"));
        let _ = fs::remove_dir_all(&new);
        return Err(Failure(problem));
    }
    let _ = fs::remove_dir_all(target);
    fs::rename(&new, target)?;
    Ok(())
}

/// Says why a package with this INF won't do for the card `device`, if it won't.
pub fn package_problem(inf: &str, device: u32) -> Option<String> {
    let version = match inf_driver_version(inf) {
        Ok(version) => version,
        Err(failure) => return Some(failure.0),
    };
    if version != INTEL_WINDOWS_DRIVER {
        return Some(format!(
            "This is Intel's driver {version}. Guesthouse was built for {INTEL_WINDOWS_DRIVER}, so get that \
             release from Intel."
        ));
    }
    (!lists_device(inf, device))
        .then(|| format!("This package of Intel's driver doesn't list this card, device {device:04X}."))
}

fn seven_zip(args: &[&str]) -> Result<Vec<u8>> {
    if !on_path("7z") {
        return Err(Failure::new("Reading the installer needs 7z, which is not installed."));
    }
    let result = Command::new("timeout").arg(READ_SECONDS).arg("7z").args(args).output()?;
    if result.status.code() == Some(TIMED_OUT) {
        return Err(Failure::new("The installer took too long to read."));
    }
    if !result.status.success() {
        let said = String::from_utf8_lossy(&[&result.stdout[..], &result.stderr[..]].concat()).into_owned();
        let reason =
            if said.contains(NO_METHOD) { NO_RAR } else { "This file is not Intel's driver installer." };
        return Err(Failure::new(reason));
    }
    Ok(result.stdout)
}

/// The paths in a `7z l -slt` listing.
fn listed_paths(listing: &str) -> Vec<&str> {
    listing.lines().filter_map(|line| line.strip_prefix(PATH_LINE)).collect()
}

/// The kernel driver the daemon names for the kind of card whose OpenGL driver is among `names`.
fn kernel_driver(names: &[String]) -> Option<&'static str> {
    let has = |wanted: &str| names.iter().any(|name| name.eq_ignore_ascii_case(wanted));
    card_kinds().into_iter().find(|kind| has(kind.opengl)).map(|kind| kind.kernel)
}

/// Reads Intel's installer at `path`, and says whether it will do for the card `device`.
pub fn read_intel_installer(path: &str, device: u32) -> Result<IntelPackage> {
    if let Some(mut reader) = open_rar(path)? {
        return read_rar_installer(&mut reader, device);
    }
    let listing = String::from_utf8_lossy(&seven_zip(&["l", "-ba", "-slt", path])?).into_owned();
    let paths = listed_paths(&listing);
    let inf = inf_for_device(path, &paths, device)?;
    build_package(&inf, &paths, device)
}

/// Takes the card's user-mode drivers out of Intel's installer and writes down where they are.
/// `progress` gets the percentage done.
pub fn unpack_intel(
    extraction: &Extraction,
    context: &Context,
    package: &IntelPackage,
    progress: &(impl Fn(u32) + ?Sized),
) -> Result<PathBuf> {
    if extraction.cancelled() {
        return Err(Failure::new("Stopped."));
    }
    let target = context.paths.setup_folder().join(format!("intel-driver-{}", package.version));
    let check = |unpacked: &std::path::Path| folder_problem(&unpacked.join(DRIVER_ENTRY));
    let entries: Vec<&str> = package.entries.iter().map(String::as_str).collect();
    if let Some(mut reader) = open_rar(extraction.installer())? {
        unpack_rar_entries(&mut reader, extraction, context, &entries, &target, &check, progress)?;
    } else {
        extraction
            .unpack_entries(context, &entries, &target, &check, progress)
            .map_err(|failure| if failure.0.contains(NO_METHOD) { Failure::new(NO_RAR) } else { failure })?;
    }
    let folder = target.join(DRIVER_ENTRY);
    // The guest's scripts place these from the driver's copy in its store, so the list travels with it.
    fs::write(folder.join(SYSTEM_LIST), file_list(&package.system_files))?;
    write_intel_setup(context, &folder, &package.version)?;
    Ok(folder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::intel::{intel_driver_folder, missing_files};
    use crate::setup::intel_inf::stand_in::{DEVICE, GUEST_FILES, SYSTEM_FILES, fake_inf};
    use crate::testing::{Scratch, scratch_context};
    use guesthouse_backend_intel::protocol::guest_driver::XE2_LPG_DRIVERS;
    use std::fs;
    use std::process::Stdio;

    fn stage_installer_files(scratch: &Scratch, infs: &[(&str, &str)]) -> Vec<String> {
        let mut rel_paths = Vec::new();
        for (file, inf) in infs {
            let mut text = vec![0xFF, 0xFE];
            text.extend(inf.encode_utf16().flat_map(u16::to_le_bytes));
            let rel = format!("{DRIVER_ENTRY}/{file}");
            scratch.write(&format!("source/{rel}"), text);
            rel_paths.push(rel);
        }
        let extras =
            ["igdkmdn64.sys", "not-ours.dll", "mfxplugin64_hw.dll", "ControlLib.dll", "vulkaninfo-64.exe"];
        let sources = SYSTEM_FILES.iter().map(|file| &file.1);
        for name in GUEST_FILES.iter().chain(sources).chain(&extras) {
            let rel = format!("{DRIVER_ENTRY}/{name}");
            scratch.write(&format!("source/{rel}"), format!("content of {name}"));
            rel_paths.push(rel);
        }
        let manifest = |library| crate::setup::intel::stand_in::manifest(library);
        for (json, library) in [("igvk64.json", "igvk64.dll"), ("igvk32.json", "igvk32.dll")] {
            let rel = format!("{DRIVER_ENTRY}/{json}");
            scratch.write(&format!("source/{rel}"), manifest(library));
            rel_paths.push(rel);
        }
        scratch.write("source/Graphics/ifwi/firmware.bin", "firmware");
        rel_paths.push("Graphics/ifwi/firmware.bin".to_owned());
        scratch.write("source/readme.txt", "x");
        rel_paths.push("readme.txt".to_owned());
        rel_paths
    }

    /// An archive laid out like Intel's package, which 7z can read: the INF in UTF-16 and a file for
    /// each name in it, with the kernel driver and firmware that a guest doesn't get.
    fn make_installer(scratch: &Scratch, inf: &str) -> String {
        make_installer_of(scratch, &[(INF_FILES[0], inf)])
    }

    fn make_installer_of(scratch: &Scratch, infs: &[(&str, &str)]) -> String {
        stage_installer_files(scratch, infs);
        let path = scratch.path("intel.exe");
        let done = Command::new("7z")
            .args(["a", "-t7z"])
            .arg(&path)
            .arg(".")
            .current_dir(scratch.path("source"))
            .stdout(Stdio::null())
            .status();
        assert!(done.unwrap().success());
        path.display().to_string()
    }

    /// A solid RAR5 archive after a fake PE stub, like Intel's real `gfx_win_101.9175.exe`.
    fn make_rar_sfx_installer(scratch: &Scratch, infs: &[(&str, &str)]) -> String {
        use rar_rs::{ArchiveWriter, CompressionLevel, EntryWriteOptions, SolidMode, WriterOptions};
        let rel_paths = stage_installer_files(scratch, infs);
        let rar_path = scratch.path("payload.rar");
        let options = WriterOptions::new().solid_mode(SolidMode::Continuous);
        let mut writer = ArchiveWriter::create_with(&rar_path, options).unwrap();
        let entry_options = EntryWriteOptions::new().compression_level(CompressionLevel::NORMAL);
        for rel in rel_paths {
            writer.add_path_as(scratch.path(&format!("source/{rel}")), &rel, entry_options).unwrap();
        }
        writer.finish().unwrap();
        let mut sfx = vec![0u8; 64 * 1024];
        sfx[..2].copy_from_slice(b"MZ");
        sfx.extend(fs::read(&rar_path).unwrap());
        let sfx_path = scratch.path("intel-rar-sfx.exe");
        fs::write(&sfx_path, sfx).unwrap();
        sfx_path.display().to_string()
    }

    fn inf_for(version: &str) -> String {
        fake_inf().replace(INTEL_WINDOWS_DRIVER, version)
    }

    #[test]
    fn a_card_is_looked_for_in_both_of_the_packages_infs() {
        let scratch = Scratch::new();
        let other_cards = fake_inf().replace("DEV_64A0", "DEV_7D55");
        let installer =
            make_installer_of(&scratch, &[(INF_FILES[0], &other_cards), (INF_FILES[1], &fake_inf())]);
        let package = read_intel_installer(&installer, DEVICE).unwrap();
        assert_eq!(package.entries.len(), GUEST_FILES.len() + SYSTEM_FILES.len() + 1);
        let nowhere = read_intel_installer(&installer, 0x1234).unwrap_err();
        assert!(nowhere.0.contains("device 1234"), "{}", nowhere.0);
    }

    #[test]
    fn a_package_is_judged_by_its_version_and_by_listing_the_card() {
        assert_eq!(package_problem(&fake_inf(), DEVICE), None);
        let other_card = package_problem(&fake_inf(), 0x1234).unwrap();
        assert!(other_card.contains("device 1234"), "{other_card}");
        let older = package_problem(&inf_for("32.0.101.8135"), DEVICE).unwrap();
        assert!(older.contains("32.0.101.8135") && older.contains(INTEL_WINDOWS_DRIVER), "{older}");
        assert!(package_problem("[Version]\n", DEVICE).unwrap().contains("no version"));
    }

    #[test]
    fn the_cards_user_mode_drivers_are_unpacked_and_written_down() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let installer = make_installer(&scratch, &fake_inf());
        let package = read_intel_installer(&installer, DEVICE).unwrap();
        assert_eq!(package.version, INTEL_WINDOWS_DRIVER);
        assert_eq!(package.entries.len(), GUEST_FILES.len() + SYSTEM_FILES.len() + 1);
        assert_eq!(package.system_files.len(), SYSTEM_FILES.len());
        let folder = unpack_intel(&Extraction::new(&installer), &context, &package, &|_| {}).unwrap();
        assert_eq!(intel_driver_folder(&context), Some(folder.clone()));
        assert_eq!(missing_files(&folder), Vec::<String>::new());
        let mut names: Vec<String> = fs::read_dir(&folder)
            .unwrap()
            .flatten()
            .map(|file| file.file_name().display().to_string())
            .collect();
        names.sort();
        let mut wanted: Vec<String> = GUEST_FILES.iter().map(|name| (*name).to_owned()).collect();
        wanted.extend(SYSTEM_FILES.iter().map(|file| file.1.to_owned()));
        wanted.push(SYSTEM_LIST.to_owned());
        wanted.push(XE2_LPG_DRIVERS.kernel.to_owned());
        wanted.sort();
        assert_eq!(
            names, wanted,
            "nothing but the files the INF copies for the card, the kernel driver the daemon names, and the \
             list of the system ones"
        );
        let list = fs::read_to_string(folder.join(SYSTEM_LIST)).unwrap();
        assert_eq!(list.lines().count(), SYSTEM_FILES.len());
        assert!(
            list.contains(
                "System32	vulkan-1-64.dll	vulkan-1.dll
"
            ),
            "{list}"
        );
        assert!(
            list.contains(
                "SysWOW64	msvcp140_32.dll	msvcp140.dll
"
            ),
            "{list}"
        );
        assert!(!folder.join("ifwi").exists(), "no firmware");
    }

    #[test]
    fn an_installer_for_another_release_or_card_is_refused_before_unpacking() {
        let scratch = Scratch::new();
        let installer = make_installer(&scratch, &inf_for("32.0.101.8135"));
        let refused = read_intel_installer(&installer, DEVICE).unwrap_err();
        assert!(refused.0.contains("32.0.101.8135"), "{}", refused.0);
        let scratch = Scratch::new();
        let installer = make_installer(&scratch, &fake_inf());
        let refused = read_intel_installer(&installer, 0x1234).unwrap_err();
        assert!(refused.0.contains("doesn't list this card"), "{}", refused.0);
    }

    #[test]
    fn a_file_that_is_not_intels_installer_is_said_to_be_none() {
        let scratch = Scratch::new();
        let not_it = scratch.write("other.txt", "hello");
        let refused = read_intel_installer(&not_it.display().to_string(), DEVICE).unwrap_err();
        assert!(refused.0.contains("not Intel's driver installer"), "{}", refused.0);
    }

    #[test]
    fn a_file_the_inf_lists_but_the_package_lacks_is_said() {
        let scratch = Scratch::new();
        let installer = make_installer(&scratch, &fake_inf().replace("igdrcl64.dll", "igdrcl-missing.dll"));
        let refused = read_intel_installer(&installer, DEVICE).unwrap_err();
        assert!(refused.0.contains("Graphics/igdrcl-missing.dll"), "{}", refused.0);
    }

    #[test]
    fn a_solid_rar5_sfx_installer_is_read_and_unpacked_with_monotonic_progress() {
        use std::sync::Mutex;
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let other_cards = fake_inf().replace("DEV_64A0", "DEV_7D55");
        let installer =
            make_rar_sfx_installer(&scratch, &[(INF_FILES[0], &other_cards), (INF_FILES[1], &fake_inf())]);
        assert!(has_rar_signature(&installer));
        let package = read_intel_installer(&installer, DEVICE).unwrap();
        assert_eq!(package.version, INTEL_WINDOWS_DRIVER);
        assert_eq!(package.entries.len(), GUEST_FILES.len() + SYSTEM_FILES.len() + 1);
        let seen_progress = Mutex::new(Vec::new());
        let folder = unpack_intel(&Extraction::new(&installer), &context, &package, &|pct| {
            seen_progress.lock().unwrap().push(pct);
        })
        .unwrap();
        assert_eq!(intel_driver_folder(&context), Some(folder.clone()));
        assert_eq!(missing_files(&folder), Vec::<String>::new());
        assert!(!folder.join("ifwi").exists(), "no firmware");
        assert!(!folder.join("not-ours.dll").exists(), "no extra dlls");
        let percents = seen_progress.into_inner().unwrap();
        assert!(!percents.is_empty());
        assert!(percents.windows(2).all(|w| w[0] <= w[1]), "{percents:?}");
        assert_eq!(percents.last().copied(), Some(100));
    }

    #[test]
    fn stopping_rar_unpack_leaves_existing_folder_alone() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let installer = make_rar_sfx_installer(&scratch, &[(INF_FILES[0], &fake_inf())]);
        let package = read_intel_installer(&installer, DEVICE).unwrap();
        let first = unpack_intel(&Extraction::new(&installer), &context, &package, &|_| {}).unwrap();
        let marker = first.join("igvk64.dll");
        let before = fs::read(&marker).unwrap();
        let extraction = Extraction::new(&installer);
        extraction.cancel();
        let refused = unpack_intel(&extraction, &context, &package, &|_| {}).unwrap_err();
        assert_eq!(refused.0, "Stopped.");
        assert_eq!(fs::read(&marker).unwrap(), before);
    }

    #[test]
    fn rar_signature_check_distinguishes_plain_files_from_sfx() {
        let scratch = Scratch::new();
        let plain = scratch.write("plain.txt", "hello");
        assert!(!has_rar_signature(&plain.display().to_string()));
        let sfx = make_rar_sfx_installer(&scratch, &[(INF_FILES[0], &fake_inf())]);
        assert!(has_rar_signature(&sfx));
    }

    /// Intel's own installer, named in `GUESTHOUSE_INTEL_INSTALLER`, with the cards in
    /// `GUESTHOUSE_INTEL_DEVICE` as hex, split by commas. Run by hand, as the installer is most of a
    /// gigabyte and not ours. Each card has to be covered, with every file the daemon names for its
    /// generation.
    #[test]
    #[ignore = "needs Intel's installer"]
    fn a_real_installer_is_read() {
        use crate::setup::intel::{NAMED_FILES, kind_files};
        use guesthouse_backend_intel::generation;
        let path = std::env::var("GUESTHOUSE_INTEL_INSTALLER").unwrap();
        for device in std::env::var("GUESTHOUSE_INTEL_DEVICE").unwrap().split(',') {
            let device = u32::from_str_radix(device.trim(), 16).unwrap();
            let package = read_intel_installer(&path, device)
                .unwrap_or_else(|failure| panic!("{device:04X}: {}", failure.0));
            println!("covers {device:04X}: {} files, {}", package.entries.len(), package.version);
            let generation = generation::for_device(device as u16).expect("a generation lists the card");
            let named = NAMED_FILES.iter().copied().chain(kind_files(&generation.drivers));
            for name in named {
                let entry = format!("{DRIVER_ENTRY}/{name}");
                assert!(
                    package.entries.iter().any(|found| found.eq_ignore_ascii_case(&entry)),
                    "{device:04X}: {name}"
                );
            }
        }
    }

    #[test]
    #[ignore = "needs Intel's installer"]
    fn a_real_installer_is_unpacked() {
        let path = std::env::var("GUESTHOUSE_INTEL_INSTALLER").unwrap();
        let ref_dir = std::env::var("GUESTHOUSE_INTEL_REF_DIR").ok();
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        for device in std::env::var("GUESTHOUSE_INTEL_DEVICE").unwrap().split(',') {
            let device = u32::from_str_radix(device.trim(), 16).unwrap();
            let package = read_intel_installer(&path, device)
                .unwrap_or_else(|failure| panic!("{device:04X}: {}", failure.0));
            let folder = unpack_intel(&Extraction::new(&path), &context, &package, &|_| {}).unwrap();
            assert_eq!(missing_files(&folder), Vec::<String>::new(), "{device:04X}");
            if let Some(ref ref_dir) = ref_dir {
                let mut compared = 0usize;
                for entry in fs::read_dir(&folder).unwrap().flatten() {
                    let name = entry.file_name();
                    if name == SYSTEM_LIST {
                        continue;
                    }
                    let got = fs::read(entry.path()).unwrap();
                    let expected = fs::read(Path::new(ref_dir).join(&name)).unwrap();
                    assert_eq!(got, expected, "{device:04X}: {:?}", name);
                    compared += 1;
                }
                println!("matched {compared} files bit-for-bit for {device:04X}");
            }
        }
    }

    /// The release is the Intel daemon's, which lives in the backend.
    #[test]
    fn the_release_is_the_one_the_daemon_takes() {
        let path = format!("{}/../backend-intel/src/protocol/guest_driver.rs", env!("CARGO_MANIFEST_DIR"));
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains(&format!("GUEST_RELEASES: [&str; 1] = [\"{INTEL_WINDOWS_DRIVER}\"]")));
    }
}
