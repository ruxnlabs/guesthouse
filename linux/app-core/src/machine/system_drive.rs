//! The drive of this PC a Windows machine starts from in place of its disk image, as its settings have
//! it. The image and all that goes with it stay as they are, for when the machine is set back to it.

use super::drive::is_plain_name;
use super::{Drive, Kind, Machine, NOT_A_DRIVE_NAME};
use crate::context::Context;
use crate::gpu_maker::GpuMaker;
use crate::host_drives::partitions::guid_bytes;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// In the machine's folder, a folder for each drive it was set to start from, by the drive's table. Each
/// has what belongs to that drive's Windows and not to the image's: its firmware settings, its agent's
/// token, and what Guesthouse noted of it. It stays when the machine is set back to its image, so the
/// drive can be chosen again and its Windows still knows its token.
pub const DRIVES_FOLDER: &str = "system-drive";
const DRIVE_FIRMWARE_FILE: &str = "vars.fd";
const FOR_WINDOWS: &str = "Only an installed Windows machine can start from a drive of this PC.";
/// AMD's and Intel's drivers are installed in Windows, where NVIDIA's are only files in a folder that
/// nothing but a virtual machine reads.
const FOR_NVIDIA: &str = "Only a machine on an NVIDIA card can start from a drive of this PC. Another maker's \
                          driver would have to be installed in that Windows, which also starts this PC.";
const NOT_THROWAWAY: &str =
    "A throwaway machine can't start from a drive of this PC, as what a run writes to the drive stays.";
const NO_TABLE: &str = "The drive to start from needs the GUID of its partition table with its name.";

/// A whole drive, by what stays with it from one boot of the PC to the next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemDrive {
    /// Its name under `/dev/disk/by-id`.
    pub id: String,
    /// The GUID of its partition table when it was chosen. Some docks and copied drives share a name,
    /// so a start goes on only with the drive that has this table.
    pub table: String,
}

impl SystemDrive {
    /// It as a drive a machine has, which is always the whole of it.
    pub fn drive(&self) -> Drive {
        Drive::new(self.id.clone())
    }
}

impl Machine {
    pub fn starts_from_drive(&self) -> bool {
        self.system_drive.is_some()
    }

    /// Every drive of this PC the machine has: the one it starts from first, then those beside it.
    pub fn every_drive(&self) -> Vec<Drive> {
        self.system_drive.iter().map(SystemDrive::drive).chain(self.drives.iter().cloned()).collect()
    }

    /// Where what belongs to the Windows this machine starts now is kept: the machine's folder for its
    /// image's, and a folder of its own for a drive's.
    pub fn windows_folder(&self, context: &Context) -> PathBuf {
        let folder = self.folder(context);
        match &self.system_drive {
            Some(system) => folder.join(DRIVES_FOLDER).join(&system.table),
            None => folder,
        }
    }

    /// The firmware settings a start from the drive has. The image's Windows keeps its own.
    pub fn drive_firmware(&self, context: &Context) -> PathBuf {
        self.windows_folder(context).join(DRIVE_FIRMWARE_FILE)
    }

