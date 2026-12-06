//! How the system on a drive machine's partitions boots, read from its EFI partition, and so how
//! the one-time boot that sets it up boots from Guesthouse's own disk (GHSETUP) instead (owner,
//! 2026-12-05: the setup's boot never writes the system's EFI partition). systemd-boot: a copy of
//! the system's systemd-boot, its default entry's kernel and initramfs, and an entry of its own.
//! GRUB: a copy of the distribution's signed GRUB image, which carries every module it needs, and a
//! grub.cfg where that image looks, which boots the system's newest kernel from its /boot. The
//! files themselves are `setup_disk`'s.

use super::check::{EspTree, Fs, FsFacts, NoBoot, PartFacts};
use super::grub_image::GrubImage;
use guesthouse_control::Support;

pub const LOADER_CONF: &str = "loader/loader.conf";
/// systemd-boot's own file, as distributions install it.
pub const SYSTEMD_BOOT: &str = "EFI/systemd/systemd-bootx64.efi";
/// What's said of a GRUB that loads its modules from the system's partition.
pub const MODULAR_GRUB: &str = "Its GRUB was made for this PC by grub-install (as Arch's is) and loads its modules from the system's own partition, which isn't supported for setup yet.";
/// The modules a copy of the GRUB image needs inside it for the setup's grub.cfg, besides the one
/// for /boot's file system.
const GRUB_MODULES: [&str; 6] = ["normal", "linux", "search", "part_gpt", "test", "regexp"];

/// How the one-time boot is booted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Boot {
    SystemdBoot(SystemdBootPlan),
    Grub(GrubPlan),
}

/// A systemd-boot entry made from the system's default one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdBootPlan {
    /// The default entry's file, which this copies.
    pub from: String,
    /// systemd-boot's file on the EFI partition.
    pub loader: String,
    /// The kernel and initramfs images, as the entry names them (from the partition's root).
    pub linux: String,
    pub initrds: Vec<String>,
    pub options: String,
}

/// The distribution's GRUB, with what its small grub.cfg on the EFI partition (`EFI/ubuntu/grub.cfg`)
/// says of where /boot is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrubPlan {
    /// The GRUB image on the EFI partition, and the folder its built-in prefix names.
    pub image: String,
    pub prefix: String,
    /// The small grub.cfg's `search` line, as it is, which sets `variable` to /boot's device.
    pub search: String,
    pub variable: String,
    /// Where /boot's files are in that file system: `/boot`, or empty for a /boot of its own.
    pub boot_dir: String,
    pub boot_uuid: String,
    /// The root's UUID, file system and btrfs subvolume, once the root is known.
    pub root_uuid: Option<String>,
    pub root_fs: Option<Fs>,
    pub subvolume: Option<String>,
    pub family_fedora: bool,
}

impl Boot {
    pub fn loader_words(&self) -> &'static str {
        match self {
            Boot::SystemdBoot(_) => "systemd-boot",
            Boot::Grub(_) => "GRUB",
        }
    }

    /// The system's own kernel command line, where the EFI partition holds it.
    pub fn options(&self) -> Option<String> {
        match self {
            Boot::SystemdBoot(plan) => Some(plan.options.clone()),
            Boot::Grub(_) => None,
        }
    }

    /// The UUID of a /boot of its own, which isn't the root.
    pub fn separate_boot(&self) -> Option<&str> {
        match self {
            Boot::Grub(plan) if plan.boot_dir.is_empty() => Some(&plan.boot_uuid),
            _ => None,
        }
    }

    /// With what's known of the root, where the boot needs it.
    pub fn with_root(self, fs: Option<&FsFacts>) -> Boot {
        match self {
            Boot::Grub(plan) => {
                let root_uuid = fs.map(|fs| fs.uuid.clone()).filter(|uuid| !uuid.is_empty());
                let root_fs = fs.map(|fs| fs.kind.clone());
                let subvolume = subvolume_of(&plan.boot_dir, root_fs.as_ref(), plan.family_fedora);
                Boot::Grub(GrubPlan { root_uuid, root_fs, subvolume, ..plan })
            }
            other => other,
        }
    }
}

/// The btrfs subvolume the root is mounted from: the first part of /boot's path when /boot is in
/// one (`/@/boot`), or Fedora's `root` beside a /boot of its own; otherwise the default.
fn subvolume_of(boot_dir: &str, root_fs: Option<&Fs>, fedora: bool) -> Option<String> {
    if root_fs != Some(&Fs::Btrfs) {
        return None;
    }
    if let Some(rest) = boot_dir.strip_prefix('/')
        && let Some((first, _)) = rest.split_once('/')
        && first != "boot"
    {
        return Some(first.to_owned());
    }
    (boot_dir.is_empty() && fedora).then(|| "root".to_owned())
}

