//! The firmware files, which come from the distribution. Fedora's are named outright, as a machine's
//! settings file has to match the size of its firmware, and machines made here have those. Anywhere
//! else, QEMU's own descriptors say where a distribution put them.

use crate::disk_image::convert::convert;
use crate::disk_image::format::DiskFormat;
use crate::disk_image::header::{check_stands_alone, looks_like_qcow2, named, virtual_size};
use crate::failure::{Failure, Result};
use crate::writable_copy::OWNER_WRITES;
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub(crate) mod raw_code;

const FEDORA_FOLDER: &str = "/usr/share/edk2/ovmf";
/// Where QEMU looks for descriptors, as its firmware.json says. A file in `/etc` stands in for one of
/// the same name in `/usr`, which is how an administrator adds their own. NixOS has nothing in
/// `/usr`, so its Guesthouse module puts its descriptors in `/etc`.
const DESCRIPTOR_FOLDERS: [&str; 2] = ["/usr/share/qemu/firmware", "/etc/qemu/firmware"];
const SECURE_BOOT: &str = "secure-boot";
const ENROLLED_KEYS: &str = "enrolled-keys";
const NEEDS_SMM: &str = "requires-smm";
/// Many times what a firmware for these machines keeps, which is less than 1 MiB.
pub(crate) const MOST_SETTINGS_BYTES: u64 = 16 << 20;
const QCOW2: &str = "qcow2";
const RAW: &str = "raw";
/// What a firmware volume, which a raw settings file begins with, says of itself, and where.
const VOLUME_MARK: [u8; 4] = *b"_FVH";
const VOLUME_MARK_AT: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    pub code: PathBuf,
    /// Goes with `code`.
    pub vars: PathBuf,
    /// The build of `code` with neither SMM nor Secure Boot, if there is one. It goes with `vars` too, so a
    /// machine can go from one to the other and keep its settings. The other two need SMM: without it they
    /// hang before they show anything, and with it this one can't save its settings.
    pub code_without_smm: Option<PathBuf>,
    /// The one with TPM drivers.
    pub code_secure: PathBuf,
    /// With Microsoft's keys, so Secure Boot is on. It goes with `code_secure`.
    pub vars_secure: PathBuf,
}

/// QEMU's word for a firmware file's format, which depends on the distribution.
pub fn format_of(file: &Path) -> &'static str {
    if file.extension().is_some_and(|name| name == QCOW2) { QCOW2 } else { RAW }
}

/// The format of a machine's settings file, which goes with the firmware `code`. It was made in the
/// same format, but one that has been on the native backend is raw whatever this PC's firmware is.
///
/// The guest's firmware writes the file, so what it holds only ever turns a qcow2 into raw, and never
/// the other way where the firmware is raw. One that names another file is given to QEMU as raw too:
/// Guesthouse makes none, so its guest wrote that header, and as raw no file it names is opened.
pub fn settings_format(code: &Path, settings: &Path) -> &'static str {
    let made_as = format_of(code);
    let names_a_file = || named(settings).map_or(true, |found| found.backing.is_some() || found.data_file);
    if made_as == QCOW2 && (begins_as_a_volume(settings) || names_a_file()) { RAW } else { made_as }
}

/// Writes a machine's settings file `to`, a new or an empty one, from the distribution's `template`. QEMU takes
/// it in the template's own format, and the native backend only raw.
pub fn make_settings(template: &Path, to: &Path, raw: bool) -> Result<()> {
    if raw && format_of(template) == QCOW2 {
        return settings_as_raw(template, to);
    }
    if fs::copy(template, to)? == 0 {
        return Err(Failure(format!("{} is empty.", template.display())));
    }
    let_owner_write(to)
}

/// The distribution's is read-only, and so is a copy of it.
fn let_owner_write(file: &Path) -> Result<()> {
    let mut permissions = fs::metadata(file)?.permissions();
    permissions.set_mode(permissions.mode() | OWNER_WRITES);
    Ok(fs::set_permissions(file, permissions)?)
}

