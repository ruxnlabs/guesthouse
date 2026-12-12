// SPDX-License-Identifier: GPL-2.0-or-later
//! Which graphics device a machine on the guarded path gets: Apple's ParavirtualizedGraphics
//! device with Kosmodrom beside it, or Kosmodrom's part alone (`launch::Launch::kosm_device`), which
//! is selected for eligible Linux machines and Windows guests with the live-resize driver.
//!
//! For Linux, the device with Kosmodrom alone is a PCI function of another identity, and a
//! guest whose kernel module does not know it has no desktop there, only the firmware's
//! framebuffer. So a machine moves to it only once its guest is known to have a module that does:
//! the driver version the guest last reported (`driver_version`: at the end of its install and
//! after each driver request) is `KOSM_SINCE` or newer. A machine whose guest reported an older one
//! keeps Apple's device, where every module works. One that never reported, as while it is being
//! installed, has the device its install chose (`default_graphics_device`): an install of the app's
//! chooses Kosmodrom's, whose option ROM gives the installer its firmware framebuffer, so Apple's
//! device and its guard of one macOS build are needed by no new machine. Without that word it keeps
//! Apple's device, as a machine made before it did.
//!
//! Two words of the person's come first. `"graphics_device": "pvg"` or `"kosm"` in the machine's
//! `machine.json` says the device and is never changed here. And a machine whose programs were sent
//! through the device (`guest_graphics` is `pvg`, Hardware, Graphics) keeps the device they asked
//! for.
//!
//! The agent asks once more at the start (`cannot_start`): the QEMU and the graphics process it
//! starts the machine with must be able to make the device. Where they cannot, a machine that was
//! not told `kosm` by hand starts on Apple's device.

use crate::driver_version;
use crate::guest_graphics::{KOSM, PVG};
use guesthouse_update_check::newer;
use std::path::Path;

/// The first Linux driver package whose kernel module knows the device with Kosmodrom alone.
/// Ubuntu's, Debian's and Fedora's packages share their numbers.
pub const KOSM_SINCE: &str = "0.1.16";

/// First Windows package with the session resize helper and connected mode changes.
pub const WINDOWS_RESIZE_SINCE: &str = "0.3.239";

pub fn windows_wanted(folder: &Path, setting: Option<&str>, install_default: Option<&str>) -> bool {
    if let Some(device) = setting {
        return device == KOSM;
    }
    driver_version::reported_version(folder)
        .map_or(install_default == Some(KOSM), |version| !newer(WINDOWS_RESIZE_SINCE, &version))
}

/// What `wanted` looks at, of a Linux machine on the guarded path.
pub struct Facts<'a> {
    /// `machine.json`'s `graphics_device`, if it says one.
    pub setting: Option<&'a str>,
    /// `machine.json`'s `guest_graphics`, if it says one.
    pub guest_graphics: Option<&'a str>,
    /// `machine.json`'s `default_graphics_device`: what its install chose, for while its guest has
    /// reported nothing.
    pub default: Option<&'a str>,
    /// The driver version the guest last reported.
    pub reported: Option<&'a str>,
}

/// Whether the machine's device is to have Kosmodrom alone.
pub fn wanted(facts: &Facts) -> bool {
    match facts.setting {
        Some(setting) => setting == KOSM,
        None => {
            facts.guest_graphics != Some(PVG)
                && match facts.reported {
                    Some(reported) => !newer(KOSM_SINCE, reported),
                    None => facts.default == Some(KOSM),
                }
        }
    }
}

/// `wanted`, with what the machine's folder says its guest last reported.
pub fn wanted_in(
    folder: &Path,
    setting: Option<&str>,
    guest_graphics: Option<&str>,
    default: Option<&str>,
) -> bool {
    let reported = driver_version::reported_version(folder);
    wanted(&Facts { setting, guest_graphics, default, reported: reported.as_deref() })
}

