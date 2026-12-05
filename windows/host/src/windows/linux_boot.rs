//! How each release's installer starts from a Linux guest's files disk, and which release an ISO is.
//! Ubuntu, Fedora and Debian: the installer's own Shim and GRUB as the firmware's fallback, with a
//! menu of ours where that GRUB looks; Arch: its systemd-boot with the live system beside it. The
//! answers: Ubuntu's autoinstall and Arch's cloud-init in `user-data`, Fedora's kickstart, Debian's
//! preseed in an initrd of its own.

use super::prepare::write;
use crate::guest::linux::{BOOT_FILES, Distro, FILES, unix_text};
use crate::guest::{arch, debian, fedora};
use guesthouse_hcs::guest_volume::GuestVolume;
use std::fs;
use std::path::Path;

/// The guest's own scripts' folder on the files disk, which every release gets.
const GUEST_SCRIPTS: &str = "guesthouse\\";

/// What the ISO must have for its installer to start from the files disk.
pub(super) fn needed(distro: Distro) -> Vec<&'static str> {
    match distro {
        Distro::Arch => vec![arch::LOADER.0, arch::INSTALLER_KERNEL, arch::INSTALLER_INITRD, arch::ISO_ENTRY],
        _ => vec![distro.initrd(), BOOT_FILES[0].0, BOOT_FILES[1].0],
    }
}

/// Puts the installer's start and its answers on the files disk, and says the release, if the ISO
/// says it. `stage2` is Fedora's second stage, from its ISO's menu.
#[allow(clippy::disallowed_methods)] // the host's own ISO, not a guest's disk
pub(super) fn installer_files(
    guest: &GuestVolume,
    distro: Distro,
    iso_root: &Path,
    stage2: Option<&str>,
) -> Result<Option<String>, String> {
    let copy =
        |from: &str, to: &str| guest.copy_in(&iso_root.join(from), to).map_err(|error| error.to_string());
    if distro != Distro::Arch {
        for (from, to) in BOOT_FILES {
            // MokManager is only needed to enrol keys, which this never does, so an ISO without it is fine.
            if iso_root.join(from).is_file() {
                copy(from, to)?;
            }
        }
    }
    // The scripts are every release's; Ubuntu's menu and answer file are the rest of FILES.
    for (path, text) in FILES {
        if distro == Distro::Ubuntu || path.starts_with(GUEST_SCRIPTS) {
            write(guest, path, &unix_text(text))?;
        }
    }
    let read = |path: &str| fs::read_to_string(iso_root.join(path)).unwrap_or_default();
    Ok(match distro {
        Distro::Ubuntu => ubuntu_release(&read(r".disk\info")),
        Distro::Fedora => {
            let stage2 = stage2.ok_or("Fedora's ISO doesn't say where its installer is.")?;
            for menu in fedora::MENUS {
                write(guest, menu, &fedora::menu(stage2))?;
            }
            write(guest, fedora::KICKSTART, &unix_text(fedora::KICKSTART_TEXT))?;
            fedora::release(stage2)
        }
        Distro::Debian => {
            for menu in debian::MENUS {
                write(guest, menu, &unix_text(debian::MENU))?;
            }
            let initrd = debian::initrd_with("preseed.cfg", unix_text(debian::PRESEED).as_bytes());
            guest.write(debian::PRESEED_INITRD, &initrd).map_err(|error| error.to_string())?;
            write(guest, debian::LATE.0, &unix_text(debian::LATE.1))?;
            debian::release(&read(debian::DISC_INFO))
        }
        Distro::Arch => {
            copy(arch::LOADER.0, arch::LOADER.1)?;
            copy(arch::INSTALLER_KERNEL, arch::KERNEL_COPY)?;
            copy(arch::INSTALLER_INITRD, arch::INITRD_COPY)?;
            let entry = arch::entry(&read(arch::ISO_ENTRY))
                .ok_or("Arch's ISO doesn't say how its live system finds the ISO.")?;
            write(guest, arch::LOADER_CONF.0, arch::LOADER_CONF.1)?;
            write(guest, arch::ENTRY, &entry)?;
            write(guest, crate::guest::linux::USER_DATA, &unix_text(arch::USER_DATA))?;
            write(guest, "meta-data", "instance-id: guesthouse-arch\n")?;
            write(guest, arch::INSTALL.0, &unix_text(arch::INSTALL.1))?;
            Some(arch::RELEASE.to_owned())
        }
    })
}

/// The release from an Ubuntu ISO's `.disk\info`, `Ubuntu-Server 26.04 LTS "..."`: "26.04".
pub(super) fn ubuntu_release(info: &str) -> Option<String> {
    let version = info.split_whitespace().nth(1)?;
    let mut parts = version.split('.');
    let (year, month) = (parts.next()?, parts.next()?);
    let digits = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit());
    (digits(year) && digits(month)).then(|| format!("{year}.{month}"))
}
