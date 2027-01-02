//! What AMD's INF puts in Windows' system folders for the media runtime and Direct3D 11 extension
//! stubs, so programs loading AMF or AMD's Media Foundation encoders find them by name. A guest has
//! only the driver's folder in its host driver store.
//!
//! A normal install copies `amfrt64.dll` to System32 and `amfrt32.dll` to SysWOW64 (listed in the
//! INF's `CopyToVmOverwrite` keys for a VM lent the driver), and also places `atidxx64.dll` and
//! `atidxx32.dll` from the INF's `[DestinationDirs]` copy sections. Names come from the user's own
//! driver, and a later driver that renames or adds a file is followed without a change here.
//!
//! The same keys list AMD's copy of the OpenCL loader. Windows 11 comes with that loader and it finds
//! AMD's driver, so Windows' own stays.

use super::amd_package::display_inf;
use super::guest_files::{GuestFile, file_list};
use super::inf::latin1;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

/// The INF's value name for the media runtime, in the key that lists what a guest is given.
const RUNTIME_VALUE: &str = "amdadvancedmediaframework";
/// The keys by the folder the file goes to: 64-bit programs find System32, and 32-bit ones SysWOW64.
const KEYS: [(&str, &str); 2] = [("copytovmoverwrite", "System32"), ("copytovmoverwritewow64", "SysWOW64")];
/// System-folder files from `[DestinationDirs]` copy sections needed by AMD's Media Foundation
/// encoders (each is the installed name for the stub in the driver folder).
const EXTENSION_STUBS: [(&str, &str); 2] = [("System32", "atidxx64.dll"), ("SysWOW64", "atidxx32.dll")];

/// Normalizes an INF `[DestinationDirs]` destination string to the Windows folder it names.
fn destination_folder(raw: &str) -> Option<&'static str> {
    let clean: String = raw.split(';').next().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect();
    if clean == "11" {
        Some("System32")
    } else if clean.eq_ignore_ascii_case("10,syswow64") {
        Some("SysWOW64")
    } else {
        None
    }
}

/// Parses INF copy lines in `[DestinationDirs]`-mapped sections for `EXTENSION_STUBS`.
fn extension_stub_files(text: &str) -> Vec<GuestFile> {
    let mut section = String::new();
    let mut destinations: HashMap<String, &'static str> = HashMap::new();
    let mut entries: Vec<(String, GuestFile)> = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.split(';').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = name.trim().to_ascii_lowercase();
            continue;
        }
        if section == "destinationdirs" {
            if let Some((copy_sec, dest)) = line.split_once('=')
                && let Some(folder) = destination_folder(dest)
            {
                destinations.insert(copy_sec.trim().to_ascii_lowercase(), folder);
            }
            continue;
        }
        let Some(&folder) = destinations.get(&section) else { continue };
        let fields: Vec<&str> = line.split(',').map(|f| f.trim().trim_matches('"')).collect();
        let Some(name) = fields.first().copied().filter(|n| !n.is_empty()) else { continue };
        if !EXTENSION_STUBS.iter().any(|(f, n)| *f == folder && name.eq_ignore_ascii_case(n)) {
            continue;
        }
        let source = fields.get(1).copied().filter(|s| !s.is_empty()).unwrap_or(name);
        let source = source.rsplit('\\').next().unwrap_or(source);
        entries.push((
            section.clone(),
            GuestFile { folder: folder.to_owned(), source: source.to_owned(), name: name.to_owned() },
        ));
    }
    entries.into_iter().map(|(_, file)| file).collect()
}

/// The media runtime's files (and D3D11 extension stubs) the INF in `text` has a guest given, as
/// the folder, the file in the driver's folder and the name it gets there.
pub fn runtime_files(text: &str) -> Vec<GuestFile> {
    let mut found = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for line in text.lines().map(str::trim) {
        let fields: Vec<&str> = line.split(',').map(|field| field.trim().trim_matches('"')).collect();
        let [register, key, value, _kind, from, to] = fields[..] else { continue };
        let folder = KEYS.iter().find(|(wanted, _)| key.eq_ignore_ascii_case(wanted));
        if !register.eq_ignore_ascii_case("hkr") || !value.eq_ignore_ascii_case(RUNTIME_VALUE) {
            continue;
        }
        let (Some((_, folder)), Some(source)) = (folder, from.rsplit('\\').next()) else { continue };
        if seen.insert((folder.to_ascii_lowercase(), to.to_ascii_lowercase())) {
            found.push(GuestFile {
                folder: (*folder).to_owned(),
                source: source.to_owned(),
                name: to.to_owned(),
            });
        }
    }
    for file in extension_stub_files(text) {
        if seen.insert((file.folder.to_ascii_lowercase(), file.name.to_ascii_lowercase())) {
            found.push(file);
        }
    }
    found
}