/// Refuses a settings file that is larger than any firmware's, itself or as the disk it says it is: its guest or
/// another PC can have written it, and it is written again in full.
pub(crate) fn check_settings_size(settings: &Path) -> Result<()> {
    let bytes = fs::metadata(settings)?.len().max(virtual_size(settings).unwrap_or(0));
    if bytes > MOST_SETTINGS_BYTES {
        return Err(Failure(format!(
            "{} is far larger than firmware settings can be.",
            settings.file_name().unwrap_or_default().display()
        )));
    }
    Ok(())
}

/// Writes a settings file that is a qcow2 again as a raw one, `to`, a new or an empty file. One that names
/// another file is refused before qemu-img opens it.
pub fn settings_as_raw(settings: &Path, to: &Path) -> Result<()> {
    check_stands_alone(settings)?;
    check_settings_size(settings)?;
    convert(settings, DiskFormat::Qcow2, to)?;
    let_owner_write(to)
}

fn begins_as_a_volume(file: &Path) -> bool {
    let mut start = [0; VOLUME_MARK_AT + VOLUME_MARK.len()];
    let read = File::open(file).and_then(|mut file| file.read_exact(&mut start));
    read.is_ok() && start[VOLUME_MARK_AT..] == VOLUME_MARK && !looks_like_qcow2(file)
}

/// Which of a distribution's firmware is looked for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Build {
    /// With Secure Boot and SMM, and without any keys.
    Secure,
    /// The same with Microsoft's keys.
    WithKeys,
    /// With neither Secure Boot nor SMM.
    WithoutSmm,
}

/// The code and settings files of a descriptor, if it's split firmware for this kind of PC and the `build`
/// asked for.
fn files_of(descriptor: &Value, build: Build) -> Option<(PathBuf, PathBuf)> {
    let has = |list: &Value, word: &str| {
        list.as_array().is_some_and(|words| words.iter().any(|found| found == word))
    };
    let features = &descriptor["features"];
    let suits_this_pc = descriptor["targets"]
        .as_array()?
        .iter()
        .any(|target| target["architecture"] == "x86_64" && target["machines"].to_string().contains("q35"));
    let secure = build != Build::WithoutSmm;
    let wanted = has(&descriptor["interface-types"], "uefi")
        && suits_this_pc
        && descriptor["mapping"]["device"] == "flash"
        && has(features, SECURE_BOOT) == secure
        && has(features, NEEDS_SMM) == secure
        && has(features, ENROLLED_KEYS) == (build == Build::WithKeys);
    let mapping = &descriptor["mapping"];
    let file = |part: &str| mapping[part]["filename"].as_str().map(PathBuf::from);
    wanted.then(|| Some((file("executable")?, file("nvram-template")?))).flatten()
}

/// Whether two templates are for the same kind of settings file, so that firmware made with either can go on
/// with a file from the other. A distribution can keep one under two names, or a copy for each build.
///
/// The template of a raw settings file is a firmware volume, and says itself how large it is, where the
/// variables and the block for unfinished writes are, and in which format. It comes from the build of the
/// firmware it goes with. Equal ones thus were made for the same layout. A file that is no volume, such as an
/// empty or a qcow2 one, doesn't say that, and has to be the same file.
fn same_settings(one: &Path, other: &Path) -> bool {
    let real = |file: &Path| fs::canonicalize(file).ok();
    one == other
        || real(one).is_some_and(|found| real(other) == Some(found))
        || volume_in(one).is_some_and(|volume| volume_in(other) == Some(volume))
}

/// What a raw settings file holds, unless it is no such file or larger than any.
fn volume_in(file: &Path) -> Option<Vec<u8>> {
    if !fs::metadata(file).is_ok_and(|found| found.is_file()) || !begins_as_a_volume(file) {
        return None;
    }
    let mut volume = Vec::new();
    File::open(file).ok()?.take(MOST_SETTINGS_BYTES + 1).read_to_end(&mut volume).ok()?;
    (volume.len() as u64 <= MOST_SETTINGS_BYTES).then_some(volume)
}

