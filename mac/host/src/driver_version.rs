// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Whether the graphics driver in a machine is the newest published for its guest: the version of
//! that guest's own package (Windows, Ubuntu, Debian and Fedora each have one, with numbers of
//! their own; kept from the last fetch or look) against the version the machine last reported. The guest reports it at its first start and after each driver request
//! (`driver_update`), and this stores it (`record_reported`) and compares what it has. With either
//! unknown it says nothing, and the app shows nothing. It says nothing either while a request is
//! waiting for the machine's next start: the person has already asked for the newer driver.

use crate::driver_update::published_version;
use crate::install::plan::{Guest, Step};
use crate::install::state::{self, StepStatus};
use guesthouse_update_check::{is_version, newer};
use serde_json::json;
use std::fs;
use std::path::Path;

/// Where a machine's reported driver version is kept, in its folder.
const REPORTED_FILE: &str = "driver-version.txt";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverState {
    /// Nothing to say: no released package is known, or the machine is not a Windows install.
    Unknown,
    /// The machine has the released version or a newer one.
    Current,
    /// The machine's driver is older than the released one.
    Old { reported: String, released: String },
    /// The install did not put the driver in (it failed, or was left out) and a released one is known.
    Missing { released: String },
}

/// What the machine last reported as its driver's version.
pub fn reported_version(machine_folder: &Path) -> Option<String> {
    let text = fs::read_to_string(machine_folder.join(REPORTED_FILE)).ok()?;
    let version = text.trim().to_owned();
    is_version(&version).then_some(version)
}

/// Normalizes a raw driver version string reported by the guest (e.g. `"0.3.222"` or four-part
/// Windows INF `"0.3.222.0"`) into the three-part format stored in `driver-version.txt`.
pub fn normalize_reported(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if is_version(trimmed) {
        return Some(trimmed.to_owned());
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() == 4 {
        let three = format!("{}.{}.{}", parts[0], parts[1], parts[2]);
        if parts[3].chars().all(|c| c.is_ascii_digit()) && !parts[3].is_empty() && is_version(&three) {
            return Some(three);
        }
    }
    None
}

/// Keeps a version the machine reported. Refuses what is not three numbers.
pub fn record_reported(machine_folder: &Path, version: &str) -> Result<(), String> {
    if !is_version(version) {
        return Err(format!("{version} is not a version (three numbers)."));
    }
    fs::write(machine_folder.join(REPORTED_FILE), format!("{}\n", version.trim()))
        .map_err(|e| format!("Cannot keep the driver's version: {e}"))
}

/// Makes `to` hold the version `from` holds: the same one, or none when `from` has none. A
/// snapshot keeps the version beside its disk this way and gives it back with the disk
/// (`snapshots`), since a disk from before a driver went in has the older driver again.
pub fn carry_reported(from: &Path, to: &Path) {
    let _ = match reported_version(from) {
        Some(version) => record_reported(to, &version),
        None => forget_reported(to),
    };
}

/// Forgets what the machine reported: its disk is no longer the one that reported it.
pub fn forget_reported(machine_folder: &Path) -> Result<(), String> {
    match fs::remove_file(machine_folder.join(REPORTED_FILE)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("Cannot forget the driver's version: {error}"))
        }
        _ => Ok(()),
    }
}

pub fn state(support: &Path, machine_folder: &Path) -> DriverState {
    // A request on the stick is the answer to an old or missing driver, and it goes in at this
    // very start. Saying "older" now offered an update that was then refused as already waiting,
    // and the machine was not started.
    if crate::driver_update::request::pending(machine_folder).is_some() {
        return DriverState::Unknown;
    }
    // Each guest has its own package and its own numbers: the machine is judged against its own.
    let info = state::load(machine_folder);
    let Some(released) = info.as_ref().and_then(|info| published_version(support, info.guest)) else {
        return DriverState::Unknown;
    };
    if let Some(reported) = reported_version(machine_folder) {
        return if newer(&released, &reported) {
            DriverState::Old { reported, released }
        } else {
            DriverState::Current
        };
    }
    // Nothing reported: a Windows install that did not get its driver in is missing it.
    match info {
        Some(info) if info.guest == Guest::Windows => {
            let driver = info.steps.iter().find(|s| s.step == Step::InstallDriver).map(|s| s.status);
            match driver {
                Some(StepStatus::Failed | StepStatus::Skipped) => DriverState::Missing { released },
                _ => DriverState::Unknown,
            }
        }
        _ => DriverState::Unknown,
    }
}

/// The state as JSON for the app: `state` is `unknown`, `current`, `old` or `missing`, with the
/// versions that are known.
pub fn answer(state: &DriverState) -> String {
    match state {
        DriverState::Unknown => json!({"state": "unknown"}),
        DriverState::Current => json!({"state": "current"}),
        DriverState::Old { reported, released } => {
            json!({"state": "old", "reported": reported, "released": released})
        }
        DriverState::Missing { released } => json!({"state": "missing", "released": released}),
    }
    .to_string()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ratchet_tests {
    use super::*;
    use crate::vmm::{VmmKind, VmmPreference, VmmRoutingContext};

    /// What an earlier app wrote into a Windows machine's folder. Nothing reads it any more.
    const LEGACY_MARKER: &str = "kosm-bus-ready";

    #[test]
    fn reporting_and_forgetting_a_version_touch_only_the_version_file() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let folder = dir.path();
        let files = || -> Vec<_> { fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name()).collect() };

        for version in ["0.3.200", "0.4.0", "1.0.0", "0.3.1"] {
            record_reported(folder, version).unwrap();
            assert_eq!(reported_version(folder).as_deref(), Some(version));
            assert_eq!(files(), [REPORTED_FILE]);
        }
        assert!(record_reported(folder, "newest").is_err());
        assert_eq!(reported_version(folder).as_deref(), Some("0.3.1"), "a refused version changes nothing");

        forget_reported(folder).unwrap();
        assert_eq!(reported_version(folder), None);
        assert!(files().is_empty());
        forget_reported(folder).unwrap();
    }

    #[test]
    fn a_legacy_kosm_bus_ready_file_is_left_alone_and_breaks_nothing() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let folder = machines.join("win11");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join(crate::store::MACHINE_FILE),
            json!({
                "name": "Windows 11", "kind": "windows", "cores": 4, "memory_mb": 4096,
                "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"
            })
            .to_string(),
        )
        .unwrap();
        let marker = folder.join(LEGACY_MARKER);
        fs::write(&marker, "1\n").unwrap();

        let routes = || {
            let machine = crate::store::find(&machines, "win11").unwrap();
            VmmRoutingContext { is_unsupported_arch: false, ..VmmRoutingContext::for_machine(&machine, true) }
                .resolve(VmmPreference::Auto)
        };
        assert_eq!(routes(), Ok(VmmKind::GuesthouseVmm));
        for version in ["0.4.0", "0.3.1"] {
            record_reported(&folder, version).unwrap();
            assert_eq!(reported_version(&folder).as_deref(), Some(version));
            assert_eq!(routes(), Ok(VmmKind::GuesthouseVmm));
        }
        forget_reported(&folder).unwrap();
        assert_eq!(routes(), Ok(VmmKind::GuesthouseVmm));
        assert_eq!(fs::read_to_string(&marker).unwrap(), "1\n");
    }
}