/// A systemd-boot entry's keys and values; `initrd` and `options` may come more than once.
fn entry_fields(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let (key, value) = line.split_once([' ', '\t'])?;
            Some((key.to_owned(), value.trim().to_owned()))
        })
        .collect()
}

/// loader.conf's `default`, which may hold `*` and `?`.
fn default_pattern(loader_conf: &str) -> Option<String> {
    entry_fields(loader_conf).into_iter().rev().find(|(key, _)| key == "default").map(|(_, value)| value)
}

/// Whether `name` matches systemd-boot's glob `pattern`.
fn glob(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(b'*'), _) => glob(&pattern[1..], name) || (!name.is_empty() && glob(pattern, &name[1..])),
        (Some(b'?'), Some(_)) => glob(&pattern[1..], &name[1..]),
        (Some(p), Some(n)) if p.eq_ignore_ascii_case(n) => glob(&pattern[1..], &name[1..]),
        _ => false,
    }
}

fn no_boot(loader: &'static str, support: Support, reason: impl Into<String>) -> NoBoot {
    NoBoot { loader, support, reason: reason.into(), title: String::new() }
}

/// The system's own boot, which the setup's copies: its loader's default entry, or its first that
/// isn't a fallback or a rescue. Also that entry's title, which may name the distribution.
pub fn boot_of(esp: &EspTree, parts: &[PartFacts]) -> Result<(Boot, String), NoBoot> {
    let mut entries: Vec<&str> =
        esp.in_folder("loader/entries").filter(|path| path.to_ascii_lowercase().ends_with(".conf")).collect();
    entries.sort();
    if !entries.is_empty() {
        let pattern = esp.text(LOADER_CONF).and_then(default_pattern);
        let name = |path: &str| path.rsplit('/').next().unwrap_or(path).to_owned();
        let chosen = pattern
            .and_then(|pattern| {
                entries.iter().find(|path| {
                    let file = name(path);
                    glob(pattern.as_bytes(), file.as_bytes())
                        || glob(pattern.as_bytes(), file.trim_end_matches(".conf").as_bytes())
                })
            })
            .or_else(|| {
                entries.iter().find(|path| {
                    let lower = path.to_ascii_lowercase();
                    !lower.contains("fallback") && !lower.contains("rescue")
                })
            })
            .unwrap_or(&entries[0]);
        return systemd_boot_plan(esp, chosen);
    }
    if esp.in_folder("EFI/Linux").any(|path| path.to_ascii_lowercase().ends_with(".efi")) {
        return Err(no_boot(
            "systemd-boot",
            Support::Unknown,
            "Its kernels are unified images (EFI/Linux), which the setup's boot can't add the setup to yet.",
        ));
    }
    let mut grub_seen = false;
    for folder in esp.efi_folders().iter().filter(|folder| *folder != "boot") {
        let Some(image) = esp.find(&format!("EFI/{folder}/grubx64.efi")) else { continue };
        grub_seen = true;
        let Some(stub) = esp.find(&format!("EFI/{folder}/grub.cfg")) else { continue };
        let Some(plan) = esp.text(stub).and_then(|text| stub_plan(image, text, parts)) else { continue };
        let Some(read) = esp.grub_image(image) else {
            return Err(no_boot(
                "GRUB",
                Support::Unknown,
                format!("Its GRUB image ({image}) couldn't be read to see what it carries."),
            ));
        };
        let fs_module = parts
            .iter()
            .find_map(|part| part.fs.as_ref().filter(|fs| fs.uuid == plan.boot_uuid))
            .map(|fs| grub_module(&fs.kind))
            .unwrap_or("ext2");
        let mut needed = GRUB_MODULES.to_vec();
        needed.push(fs_module);
        if !read.prefix_on_its_partition() || !read.missing(&needed).is_empty() {
            return Err(no_boot("GRUB", Support::NotSupported, MODULAR_GRUB));
        }
        return Ok((Boot::Grub(GrubPlan { prefix: prefix_folder(read), ..plan }), folder.clone()));
    }
    let grub_settings =
        ["grub/grub.cfg", "boot/grub/grub.cfg", "grub2/grub.cfg"].iter().any(|path| esp.find(path).is_some());
    Err(if grub_seen || grub_settings {
        no_boot("GRUB", Support::NotSupported, MODULAR_GRUB)
    } else {
        no_boot(
            "",
            Support::NotSupported,
            "Its EFI partition has no systemd-boot entries and no GRUB Guesthouse knows.",
        )
    })
}

