//! Puts virtio-win's serial driver (vioser) in a Windows guest. `guesthouse-vm exec`, `cp` and `ruxn-mcp`
//! reach the guest's agent on a virtio serial port, and Windows has no driver of its own for one. A new
//! install gets it from its install disc. Any other gets it here, through the agent on the network, at its
//! next start: Windows puts it on the controller at once, so nothing has to start again.
//!
//! A guest without it goes on as before, as its commands then go over the network too. So whatever goes
//! wrong is logged and the start goes on, and the next one tries again.

use super::Task;
use super::virtio_disk::DRIVER_LICENCE;
use crate::agent::guest_script;
use crate::context::Context;
use crate::failure::Result;
use crate::log::write_log;
use crate::machine::Kind;
use crate::text::base64_encode;
use std::fs;
use std::path::{Path, PathBuf};

const SCRIPT: &str = "virtio-serial.ps1";
/// The driver's files as the program folder keeps them, with virtio-win's licence.
pub(super) const DRIVER_FILES: [&str; 4] = ["vioser.inf", "vioser.sys", "vioser.cat", DRIVER_LICENCE];
/// The folder that has them on the install disc, which `setup.ps1` takes them from.
pub(super) const ON_DISC: &str = "windows-serial-driver";
/// What the script says once the controller has the driver.
const UP: &str = "serial up";
/// What it says of a controller without one, when it was sent none.
const NEEDED: &str = "needs the serial driver";
const LOOK_SECONDS: u64 = 30;
const INSTALL_SECONDS: u64 = 120;
const MOST_LOGGED_CHARS: usize = 400;

/// The folder with every one of the driver's files, if this program folder has them.
pub(super) fn driver_folder(context: &Context) -> Option<PathBuf> {
    let folder = context.paths.virtio_drivers();
    DRIVER_FILES.iter().all(|name| folder.join(name).is_file()).then_some(folder)
}

/// Puts the driver in a Windows whose controller has none, if this program folder has it. A Windows on a
/// drive of the PC keeps the drivers it has.
pub(super) fn keep_driver(task: &Task) {
    if task.machine.kind != Kind::Windows || task.machine.starts_from_drive() {
        return;
    }
    let Some(folder) = driver_folder(task.context) else { return };
    let said = match look_and_install(task, &folder) {
        Ok(None) => return,
        Ok(Some(said)) => said,
        Err(failure) => failure.0,
    };
    let said: String =
        said.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MOST_LOGGED_CHARS).collect();
    let line = match said.as_str() {
        UP => "virtio serial: Windows has the driver of the agent's port now".to_owned(),
        "" => "virtio serial: the agent did not answer".to_owned(),
        why => format!("virtio serial: Windows has no driver for the agent's port: {why}"),
    };
    // The start goes on without its line in the log.
    let _ = write_log(task.context, &line);
}

/// What the guest said, unless it had the driver already.
fn look_and_install(task: &Task, folder: &Path) -> Result<Option<String>> {
    let script = guest_script(task.context, SCRIPT)?;
    let said = task.ask_guest(&script, LOOK_SECONDS);
    match said.trim() {
        UP => return Ok(None),
        NEEDED => {}
        _ => return Ok(Some(said)),
    }
    let mut files = String::from("$driverFiles = @{\n");
    for name in DRIVER_FILES {
        files += &format!("    '{name}' = '{}'\n", base64_encode(&fs::read(folder.join(name))?));
    }
    Ok(Some(task.ask_guest(&format!("{files}}}\n{script}"), INSTALL_SECONDS)))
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

    /// Starts with a guest that answers so, and says what it was asked and what the log says.
    fn kept(scratch: &Scratch, answers: &[&str]) -> (Vec<String>, String) {
        let mut context = plain_task_context(scratch);
        scratch.write(&format!("program/guest/{SCRIPT}"), "look");
        let agent = Arc::new(ScriptedAgent::answering(answers));
        context.agent = agent.clone();
        let vm = machine(&context);
        crate::agent::make_token(&context, &vm).unwrap();
        let host = RecordingHost::default();
        keep_driver(&Task::new(&context, &host, "start", vm));
        let asked = agent.requests.lock().unwrap().iter().map(|request| request.2.clone()).collect();
        (asked, fs::read_to_string(context.paths.log_file()).unwrap_or_default())
    }

    fn with_driver(scratch: &Scratch) {
        for name in DRIVER_FILES {
            scratch.write(&format!("program/windows-virtio-drivers/{name}"), format!("{name} itself"));
        }
    }

    #[test]
    fn a_guest_with_the_driver_is_only_asked() {
        let scratch = Scratch::new();
        with_driver(&scratch);
        let (asked, log) = kept(&scratch, &["serial up\r\n"]);
        assert_eq!(asked, ["look"]);
        assert!(!log.contains("virtio serial"), "{log}");
    }

    #[test]
    fn a_guest_without_it_is_sent_every_file_once() {
        let scratch = Scratch::new();
        with_driver(&scratch);
        let (asked, log) = kept(&scratch, &["needs the serial driver\r\n", "serial up\r\n"]);
        assert_eq!(asked.len(), 2);
        let sent = asked[1].strip_prefix("$driverFiles = @{\n").unwrap().strip_suffix("}\nlook").unwrap();
        let mut names = Vec::new();
        for line in sent.lines() {
            let (name, data) = line.trim().split_once(" = ").unwrap();
            let name = name.trim_matches('\'');
            assert_eq!(base64_decode(data.trim_matches('\'')).unwrap(), format!("{name} itself").as_bytes());
            names.push(name);
        }
        assert_eq!(names, DRIVER_FILES);
        assert!(log.contains("has the driver of the agent's port now"), "{log}");
    }

    #[test]
    fn a_guest_that_does_not_take_it_is_only_logged() {
        let scratch = Scratch::new();
        with_driver(&scratch);
        let refused = "FAILED virtio serial: Windows did not put it on the controller\r\n";
        let (asked, log) = kept(&scratch, &["needs the serial driver\r\n", refused]);
        assert_eq!(asked.len(), 2);
        assert!(log.contains("no driver for the agent's port: FAILED virtio serial"), "{log}");
        let (asked, log) = kept(&scratch, &[""]);
        assert_eq!(asked, ["look"]);
        assert!(log.contains("virtio serial: the agent did not answer"), "{log}");
    }

    #[test]
    fn a_program_folder_that_lacks_a_file_asks_nothing() {
        let scratch = Scratch::new();
        with_driver(&scratch);
        fs::remove_file(scratch.path("program/windows-virtio-drivers/vioser.sys")).unwrap();
        assert!(kept(&scratch, &[]).0.is_empty());
    }

    /// The names each side goes by are the other's too.
    #[test]
    fn the_script_and_the_install_disc_use_these_names() {
        let guest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guest/windows");
        let script = fs::read_to_string(guest.join(SCRIPT)).unwrap();
        for said in [UP, NEEDED] {
            assert!(script.contains(&format!("'{said}'")), "{said}");
        }
        let setup = fs::read_to_string(guest.join("setup.ps1")).unwrap();
        assert!(setup.contains(&format!(r"'{ON_DISC}\{}'", DRIVER_FILES[0])));
    }
}
