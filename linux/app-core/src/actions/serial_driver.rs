//! virtio-win's serial driver in a Windows guest, which the agent's own port needs. A guest installed
//! since the port came gets it from its install disc. One installed before gets it here, through the
//! agent on QEMU's network, at a start, before the agent is handed over to its service, whose agent
//! takes the port at once (`guest_tools.rs`). What the guest says goes to the log, and the start goes
//! on whatever it says.

use super::Task;
use crate::agent::guest_script;
use crate::failure::Result;
use crate::log::write_log;
use crate::text::base64_encode;
use std::fs;
use std::path::Path;

/// The driver's files, as the program folder and the install disc keep them, and virtio-win's
/// licence, which goes with them.
pub(super) const DRIVER_FILES: [&str; 4] = ["vioser.inf", "vioser.sys", "vioser.cat", DRIVER_LICENCE];
/// virtio-win's licence, which goes into the guest with each of its drivers.
pub(super) const DRIVER_LICENCE: &str = "virtio-win_license.txt";
/// Where the install disc has them, under the name the program folder keeps them by.
pub(super) const DRIVER_ON_DISC: &str = "windows-serial-driver";
const SCRIPT: &str = "serial-driver.ps1";
/// What the script says of a guest whose serial device has no driver, when it was sent none.
const NEEDED: &str = "needs the serial driver";
/// Looking is quick. pnputil puts the driver on the device as well, which takes a few seconds more.
const LOOK_SECONDS: u64 = 30;
const INSTALL_SECONDS: u64 = 120;
/// The most of what the guest says that goes into the log.
const MOST_SAID: usize = 400;

/// Puts the driver in a guest whose serial device has none, when this program folder has it.
pub(super) fn keep_serial_driver(task: &Task) {
    let said = match look_and_install(task) {
        Ok(said) => said,
        Err(failure) => failure.0,
    };
    let said: String =
        said.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MOST_SAID).collect();
    let _ = write_log(task.context, &format!("{}: {said}", task.machine.id));
}

fn look_and_install(task: &Task) -> Result<String> {
    let script = guest_script(task.context, SCRIPT)?;
    let said = task.ask_guest(&script, LOOK_SECONDS);
    if said.trim() != NEEDED {
        return Ok(said);
    }
    let folder = task.context.paths.serial_driver();
    if !has_driver(&folder) {
        return Ok(format!("{NEEDED}, which this program folder does not have"));
    }
    let mut files = String::from("$driverFiles = @{\n");
    for name in DRIVER_FILES {
        files += &format!("    '{name}' = '{}'\n", base64_encode(&fs::read(folder.join(name))?));
    }
    Ok(task.ask_guest(&format!("{files}}}\n{script}"), INSTALL_SECONDS))
}

/// Whether `folder` has every one of the driver's files.
pub(super) fn has_driver(folder: &Path) -> bool {
    DRIVER_FILES.iter().all(|name| folder.join(name).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::tests::{machine, plain_task_context};
    use crate::agent::stand_in::ScriptedAgent;
    use crate::testing::Scratch;
    use crate::text::base64_decode;
    use crate::vm_host::stand_in::RecordingHost;
    use std::sync::Arc;

    /// Asks with the guest answering so, and says what the guest was asked and what the log says.
    fn kept(scratch: &Scratch, answers: &[&str]) -> (Vec<String>, String) {
        let mut context = plain_task_context(scratch);
        scratch.write("program/guest/serial-driver.ps1", "look");
        let agent = Arc::new(ScriptedAgent::answering(answers));
        context.agent = agent.clone();
        let vm = machine(&context);
        crate::agent::make_token(&context, &vm).unwrap();
        let host = RecordingHost::default();
        let task = Task::new(&context, &host, "start", vm);
        keep_serial_driver(&task);
        let asked = agent.requests.lock().unwrap().iter().map(|request| request.2.clone()).collect();
        (asked, fs::read_to_string(context.paths.log_file()).unwrap_or_default())
    }

    fn with_driver(scratch: &Scratch) {
        for name in DRIVER_FILES {
            scratch.write(&format!("program/windows-serial-driver/{name}"), format!("{name} itself"));
        }
    }

    #[test]
    fn a_guest_with_the_driver_or_without_the_port_is_only_asked() {
        let scratch = Scratch::new();
        with_driver(&scratch);
        let (asked, log) = kept(&scratch, &["serial driver in\r\n"]);
        assert_eq!(asked, ["look"]);
        assert!(log.contains(": serial driver in"), "{log}");
        let (asked, _) = kept(&scratch, &["no serial device\r\n"]);
        assert_eq!(asked, ["look"]);
    }

    #[test]
    fn a_guest_that_needs_the_driver_is_sent_every_file() {
        let scratch = Scratch::new();
        with_driver(&scratch);
        let (asked, log) = kept(&scratch, &["needs the serial driver\r\n", "serial driver installed\r\n"]);
        assert_eq!(asked.len(), 2);
        let sent = asked[1].strip_suffix("}\nlook").unwrap().strip_prefix("$driverFiles = @{\n").unwrap();
        let files: Vec<(String, Vec<u8>)> = sent
            .lines()
            .map(|line| {
                let (name, data) = line.trim().split_once(" = ").unwrap();
                (name.trim_matches('\'').to_owned(), base64_decode(data.trim_matches('\'')).unwrap())
            })
            .collect();
        let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, DRIVER_FILES);
        assert!(files.iter().all(|(name, data)| *data == format!("{name} itself").into_bytes()));
        assert!(log.contains(": serial driver installed"), "{log}");
    }

    /// Setup finds the driver on the disc where the disc has it, and keeps it where a start does.
    #[test]
    fn setup_and_a_start_put_the_driver_in_the_same_place() {
        let guest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guest/windows");
        let setup = fs::read_to_string(guest.join("setup.ps1")).unwrap();
        let script = fs::read_to_string(guest.join(SCRIPT)).unwrap();
        assert!(setup.contains(&format!("Join-Path $PSScriptRoot '{DRIVER_ON_DISC}'")));
        assert!(setup.contains("$data = Join-Path $env:ProgramData 'Guesthouse'"));
        assert!(setup.contains("$serialFolder = Join-Path $data 'serial-driver'"));
        assert!(script.contains("C:\\ProgramData\\Guesthouse\\serial-driver"));
        for text in [&setup, &script] {
            assert!(text.contains("/add-driver") && text.contains("vioser.inf") && text.contains("/install"));
        }
        assert!(script.contains(&format!("'{NEEDED}'")));
    }

    #[test]
    fn a_program_folder_without_the_driver_says_so_and_sends_nothing() {
        let scratch = Scratch::new();
        let (asked, log) = kept(&scratch, &["needs the serial driver\r\n"]);
        assert_eq!(asked, ["look"]);
        assert!(log.contains("which this program folder does not have"), "{log}");
    }
}