/// What the descriptors in `folders` say, a later folder's file standing in for an earlier one of the
/// same name. QEMU goes through them in name order, whichever folder each is in, and so does this.
fn from_descriptors(folders: &[&Path]) -> Option<Firmware> {
    let mut by_name: BTreeMap<OsString, PathBuf> = BTreeMap::new();
    for folder in folders {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            by_name.insert(entry.file_name(), entry.path());
        }
    }
    let descriptors: Vec<Value> =
        by_name.values().filter_map(|path| serde_json::from_slice(&fs::read(path).ok()?).ok()).collect();
    let all = |build| descriptors.iter().filter_map(move |found| files_of(found, build));
    let (code, vars) = all(Build::Secure).next()?;
    let code_without_smm =
        all(Build::WithoutSmm).find(|(_, its_vars)| same_settings(its_vars, &vars)).map(|(code, _)| code);
    // Arch ships no firmware with keys. A VM with no TPM never uses it, and one with a TPM gets
    // Secure Boot off.
    let (code_secure, vars_secure) =
        all(Build::WithKeys).next().unwrap_or_else(|| (code.clone(), vars.clone()));
    Some(Firmware { code, vars, code_without_smm, code_secure, vars_secure })
}

impl Firmware {
    pub fn fedora() -> Self {
        let file = |name: &str| Path::new(FEDORA_FOLDER).join(name);
        Self {
            code: file("OVMF_CODE.secboot.fd"),
            vars: file("OVMF_VARS.fd"),
            code_without_smm: Some(file("OVMF_CODE.fd")),
            code_secure: file("OVMF_CODE_4M.secboot.qcow2"),
            vars_secure: file("OVMF_VARS_4M.secboot.qcow2"),
        }
    }
}