    /// What is wrong with starting from a drive with these settings, whatever the host has.
    pub(super) fn system_drive_problems(&self) -> Vec<String> {
        let Some(system) = &self.system_drive else { return Vec::new() };
        let mut found = Vec::new();
        if self.kind != Kind::Windows || self.installing {
            found.push(FOR_WINDOWS.to_owned());
        } else if self.windows_maker() != Some(GpuMaker::Nvidia) {
            found.push(FOR_NVIDIA.to_owned());
        }
        if self.throwaway {
            found.push(NOT_THROWAWAY.to_owned());
        }
        if !is_plain_name(&system.id) {
            found.push(NOT_A_DRIVE_NAME.to_owned());
        } else if self.drives.iter().any(|drive| drive.id == system.id) {
            found.push(format!(
                "This machine starts from the drive {}, so it can't have it beside its disk too.",
                system.id
            ));
        }
        // It's joined to a folder, and a GUID can't lead out of one.
        if guid_bytes(&system.table).is_none() {
            found.push(NO_TABLE.to_owned());
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{MACHINE_FILE, load};
    use crate::testing::{Scratch, scratch_context};
    use std::fs;

    const DRIVE: &str = "nvme-Samsung_SSD_970_S4EW";
    const TABLE: &str = "c4a1d5f2-0b7e-4c36-9b52-6a0f8d1e2c33";

    fn on_a_drive() -> Machine {
        let system_drive = Some(SystemDrive { id: DRIVE.into(), table: TABLE.into() });
        Machine { system_drive, ..Machine::new("win", "Win", "/d.qcow2", "/v.fd") }
    }

    fn first_problem(machine: &Machine) -> String {
        machine.problems(0).into_iter().next().unwrap_or_default()
    }

    #[test]
    fn it_is_saved_and_read_back_and_left_out_of_the_file_of_a_machine_without_it() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut machine = on_a_drive();
        machine.save(&context).unwrap();
        assert_eq!(load(&context, "win").unwrap(), machine);
        machine.system_drive = None;
        machine.save(&context).unwrap();
        let text = fs::read_to_string(machine.folder(&context).join(MACHINE_FILE)).unwrap();
        assert!(!text.contains("system_drive"), "{text}");
        assert_eq!(load(&context, "win").unwrap(), machine);
    }

    #[test]
    fn a_file_from_before_the_setting_starts_from_its_image() {
        let old: Machine =
            serde_json::from_str(r#"{"name": "Old", "disk": "/d.qcow2", "vars": "/v.fd"}"#).unwrap();
        assert!(!old.starts_from_drive());
        assert!(old.every_drive().is_empty());
    }

    #[test]
    fn only_an_installed_windows_on_an_nvidia_card_starts_from_a_drive() {
        assert_eq!(on_a_drive().problems(0), Vec::<String>::new());
        assert_eq!(first_problem(&Machine { installing: true, ..on_a_drive() }), FOR_WINDOWS);
        for kind in [Kind::Plain, Kind::Linux] {
            assert_eq!(first_problem(&Machine { kind, ..on_a_drive() }), FOR_WINDOWS);
        }
        for maker in [GpuMaker::Amd, GpuMaker::Intel] {
            let mut machine = on_a_drive();
            machine.use_windows_card(maker, "0000:03:00.0");
            assert_eq!(first_problem(&machine), FOR_NVIDIA);
        }
    }

    #[test]
    fn a_throwaway_and_a_drive_it_has_twice_are_refused() {
        assert_eq!(first_problem(&Machine { throwaway: true, ..on_a_drive() }), NOT_THROWAWAY);
        let twice = Machine { drives: vec![Drive::new(DRIVE)], ..on_a_drive() };
        assert!(first_problem(&twice).contains("can't have it beside its disk too"));
    }

    #[test]
    fn a_name_that_leads_elsewhere_and_a_missing_table_are_refused() {
        for id in ["", "..", "../../sda", "/dev/sda"] {
            let system_drive = Some(SystemDrive { id: id.into(), table: TABLE.into() });
            assert_eq!(first_problem(&Machine { system_drive, ..on_a_drive() }), NOT_A_DRIVE_NAME);
        }
        for table in ["", "..", "1a2b3c4d", "../../../../../../../../x"] {
            let system_drive = Some(SystemDrive { id: DRIVE.into(), table: table.into() });
            assert_eq!(first_problem(&Machine { system_drive, ..on_a_drive() }), NO_TABLE);
        }
    }

    #[test]
    fn the_drives_windows_has_a_folder_of_its_own() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = on_a_drive();
        let own = machine.folder(&context).join(DRIVES_FOLDER).join(TABLE);
        assert_eq!(machine.windows_folder(&context), own);
        assert_eq!(machine.token_file(&context), own.join("guest.token"), "a token of its own");
        let image = Machine { system_drive: None, ..machine.clone() };
        assert_eq!(image.windows_folder(&context), image.folder(&context));
        assert_eq!(image.token_file(&context), image.folder(&context).join("guest.token"));
        assert_eq!(machine.every_drive(), [Drive::new(DRIVE)]);
    }
}