/// GRUB's module for a file system.
fn grub_module(fs: &Fs) -> &'static str {
    match fs {
        Fs::Btrfs => "btrfs",
        Fs::Xfs => "xfs",
        _ => "ext2",
    }
}

/// The image's prefix as a folder on the setup's disk, without its leading `/`.
fn prefix_folder(image: &GrubImage) -> String {
    image.prefix.as_deref().unwrap_or_default().trim_matches('/').to_owned()
}

fn systemd_boot_plan(esp: &EspTree, path: &str) -> Result<(Boot, String), NoBoot> {
    let fields = entry_fields(esp.text(path).unwrap_or_default());
    let all = |key: &str| fields.iter().filter(|(k, _)| k == key).map(|(_, v)| v.clone()).collect::<Vec<_>>();
    let title = all("title").into_iter().next().unwrap_or_default();
    let unknown = |reason: String| {
        Err(NoBoot { title: title.clone(), ..no_boot("systemd-boot", Support::Unknown, reason) })
    };
    let Some(linux) = all("linux").into_iter().next() else {
        return unknown(format!(
            "Its default entry ({path}) starts a unified image, which the setup's boot can't add the setup to yet."
        ));
    };
    let Some(loader) = esp.find(SYSTEMD_BOOT) else {
        return unknown(format!("systemd-boot's own file ({SYSTEMD_BOOT}) isn't on its EFI partition."));
    };
    let initrds: Vec<String> = all("initrd").iter().map(|initrd| fallback_of(esp, initrd)).collect();
    if let Some(missing) = std::iter::once(&linux)
        .chain(&initrds)
        .find(|image| esp.find(image.trim_start_matches('/')).is_none())
    {
        return unknown(format!("Its default entry's {missing} wasn't found on its EFI partition."));
    }
    let options = all("options").join(" ");
    let plan = SystemdBootPlan { from: path.to_owned(), loader: loader.to_owned(), linux, initrds, options };
    Ok((Boot::SystemdBoot(plan), title))
}

/// Arch's fallback image in place of its default one, when it's there: it has every driver, Hyper-V's
/// included, which the default one made for this machine's own hardware may not.
fn fallback_of(esp: &EspTree, initrd: &str) -> String {
    let Some(stem) = initrd.strip_suffix(".img").filter(|stem| stem.contains("initramfs-")) else {
        return initrd.to_owned();
    };
    if stem.ends_with("-fallback") {
        return initrd.to_owned();
    }
    let fallback = format!("{stem}-fallback.img");
    if esp.find(fallback.trim_start_matches('/')).is_some() { fallback } else { initrd.to_owned() }
}

/// A distribution's small grub.cfg: its `search ... --fs-uuid` line and `set prefix=` line.
fn stub_plan(image: &str, text: &str, parts: &[PartFacts]) -> Option<GrubPlan> {
    let search = text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("search") && (line.contains("fs-uuid") || line.contains("fs_uuid")))?;
    let words: Vec<&str> = search.split_whitespace().collect();
    let (uuid, variable) = if words[0] == "search.fs_uuid" {
        (words.get(1)?.to_string(), words.get(2).copied().unwrap_or("root").to_owned())
    } else {
        let variable = words.iter().find_map(|word| word.strip_prefix("--set=")).unwrap_or("root").to_owned();
        let uuid = words[1..].iter().rev().find(|word| !word.starts_with('-'))?.to_string();
        (uuid, variable)
    };
    let prefix = text.lines().map(str::trim).find_map(|line| line.strip_prefix("set prefix="))?;
    let prefix: String = prefix.chars().filter(|c| *c != '\'' && *c != '"').collect();
    let inside = prefix
        .strip_prefix(&format!("(${variable})"))
        .or_else(|| prefix.strip_prefix(&format!("(${{{variable}}})")))?;
    let boot_dir = inside.trim_end_matches('/').rsplit_once('/').map(|(dir, _)| dir.to_owned())?;
    // /boot's file system must be one of the chosen partitions, or the machine can't reach it.
    let lower = uuid.to_ascii_lowercase();
    parts.iter().find(|part| part.fs.as_ref().is_some_and(|fs| fs.uuid == lower))?;
    Some(GrubPlan {
        image: image.to_owned(),
        prefix: String::new(),
        search: search.to_owned(),
        variable,
        boot_dir,
        boot_uuid: lower,
        root_uuid: None,
        root_fs: None,
        subvolume: None,
        family_fedora: image.to_ascii_lowercase().contains("/fedora/"),
    })
}