impl Default for Firmware {
    fn default() -> Self {
        let named = Self::fedora();
        if named.code.exists() {
            return named;
        }
        let folders = DESCRIPTOR_FOLDERS.map(Path::new);
        from_descriptors(&folders).unwrap_or(named)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    fn descriptor(code: &str, vars: &str, features: &str) -> String {
        format!(
            r#"{{"interface-types": ["uefi"],
                "mapping": {{"device": "flash", "mode": "split",
                  "executable": {{"filename": "{code}", "format": "raw"}},
                  "nvram-template": {{"filename": "{vars}", "format": "raw"}}}},
                "targets": [{{"architecture": "x86_64", "machines": ["pc-q35-*"]}}],
                "features": [{features}]}}"#
        )
    }

    #[test]
    fn debians_descriptors_give_its_firmware() {
        let scratch = Scratch::new();
        scratch.write(
            "firmware/40-secure-enrolled.json",
            descriptor(
                "/o/CODE.secboot.fd",
                "/o/VARS.ms.fd",
                r#""enrolled-keys", "requires-smm", "secure-boot""#,
            ),
        );
        scratch.write(
            "firmware/50-secure.json",
            descriptor("/o/CODE.secboot.fd", "/o/VARS.fd", r#""requires-smm", "secure-boot""#),
        );
        scratch.write("firmware/60-plain.json", descriptor("/o/CODE.fd", "/o/PLAIN.fd", ""));
        let found = from_descriptors(&[&scratch.path("firmware")]).unwrap();
        assert_eq!(found.code, Path::new("/o/CODE.secboot.fd"));
        assert_eq!(found.vars, Path::new("/o/VARS.fd"));
        assert_eq!(found.vars_secure, Path::new("/o/VARS.ms.fd"));
        assert_eq!(
            found.code_without_smm, None,
            "the plain build keeps its settings in another kind of file"
        );
    }

    #[test]
    fn the_firmware_without_smm_is_the_one_that_shares_the_settings_file() {
        let scratch = Scratch::new();
        let secure = r#""requires-smm", "secure-boot""#;
        scratch.write("firmware/50-secure.json", descriptor("/o/CODE.secboot.fd", "/o/VARS.fd", secure));
        scratch.write("firmware/51-small.json", descriptor("/o/CODE_2M.fd", "/o/VARS_2M.fd", ""));
        // Neither of these is one: the first does without SMM and still has Secure Boot.
        scratch.write("firmware/52-half.json", descriptor("/o/HALF.fd", "/o/VARS.fd", r#""secure-boot""#));
        scratch.write("firmware/53-half.json", descriptor("/o/HALF.fd", "/o/VARS.fd", r#""requires-smm""#));
        scratch.write("firmware/60-plain.json", descriptor("/o/CODE.fd", "/o/VARS.fd", r#""acpi-s3""#));
        let found = from_descriptors(&[&scratch.path("firmware")]).unwrap();
        assert_eq!((found.code, found.vars), ("/o/CODE.secboot.fd".into(), "/o/VARS.fd".into()));
        assert_eq!(found.code_without_smm, Some("/o/CODE.fd".into()));
    }

    #[test]
    fn templates_go_together_by_the_file_they_are_or_the_layout_they_hold() {
        let scratch = Scratch::new();
        let secure = scratch.write("secure/VARS.fd", volume());
        let write = |name: &str, bytes: Vec<u8>| scratch.write(name, bytes);
        std::os::unix::fs::symlink(&secure, scratch.path("LINK.fd")).unwrap();
        let mut other = volume();
        other[60] ^= 1;
        let mut longer = volume();
        longer.push(0);
        let large = write("large.fd", volume());
        File::options().write(true).open(&large).unwrap().set_len(MOST_SETTINGS_BYTES + 1).unwrap();
        fs::copy(&large, scratch.path("large-copy.fd")).unwrap();
        let blank = write("blank.fd", vec![0xff; 4096]);
        write("blank-copy.fd", vec![0xff; 4096]);
        let found_for = |of: &Path, plain: PathBuf| {
            let words = r#""requires-smm", "secure-boot""#;
            scratch.write("d/50.json", descriptor("/o/SECURE", of.to_str().unwrap(), words));
            scratch.write("d/60.json", descriptor("/o/PLAIN", plain.to_str().unwrap(), ""));
            from_descriptors(&[&scratch.path("d")]).unwrap().code_without_smm.is_some()
        };
        for (of, plain, together) in [
            (&secure, secure.clone(), true),
            (&secure, scratch.path("LINK.fd"), true),
            (&secure, write("plain/VARS.fd", volume()), true),
            (&secure, write("other.fd", other), false),
            (&secure, write("longer.fd", longer), false),
            (&secure, scratch.path("not-there.fd"), false),
            (&secure, scratch.path("secure"), false),
            (&blank, scratch.path("blank-copy.fd"), false),
            (&blank, blank.clone(), true),
            (&large, scratch.path("large-copy.fd"), false),
        ] {
            assert_eq!(found_for(of, plain.clone()), together, "{} and {}", of.display(), plain.display());
        }
    }

    #[test]
    fn a_file_that_isnt_a_descriptor_is_passed_over() {
        let scratch = Scratch::new();
        let features = r#""enrolled-keys", "requires-smm", "secure-boot""#;
        scratch.write("firmware/40-keys.json", descriptor("/s/CODE", "/s/VARS.ms", features));
        let features = r#""requires-smm", "secure-boot""#;
        scratch.write("firmware/50-secure.json", descriptor("/s/CODE", "/s/VARS", features));
        scratch.write("firmware/60-plain.json", descriptor("/s/PLAIN", "/s/PLAIN_VARS", ""));
        scratch.write("firmware/70-not-json.json", "nothing");
        let found = from_descriptors(&[&scratch.path("firmware")]).unwrap();
        assert_eq!(found.vars, Path::new("/s/VARS"));
        assert_eq!(found.vars_secure, Path::new("/s/VARS.ms"));
        assert_eq!((format_of(&found.code), format_of(&found.code_secure)), ("raw", "raw"));
    }

    #[test]
    fn with_no_firmware_with_keys_the_plain_one_stands_in() {
        let scratch = Scratch::new();
        let features = r#""requires-smm", "secure-boot""#;
        scratch.write("firmware/50-secure.json", descriptor("/s/CODE", "/s/VARS", features));
        let found = from_descriptors(&[&scratch.path("firmware")]).unwrap();
        assert_eq!(found.vars_secure, Path::new("/s/VARS"));
        assert_eq!(from_descriptors(&[&scratch.path("nothing")]), None);
    }

    #[test]
    fn with_no_firmware_for_this_pc_there_is_no_answer() {
        let scratch = Scratch::new();
        scratch.write("firmware/10-other.json", descriptor("/o/C", "/o/V", "").replace("x86_64", "aarch64"));
        assert_eq!(from_descriptors(&[&scratch.path("firmware")]), None);
        assert_eq!(from_descriptors(&[&scratch.path("nowhere")]), None);
    }

    #[test]
    fn a_descriptor_in_etc_stands_in_for_the_one_of_its_name() {
        let scratch = Scratch::new();
        let secure = r#""requires-smm", "secure-boot""#;
        scratch.write("usr/50-secure.json", descriptor("/usr/CODE", "/usr/VARS", secure));
        scratch.write("etc/50-secure.json", descriptor("/etc/CODE", "/etc/VARS", secure));
        let keys = r#""enrolled-keys", "requires-smm", "secure-boot""#;
        scratch.write("usr/40-keys.json", descriptor("/usr/CODE", "/usr/VARS.ms", keys));
        let found = from_descriptors(&[&scratch.path("usr"), &scratch.path("etc")]).unwrap();
        assert_eq!((found.code, found.vars), ("/etc/CODE".into(), "/etc/VARS".into()));
        assert_eq!(found.vars_secure, Path::new("/usr/VARS.ms"));
    }

    #[test]
    fn descriptors_in_etc_alone_are_enough() {
        let scratch = Scratch::new();
        let secure = r#""requires-smm", "secure-boot""#;
        scratch.write("etc/50-secure.json", descriptor("/nix/store/o/CODE", "/nix/store/o/VARS", secure));
        let found = from_descriptors(&[&scratch.path("usr"), &scratch.path("etc")]).unwrap();
        assert_eq!(found.code, Path::new("/nix/store/o/CODE"));
    }

    #[test]
    fn the_format_is_in_the_name() {
        assert_eq!(format_of(Path::new("/o/CODE.secboot.qcow2")), "qcow2");
        assert_eq!(format_of(Path::new("/o/CODE.secboot.fd")), "raw");
    }

    /// A raw settings file as the firmware leaves it: sixteen zeros, its kind, its size, its mark.
    fn volume() -> Vec<u8> {
        let mut bytes = vec![0; 4096];
        bytes[16..32].fill(0x8d);
        bytes[VOLUME_MARK_AT..VOLUME_MARK_AT + VOLUME_MARK.len()].copy_from_slice(&VOLUME_MARK);
        bytes
    }

    fn qcow2(scratch: &Scratch, name: &str, options: &[&str]) -> PathBuf {
        let path = scratch.path(name);
        let made = std::process::Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2"])
            .args(options)
            .arg(&path)
            .arg("4M")
            .status();
        assert!(made.unwrap().success());
        path
    }

    #[test]
    fn a_settings_file_that_was_made_raw_is_raw_beside_qcow2_firmware() {
        let scratch = Scratch::new();
        let (code, raw_code) = (Path::new("/o/CODE.qcow2"), Path::new("/o/CODE.fd"));
        let raw = scratch.write("raw.fd", volume());
        assert_eq!(settings_format(code, &raw), "raw");
        // As the firmware's own is copied, whatever the copy is called.
        let own = qcow2(&scratch, "vars.fd", &[]);
        assert_eq!(settings_format(code, &own), "qcow2");
        assert_eq!(settings_format(code, &scratch.path("missing.fd")), "qcow2");
        assert_eq!(settings_format(raw_code, &raw), "raw");
    }

    #[test]
    fn a_settings_file_its_guest_wrote_never_has_another_file_opened() {
        let scratch = Scratch::new();
        let code = Path::new("/o/CODE.qcow2");
        let secret = scratch.write("secret", vec![1; 4096]).display().to_string();
        let backed = qcow2(&scratch, "backed.fd", &["-F", "raw", "-b", &secret]);
        assert_eq!(settings_format(code, &backed), "raw");
        let data = format!("data_file={}", scratch.path("data.raw").display());
        let external = qcow2(&scratch, "external.fd", &["-o", &data]);
        assert_eq!(settings_format(code, &external), "raw");
        // Raw firmware never has a settings file taken for a qcow2, whatever it begins with.
        let alone = qcow2(&scratch, "alone.fd", &[]);
        assert_eq!(settings_format(Path::new("/o/CODE.fd"), &alone), "raw");
    }
}