/// The list the guest's script reads for the driver whose user-mode folder is `user_driver`, in the
/// form of [`file_list`], or why there is none. A file the driver's folder lacks is left out, as the
/// guest would be told to copy what isn't there.
pub fn runtime_file_list(user_driver: &Path) -> Result<String, String> {
    let inf = display_inf(user_driver).ok_or("AMD's driver was unpacked without its INF")?;
    let text =
        fs::read(&inf).map(|data| latin1(&data)).map_err(|why| format!("its INF can't be read: {why}"))?;
    let files: Vec<GuestFile> =
        runtime_files(&text).into_iter().filter(|file| user_driver.join(&file.source).is_file()).collect();
    if files.is_empty() {
        return Err("AMD's driver has no media runtime to give the guest".to_owned());
    }
    Ok(file_list(&files))
}

#[cfg(test)]
pub mod stand_in {
    use crate::setup::amd_guest_folder::stand_in::lay_out_driver;
    use crate::setup::amd_package::stand_in::{INF_NAME, inf, lay_out_package};
    use crate::testing::Scratch;
    use std::path::PathBuf;

    /// The lines of AMD's INF about the media runtime, with the OpenCL loader's beside them as it
    /// has them.
    pub const RUNTIME_LINES: &str = "\
HKR,CopyToVmOverwrite,AMDOpenCLLoader,%REG_MULTI_SZ%,\"B026716\\amd_opencl64.dll\",\"opencl.dll\"
HKR,CopyToVmOverwrite,AMDAdvancedMediaFramework,%REG_MULTI_SZ%,\"B026716\\amfrt64.dll\",\"amfrt64.dll\"
HKR,CopyToVmOverwriteWow64,AMDAdvancedMediaFramework,%REG_MULTI_SZ%,\"B026716\\amfrt32.dll\", \"amfrt32.dll\"
HKR,UMD,CFM_DEF,%REG_SZ%,1
";

    /// A driver as unpacked, whose INF has the media runtime lines and whose folder has the runtime
    /// files `files`. Returns the user-mode driver's folder.
    pub fn driver_with_runtime(scratch: &Scratch, files: &[&str]) -> PathBuf {
        lay_out_driver(scratch, "Display/WT6A_INF", "B026716", false);
        lay_out_package(scratch, "Display/WT6A_INF", "B026716");
        let text = format!("{}{RUNTIME_LINES}", inf("B026716", &[0x747E]));
        scratch.write(&format!("Display/WT6A_INF/{INF_NAME}"), text);
        for name in files {
            scratch.write(&format!("Display/WT6A_INF/B026716/{name}"), name);
        }
        scratch.path("Display/WT6A_INF/B026716")
    }
}

#[cfg(test)]
mod tests {
    use super::stand_in::{RUNTIME_LINES, driver_with_runtime};
    use super::*;
    use crate::setup::amd_guest_folder::stand_in::lay_out_driver;
    use crate::testing::Scratch;

    fn place(file: &GuestFile) -> (&str, &str, &str) {
        (&file.folder, &file.source, &file.name)
    }

    #[test]
    fn the_runtime_is_what_the_inf_gives_a_guest_for_each_folder_and_not_the_opencl_loader() {
        let found = runtime_files(RUNTIME_LINES);
        let found: Vec<_> = found.iter().map(place).collect();
        assert_eq!(
            found,
            [("System32", "amfrt64.dll", "amfrt64.dll"), ("SysWOW64", "amfrt32.dll", "amfrt32.dll")]
        );
    }

