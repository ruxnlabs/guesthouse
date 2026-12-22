//! Setting a machine to start from a drive of this PC, and back to its disk image. The image and all
//! that goes with it are never touched: what the drive's Windows needs of its own is in a folder for
//! that drive (see [`Machine::windows_folder`]), and stays there when the machine goes back.

use crate::agent::make_token;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::host_drives::{look_at_system_drive, system_drive::choose};
use crate::machine::{Machine, SystemDrive};
use crate::tasks::{State, status};
use crate::writable_copy::copy_writable;
use std::fs;

const SHUT_DOWN_FIRST: &str = "Shut the VM down first.";
/// Why a drive's Windows has none of what is made of a disk image.
const NO_IMAGE: &str = "as this machine starts from a drive of this PC and not from its disk image. Set it back to its image first";
/// What has to be done in that Windows before its first start here, which the app can't do for it.
pub const FIRST_STEPS: &str = "Before its first start here, start this PC from the drive, and in that Windows:\n\
     1. Run powercfg /hibernate off as administrator, which turns Fast Startup off too.\n\
     2. If BitLocker is on, have its recovery key at hand, as each start here asks for it.\n\
     3. Install Guesthouse Tools, and put the token below in C:\\ProgramData\\Guesthouse\\token.txt.\n\
     4. Shut it down, and start this PC from its own drive again.";

fn must_be_off(context: &Context, machine: &Machine) -> Result<()> {
    let now = status(context, machine);
    if now.state == State::Off && !now.busy { Ok(()) } else { Err(Failure::new(SHUT_DOWN_FIRST)) }
}

/// Refuses `what`, as "A snapshot can't be taken", for a machine that starts from a drive.
pub fn needs_image(machine: &Machine, what: &str) -> Result<()> {
    if machine.starts_from_drive() { Err(Failure(format!("{what}, {NO_IMAGE}."))) } else { Ok(()) }
}

/// Has the machine start from the drive `given`, by any path to it or its name.
pub fn use_drive(context: &Context, machine: &mut Machine, given: &str) -> Result<()> {
    must_be_off(context, machine)?;
    // What is wrong with the machine is said before anything about the drive.
    let system_drive = choose(context, machine, given)?;
    look_at_system_drive(context, &system_drive)?;
    save_with(context, machine, Some(system_drive))
}

/// Has the machine start from its disk image again.
pub fn use_image(context: &Context, machine: &mut Machine) -> Result<()> {
    must_be_off(context, machine)?;
    save_with(context, machine, None)
}

/// Saves the machine with this drive, or leaves it as it was.
fn save_with(context: &Context, machine: &mut Machine, drive: Option<SystemDrive>) -> Result<()> {
    let before = std::mem::replace(&mut machine.system_drive, drive);
    let saved = machine.save(context).and_then(|()| prepare(context, machine));
    if saved.is_err() {
        machine.system_drive = before;
        let _ = machine.save(context);
    }
    saved
}

/// Makes what a start from the drive needs beside it, where it isn't there yet: firmware settings with
/// nothing in them, and the token its Windows is to be given.
pub fn prepare(context: &Context, machine: &Machine) -> Result<()> {
    if !machine.starts_from_drive() {
        return Ok(());
    }
    fs::create_dir_all(machine.windows_folder(context))?;
    make_token(context, machine)?;
    let firmware = machine.drive_firmware(context);
    if !firmware.exists() {
        copy_writable(&context.paths.firmware.vars, &firmware)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_drives::system_drive::tests::{DRIVE, TABLE, chosen, pc_with_windows};
    use crate::machine::load;
    use crate::processes::stand_in::fake_process;
    use crate::testing::Scratch;

    fn saved(context: &Context) -> Machine {
        let machine = Machine { tpm: true, ..Machine::new("win", "Win", "/d.qcow2", "/v.fd") };
        machine.save(context).unwrap();
        machine
    }

    #[test]
    fn a_machine_goes_to_a_drive_and_back_with_nothing_of_its_image_changed() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let before = saved(&context);
        let mut machine = before.clone();
        use_drive(&context, &mut machine, &scratch.path("dev/nvme7n1").display().to_string()).unwrap();
        assert_eq!(machine.system_drive, chosen());
        assert_eq!(load(&context, "win").unwrap(), machine);
        let own = machine.windows_folder(&context);
        assert_eq!(fs::read_to_string(own.join("vars.fd")).unwrap(), "blank firmware settings");
        let token = fs::read_to_string(machine.token_file(&context)).unwrap();
        assert!(!before.token_file(&context).exists(), "the image's Windows keeps its own");
        fs::write(own.join("vars.fd"), "what Windows wrote").unwrap();

        use_image(&context, &mut machine).unwrap();
        assert_eq!(load(&context, "win").unwrap(), before);
        // The same drive again: its Windows still has its token, and its firmware settings.
        use_drive(&context, &mut machine, DRIVE).unwrap();
        assert_eq!(fs::read_to_string(machine.token_file(&context)).unwrap(), token);
        assert_eq!(fs::read_to_string(own.join("vars.fd")).unwrap(), "what Windows wrote");
    }

    #[test]
    fn a_drive_that_is_refused_changes_nothing() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let before = saved(&context);
        let mut machine = before.clone();
        assert!(use_drive(&context, &mut machine, "gone").is_err());
        machine.throwaway = true;
        let said = use_drive(&context, &mut machine, DRIVE).unwrap_err().0;
        assert!(said.contains("throwaway"), "{said}");
        assert_eq!(machine.system_drive, None);
        assert!(!machine.folder(&context).join("system-drive").exists());
    }

    #[test]
    fn a_running_machine_is_shut_down_first() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let mut machine = saved(&context);
        let qemu = context.paths.qemu.display().to_string();
        let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
        fake_process(
            &context,
            40,
            &[&qemu, "-qmp", &socket, "-drive", "file=/d.qcow2,format=qcow2"],
            &[],
            "",
        );
        assert_eq!(use_drive(&context, &mut machine, DRIVE), Err(Failure::new(SHUT_DOWN_FIRST)));
        assert_eq!(use_image(&context, &mut machine), Err(Failure::new(SHUT_DOWN_FIRST)));
        assert_eq!(machine.system_drive, None);
    }

    #[test]
    fn what_a_start_needs_is_made_again_if_it_is_gone() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let mut machine = saved(&context);
        use_drive(&context, &mut machine, DRIVE).unwrap();
        fs::remove_dir_all(machine.folder(&context).join("system-drive")).unwrap();
        prepare(&context, &machine).unwrap();
        assert!(machine.drive_firmware(&context).is_file() && machine.token_file(&context).is_file());
        assert!(machine.drive_firmware(&context).to_string_lossy().contains(TABLE));
    }

    #[test]
    fn what_needs_an_image_is_refused_in_words() {
        let mut machine = Machine::new("win", "Win", "/d", "/v");
        assert_eq!(needs_image(&machine, "It can't be exported"), Ok(()));
        machine.system_drive = chosen();
        let said = needs_image(&machine, "It can't be exported").unwrap_err().0;
        assert!(said.starts_with("It can't be exported, as this machine starts from a drive"), "{said}");
    }
}