/// Why this start cannot make the device with Kosmodrom alone, if it cannot: QEMU's `pvg-fwd` has
/// to know `kosm-only`, and the graphics process needs its Kosmodrom, which is a dylib beside it.
pub fn cannot_start(qemu_knows: bool, host: &Path) -> Option<String> {
    if !qemu_knows {
        return Some("this QEMU's pvg-fwd does not know kosm-only".into());
    }
    let dylib = host.parent().map(|folder| folder.join(KOSM_DYLIB));
    if !dylib.is_some_and(|dylib| dylib.is_file()) {
        return Some(format!("there is no {KOSM_DYLIB} beside {}", host.display()));
    }
    None
}

/// Kosmodrom's half on the Mac, beside `guesthouse-pvg-host` (`mac/build-kosm-host.sh`).
pub const KOSM_DYLIB: &str = "libkosm_host.dylib";

#[cfg(test)]
mod tests {
    use super::*;

    fn facts<'a>(setting: Option<&'a str>, reported: Option<&'a str>) -> Facts<'a> {
        Facts { setting, guest_graphics: Some(KOSM), default: None, reported }
    }

    #[test]
    fn a_machine_moves_once_its_guest_reported_a_driver_that_knows_the_device() {
        assert!(!wanted(&facts(None, None)), "a guest that never reported keeps Apple's device");
        assert!(!wanted(&facts(None, Some("0.1.15"))));
        assert!(wanted(&facts(None, Some(KOSM_SINCE))));
        assert!(wanted(&facts(None, Some("0.2.0"))));
    }

    #[test]
    fn the_persons_word_comes_first_either_way() {
        assert!(wanted(&facts(Some(KOSM), None)));
        assert!(wanted(&facts(Some(KOSM), Some("0.1.15"))));
        assert!(!wanted(&facts(Some(PVG), Some("0.2.0"))));
    }

    #[test]
    fn an_install_of_the_apps_has_the_device_until_its_guest_reports() {
        let installed = Facts { default: Some(KOSM), ..facts(None, None) };
        assert!(wanted(&installed), "while installing, and until the guest reports");
        assert!(wanted(&Facts { reported: Some(KOSM_SINCE), ..installed }));
        assert!(
            !wanted(&Facts { reported: Some("0.1.15"), ..installed }),
            "an older module keeps Apple's device"
        );
        assert!(!wanted(&Facts { guest_graphics: Some(PVG), ..installed }));
        assert!(!wanted(&Facts { setting: Some(PVG), ..installed }));
    }

    #[test]
    fn programs_sent_through_the_device_keep_apples_device() {
        let new = Some("0.2.0");
        assert!(!wanted(&Facts { guest_graphics: Some(PVG), ..facts(None, new) }));
        assert!(wanted(&Facts { guest_graphics: None, ..facts(None, new) }));
    }