    #[test]
    fn a_renamed_runtime_is_followed_and_the_case_and_a_space_before_a_name_are_no_matter() {
        let text = "hkr,copytovmoverwrite,amdadvancedmediaframework,%REG_MULTI_SZ%,\"B1\\amfrt64_v2.dll\", \"amfrt64.dll\"";
        let found = runtime_files(text);
        assert_eq!(
            found.iter().map(place).collect::<Vec<_>>(),
            [("System32", "amfrt64_v2.dll", "amfrt64.dll")]
        );
    }

    #[test]
    fn an_inf_that_says_nothing_of_the_runtime_gives_none() {
        assert!(runtime_files("[Version]\nHKR,UMD,CFM_DEF,%REG_SZ%,1\n").is_empty());
    }

    #[test]
    fn the_list_has_each_file_the_driver_folder_has_as_the_guests_script_reads_it() {
        let scratch = Scratch::new();
        let folder = driver_with_runtime(&scratch, &["amfrt64.dll", "amfrt32.dll"]);
        let list = runtime_file_list(&folder).unwrap();
        assert_eq!(list, "System32\tamfrt64.dll\tamfrt64.dll\nSysWOW64\tamfrt32.dll\tamfrt32.dll\n");
    }

    #[test]
    fn a_file_the_driver_folder_lacks_is_left_out_and_none_at_all_is_said() {
        let scratch = Scratch::new();
        let folder = driver_with_runtime(&scratch, &["amfrt64.dll"]);
        assert_eq!(runtime_file_list(&folder).unwrap(), "System32\tamfrt64.dll\tamfrt64.dll\n");
        fs::remove_file(folder.join("amfrt64.dll")).unwrap();
        assert!(runtime_file_list(&folder).unwrap_err().contains("no media runtime"));
    }

    #[test]
    fn a_driver_unpacked_without_its_inf_is_said() {
        let scratch = Scratch::new();
        lay_out_driver(&scratch, "Display/WT6A_INF", "B026716", false);
        let folder = scratch.path("Display/WT6A_INF/B026716");
        assert!(runtime_file_list(&folder).unwrap_err().contains("without its INF"));
    }

    #[test]
    fn extension_stubs_are_read_from_destination_dirs_and_followed_when_present() {
        let text = format!(
            "{RUNTIME_LINES}\n\
             [DestinationDirs]\n\
             DS.System32 = 11\n\
             DS.SysWow64 = 10, SysWOW64\n\
             [DS.System32]\n\
             amdxc64.dll,amdxcstub64.dll,,0x00004000\n\
             atidxx64.dll,atidxxstub64.dll,,0x00004000\n\
             [DS.SysWow64]\n\
             atidxx32.dll,atidxxstub32.dll,,0x00004000\n"
        );
        let found: Vec<_> = runtime_files(&text);
        assert_eq!(
            found.iter().map(place).collect::<Vec<_>>(),
            [
                ("System32", "amfrt64.dll", "amfrt64.dll"),
                ("SysWOW64", "amfrt32.dll", "amfrt32.dll"),
                ("System32", "atidxxstub64.dll", "atidxx64.dll"),
                ("SysWOW64", "atidxxstub32.dll", "atidxx32.dll"),
            ]
        );
    }

    #[test]
    fn a_missing_extension_stub_on_disk_is_left_out_without_failing() {
        let scratch = Scratch::new();
        let folder = driver_with_runtime(&scratch, &["amfrt64.dll", "atidxxstub64.dll"]);
        let inf_path = folder.parent().unwrap().join(crate::setup::amd_package::stand_in::INF_NAME);
        let mut text = fs::read_to_string(&inf_path).unwrap();
        text.push_str(
            "\n[DestinationDirs]\nDS.System32 = 11\nDS.SysWow64 = 10, SysWOW64\n\
             [DS.System32]\natidxx64.dll,atidxxstub64.dll,,0x00004000\n\
             [DS.SysWow64]\natidxx32.dll,atidxxstub32.dll,,0x00004000\n",
        );
        fs::write(&inf_path, text).unwrap();
        assert_eq!(
            runtime_file_list(&folder).unwrap(),
            "System32\tamfrt64.dll\tamfrt64.dll\nSystem32\tatidxxstub64.dll\tatidxx64.dll\n"
        );
    }
}