    #[test]
    fn the_folders_reported_version_decides() {
        let folder = std::env::temp_dir().join(format!("gh-graphics-device-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        assert!(!wanted_in(&folder, None, Some(KOSM), None));
        assert!(wanted_in(&folder, None, Some(KOSM), Some(KOSM)));
        driver_version::record_reported(&folder, "0.1.15").unwrap();
        assert!(!wanted_in(&folder, None, Some(KOSM), Some(KOSM)));
        driver_version::record_reported(&folder, KOSM_SINCE).unwrap();
        assert!(wanted_in(&folder, None, Some(KOSM), None));
        assert!(!wanted_in(&folder, Some(PVG), Some(KOSM), None));
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// Through the store, as a start reads it: every guest here reported a driver that knows the
    /// device, and only the guarded Linux machines move, or stay where their file says.
    #[test]
    fn guarded_machines_apply_the_installed_default_or_the_explicit_device() {
        use crate::store::{MACHINE_FILE, find};
        let machines = std::env::temp_dir().join(format!("gh-graphics-device-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&machines);
        for (id, kind, key) in [
            ("kosm", "linux", r#", "graphics_device": "kosm""#),
            ("pvg", "linux", r#", "graphics_device": "pvg""#),
            ("none", "linux", ""),
            ("installing", "linux", r#", "installer": "installer.iso""#),
            (
                "installing-new",
                "linux",
                r#", "installer": "installer.iso", "default_graphics_device": "kosm""#,
            ),
            ("qemu", "linux", r#", "graphics_device": "kosm", "graphics": "qemu""#),
            ("win", "windows", r#", "graphics_device": "kosm""#),
            ("plain-win", "windows", ""),
            ("bundled-win", "windows", r#", "default_graphics_device": "kosm""#),
            ("override-win", "windows", r#", "default_graphics_device": "kosm", "graphics_device": "pvg""#),
        ] {
            let text = format!(
                r#"{{"name": "{id}", "kind": "{kind}", "cores": 1, "memory_mb": 1, "disk": "d",
                "firmware_code": "c", "firmware_vars": "v"{key}}}"#
            );
            std::fs::create_dir_all(machines.join(id)).unwrap();
            std::fs::write(machines.join(id).join(MACHINE_FILE), text).unwrap();
            if id != "bundled-win" && id != "installing" && id != "installing-new" {
                driver_version::record_reported(&machines.join(id), KOSM_SINCE).unwrap();
            }
        }
        let launch = |id: &str| find(&machines, id).unwrap().launch.unwrap();
        let got = |id: &str| (launch(id).graphics_device, launch(id).kosm_device);
        assert_eq!(got("kosm"), (Some("kosm".into()), true));
        assert_eq!(got("pvg"), (Some("pvg".into()), false));
        assert_eq!(got("none"), (None, true));
        assert_eq!(got("installing"), (None, false), "made before installs chose the device");
        assert_eq!(got("installing-new"), (None, true));
        assert_eq!(got("qemu"), (Some("kosm".into()), false));
        assert_eq!(got("win"), (Some("kosm".into()), true));
        assert_eq!(got("plain-win"), (None, false));
        assert_eq!(got("bundled-win"), (None, true));
        assert_eq!(got("override-win"), (Some("pvg".into()), false));
        for id in ["plain-win", "override-win"] {
            driver_version::record_reported(&machines.join(id), WINDOWS_RESIZE_SINCE).unwrap();
        }
        assert_eq!(got("plain-win"), (None, true));
        assert_eq!(got("override-win"), (Some("pvg".into()), false));
        driver_version::record_reported(&machines.join("bundled-win"), "0.3.224").unwrap();
        assert_eq!(got("bundled-win"), (None, false));
        assert!(launch("win").problem().unwrap().contains("is not there"));
        assert!(crate::launch::qemu_args(&launch("win")).iter().any(|arg| arg.contains("kosm-only=on")));
        assert_eq!(find(&machines, "win").unwrap().graphics_device.as_deref(), Some("kosm"));
        // The device's own ROM is taken from the machine's folder when it is there.
        assert_eq!(launch("none").kosm_rom, None);
        std::fs::write(machines.join("none").join(crate::launch::KOSM_ROM_FILE), b"").unwrap();
        assert_eq!(launch("none").kosm_rom, Some(machines.join("none").join(crate::launch::KOSM_ROM_FILE)));
        // A guest that reports an older driver again goes back to Apple's device.
        driver_version::record_reported(&machines.join("none"), "0.1.15").unwrap();
        assert_eq!(got("none"), (None, false));
        let _ = std::fs::remove_dir_all(&machines);
    }

    #[test]
    fn a_start_needs_a_qemu_that_knows_and_the_dylib_beside_the_graphics_process() {
        let folder = std::env::temp_dir().join(format!("gh-graphics-device-can-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let host = folder.join("guesthouse-pvg-host");
        assert!(cannot_start(true, &host).unwrap().contains(KOSM_DYLIB));
        std::fs::write(folder.join(KOSM_DYLIB), b"").unwrap();
        assert_eq!(cannot_start(true, &host), None);
        assert!(cannot_start(false, &host).unwrap().contains("kosm-only"));
        let _ = std::fs::remove_dir_all(&folder);
    }
}
