//! What to say when a VM stops and nobody here asked it to. QEMU can go in many ways and the app isn't
//! its parent, so all it sees is a VM that's gone. A guest that shut itself down looks the same.

use crate::capped_log;
use crate::context::Context;
use crate::ending::{GUEST_SHUTDOWN, take_reason};
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::machine::Machine;
use crate::slots;
use crate::tasks::{TaskRecord, read_task, write_task};
use crate::vm_args::OUTPUT_FILE;
use std::fs;

/// A disk failure must neither skip the remaining helpers nor hide an earlier shutdown error.
pub(crate) fn with_cleanup<T>(result: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (result, cleanup) {
        (Err(first), Err(second)) => Err(Failure(format!("{first} {second}"))),
        (result, Ok(())) => result,
        (_, Err(why)) => Err(why),
    }
}

/// What this app does to stop a VM on purpose.
const STOPPING_ACTIONS: [&str; 3] = ["stop", "force", "install"];
const LAST_WORDS_LINES: usize = 3;
const STOPPED_BY_ITSELF: &str =
    "It stopped, and this app didn't stop it. Unless the guest shut itself down, the log has more.";

/// What `guesthouse-vmm` says as it ends (`log_exit` in `shared/vmm/src/machine/q35/reset.rs` and
/// `exit_code_for_outcome` in its `main.rs`). It has no monitor that would say it as QEMU's does, and its
/// exit status, 75 for a restart, goes to a parent that has long gone by then.
const NATIVE_POWER_OFF: &str = "guesthouse-vmm: VM stopped (guest power off)";
const NATIVE_RESTART: &str = "guesthouse-vmm: the guest restarts";
/// Around the names of what it gave up on (`watch` in `shared/vmm/src/storage/last_saves.rs`). It ends right
/// after that, whatever it has said of the end before.
const NATIVE_GAVE_UP: [&str; 2] = [
    "guesthouse-vmm: gave up on ",
    " s after the end was asked for. What the guest wrote there last may be missing",
];
pub(crate) const NOT_SAVED: &str = "The VM is off, but not everything could be saved, so what the guest \
     wrote last may be missing. Check that the drive its disks are on works before you start it again. \
     The log says what was not saved.";
const RESTART_FAILED: &str = "The guest restarted, and the VM could not start it again, so it is off. \
     Start it yourself. The log says what went wrong.";
pub(crate) const SETUP_STILL_RUNNING: &str = "Windows finished Setup but is still running. Its disk was \
     kept. Let Windows finish shutting down before starting the machine again.";

/// How a native VM ended, by its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeEnd {
    PoweredOff,
    /// Its disks, the firmware's variables or the TPM did not take what was to be saved.
    NotSaved,
    /// The guest restarts inside the running VMM, and one that ends for it could not do that.
    RestartFailed,
}

fn native_end(output: &str) -> Option<NativeEnd> {
    let [before, after] = NATIVE_GAVE_UP;
    let gave_up = |line: &str| line.starts_with(before) && line.trim_end().ends_with(after);
    if output.lines().any(|line| gave_up(line) || line.starts_with(crate::qcow2::LOST)) {
        return Some(NativeEnd::NotSaved);
    }
    output.lines().rev().find_map(|line| match line.trim_end() {
        NATIVE_POWER_OFF => Some(NativeEnd::PoweredOff),
        NATIVE_RESTART => Some(NativeEnd::RestartFailed),
        _ => None,
    })
}

/// What to say first of a VM that went while it was being started, if the end it says it had needs more
/// than its own words, which are only for whoever knows them.
pub(crate) fn failed_end(output: &str) -> Option<&'static str> {
    match native_end(output)? {
        NativeEnd::NotSaved => Some(NOT_SAVED),
        NativeEnd::RestartFailed => Some(RESTART_FAILED),
        NativeEnd::PoweredOff => None,
    }
}

/// Whether the last VM of this process's slot could not save everything. Then nothing starts by itself what
/// comes after it, nor changes where its disks are: that is the user's to do, once they have looked.
pub(crate) fn was_not_saved(context: &Context) -> bool {
    slot_end(context, context.slot.number(), None) == Some(NativeEnd::NotSaved)
}

/// Record the VMM's reason when handling the stop, never on a read-only status check.
fn slot_end(context: &Context, slot: u8, log_for: Option<&Machine>) -> Option<NativeEnd> {
    let output = output(context, slot);
    let end = native_end(&output);
    if end == Some(NativeEnd::NotSaved)
        && let Some(machine) = log_for
    {
        let _ = write_log(context, &format!("{} was not saved whole: {}", machine.id, last_words(&output)));
    }
    end
}

/// Refuses if the VM of this process's slot, which has just ended, could not save everything.
pub(crate) fn saved(context: &Context, machine: &Machine) -> Result<()> {
    if slot_end(context, context.slot.number(), Some(machine)) == Some(NativeEnd::NotSaved) {
        return Err(Failure::new(NOT_SAVED));
    }
    Ok(())
}

/// The serial marker is written before the installer shuts down. A forced stop can still interrupt it.
pub(crate) fn ubuntu_powered_off(context: &Context, machine: &Machine) -> Result<()> {
    match slot_end(context, context.slot.number(), Some(machine)) {
        Some(NativeEnd::PoweredOff) => Ok(()),
        Some(NativeEnd::NotSaved) => Err(Failure::new(NOT_SAVED)),
        _ => Err(Failure::new(
            "Ubuntu's installer stopped without confirming shutdown. Check the install log.",
        )),
    }
}

/// Setup passed its checks. Only a confirmed shutdown allows an automatic first start.
pub(crate) fn check_install_end(context: &Context, slot: u8, log_for: Option<&Machine>) -> Result<()> {
    let why = match slot_end(context, slot, log_for) {
        Some(NativeEnd::PoweredOff) => return Ok(()),
        Some(NativeEnd::NotSaved) => NOT_SAVED,
        Some(NativeEnd::RestartFailed) => RESTART_FAILED,
        None => "The native VM stopped without confirming that Windows shut down.",
    };
    Err(Failure(format!(
        "{why} The disk was kept. Windows may not start. If it doesn't, delete this machine \
         and install Windows again."
    )))
}

/// Windows Update can outlast the install task. Once the VM is off, even a first
/// look after reopening the app can tell how it ended from that slot's log.
pub(crate) fn late_install_end(
    context: &Context,
    slot: u8,
    task: &TaskRecord,
    log_for: Option<&Machine>,
) -> Option<String> {
    (task.action == "install" && task.error == SETUP_STILL_RUNNING)
        .then(|| check_install_end(context, slot, log_for).err().map(|why| why.0).unwrap_or_default())
}

fn output(context: &Context, slot: u8) -> String {
    let file = context.run_folder(Some(slots::number(slot))).join(OUTPUT_FILE);
    capped_log::settled(&file);
    String::from_utf8_lossy(&fs::read(file).unwrap_or_default()).into_owned()
}

fn last_words(text: &str) -> String {
    let lines: Vec<&str> = text.lines().rev().take(LAST_WORDS_LINES).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" ")
}

/// Notes why a VM that was running in `slot` has gone, if nobody here stopped it. It goes in the slot's
/// task record, so the machine's row says so until the next time it's started.
pub fn note_if_stopped_by_itself(context: &Context, machine: &Machine, slot: u8) {
    let number = Some(slots::number(slot));
    let mut task = read_task(context, number);
    if task.machine == machine.id && STOPPING_ACTIONS.contains(&task.action.as_str()) {
        // Taken all the same, so it can't be read as the reason for a later VM in this slot.
        take_reason(context, slot);
        if let Some(error) = late_install_end(context, slot, &task, Some(machine)) {
            task.error = error;
            let _ = write_task(context, number, &task);
        }
        return;
    }
    let Some(error) = said_for_a_stop(context, machine, slot) else { return };
    task.machine.clone_from(&machine.id);
    task.pid = 0;
    task.error = error.to_owned();
    let _ = write_task(context, number, &task);
}

/// What to tell the user about a VM in `slot` that went with nobody here stopping it, if anything.
/// The log gets a line either way. A guest that powered itself off, from its own menu or on its own,
/// is nothing gone wrong.
pub fn said_for_a_stop(context: &Context, machine: &Machine, slot: u8) -> Option<&'static str> {
    let output = output(context, slot);
    let native = native_end(&output);
    let reason = take_reason(context, slot);
    let failed = failed_end(&output);
    if failed.is_none()
        && (reason.as_deref() == Some(GUEST_SHUTDOWN) || native == Some(NativeEnd::PoweredOff))
    {
        let _ = write_log(context, &format!("{} was shut down from inside the guest.", machine.id));
        return None;
    }
    let words = last_words(&output);
    let _ = write_log(context, &format!("{} stopped by itself. QEMU's last words: {words}", machine.id));
    Some(failed.unwrap_or(STOPPED_BY_ITSELF))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tasks::task_path;
    use crate::testing::{Scratch, scratch_context};
    use serde_json::json;

    pub(crate) const GAVE_UP: &str = "guesthouse-vmm: gave up on NVMe disk 0, OVMF NVRAM 15 s after the end was \
         asked for. What the guest wrote there last may be missing";

    #[test]
    fn only_a_power_off_with_all_last_saves_finishes_a_native_install() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        context.make_run_folder(None).unwrap();
        let log = context.run_folder(None).join(OUTPUT_FILE);
        let check = || check_install_end(&context, context.slot.number(), Some(&machine()));
        assert!(check().is_err());
        fs::write(&log, NATIVE_RESTART).unwrap();
        assert!(check().unwrap_err().0.starts_with(RESTART_FAILED));
        fs::write(&log, format!("{NATIVE_POWER_OFF}\n{GAVE_UP}\n")).unwrap();
        assert!(check().unwrap_err().0.starts_with(NOT_SAVED));
        assert!(crate::log::read_log(&context).contains(GAVE_UP));
        fs::write(&log, NATIVE_POWER_OFF).unwrap();
        assert_eq!(check(), Ok(()));
    }

    /// The words are another program's, which this one is not built with.
    #[test]
    fn what_the_vmm_says_when_it_gives_up_is_what_is_looked_for() {
        let vmm = concat!(env!("CARGO_MANIFEST_DIR"), "/../../shared/vmm/src/storage/last_saves.rs");
        let vmm = fs::read_to_string(vmm).unwrap();
        let [before, after] = NATIVE_GAVE_UP;
        let (program, words) = before.split_once(' ').unwrap();
        assert!(vmm.contains(&format!("eprintln!(\"{program} {{why}}\")")));
        assert!(vmm.contains(&format!("\"{words}{{what}} {{}}{after}\"")));
        assert_eq!(native_end(GAVE_UP), Some(NativeEnd::NotSaved));
    }

    fn after_action(context: &Context, action: &str) {
        let file = task_path(context, Some(slots::number(1)));
        context.make_run_folder(Some(slots::number(1))).unwrap();
        let record = json!({"action": action, "machine": "vm", "pid": 0, "step": "", "error": ""});
        fs::write(file, record.to_string()).unwrap();
    }

    fn machine() -> Machine {
        Machine::new("vm", "My VM", "/d", "/v")
    }

    #[test]
    fn a_late_shutdown_after_setup_replaces_the_wait_message_with_the_vmm_result() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let slot = Some(slots::number(1));
        let machine = Machine { installing: false, netvsp: true, ..machine() };
        for (end, expected) in [(NATIVE_POWER_OFF, ""), (GAVE_UP, NOT_SAVED), ("", "without confirming")] {
            after_action(&context, "install");
            let mut task = read_task(&context, slot);
            task.error = SETUP_STILL_RUNNING.into();
            write_task(&context, slot, &task).unwrap();
            fs::write(context.run_folder(slot).join(OUTPUT_FILE), end).unwrap();
            let before = crate::log::read_log(&context);
            let shown = crate::tasks::status_looking(&context, &machine, None, false).error;
            assert_eq!(crate::log::read_log(&context), before);
            assert_eq!(read_task(&context, slot), task);
            if expected.is_empty() {
                assert!(shown.is_empty(), "{shown}");
            } else {
                assert!(shown.contains(expected) && shown.contains("Windows may not start"), "{shown}");
            }
            note_if_stopped_by_itself(&context, &machine, 1);
            assert_eq!(read_task(&context, slot).error, shown);
            assert_eq!(crate::tasks::status(&context, &machine).error, shown);
        }
        assert_eq!(crate::log::read_log(&context).matches(GAVE_UP).count(), 1);
    }

    #[test]
    fn a_vm_that_went_with_no_stop_says_so() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        after_action(&context, "start");
        let folder = context.run_folder(Some(slots::number(1)));
        fs::write(folder.join(OUTPUT_FILE), "first\nsecond\nthird\nfourth\n").unwrap();
        note_if_stopped_by_itself(&context, &machine(), 1);
        assert_eq!(read_task(&context, Some(slots::number(1))).error, STOPPED_BY_ITSELF);
        assert!(crate::log::read_log(&context).contains("second third fourth"));
    }

    #[test]
    fn a_guest_that_powered_itself_off_is_only_logged() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        after_action(&context, "start");
        let folder = context.run_folder(Some(slots::number(1)));
        fs::write(folder.join("ended-as"), GUEST_SHUTDOWN).unwrap();
        note_if_stopped_by_itself(&context, &machine(), 1);
        assert_eq!(read_task(&context, Some(slots::number(1))).error, "");
        assert!(crate::log::read_log(&context).contains("vm was shut down from inside the guest."));
        // The reason was for that VM. The next to go with no word from QEMU says so as before.
        note_if_stopped_by_itself(&context, &machine(), 1);
        assert_eq!(read_task(&context, Some(slots::number(1))).error, STOPPED_BY_ITSELF);
    }

    #[test]
    fn a_native_vm_s_own_last_line_tells_a_shutdown_from_a_restart_that_failed() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let folder = context.run_folder(Some(slots::number(1)));
        let up = "guesthouse-vmm: sandbox=applied unlink_rules=0\n\
                  guesthouse-vmm: VM restarted in place, #1 after 12 ms (port 0xcf9)\n";
        let stopped = "guesthouse-vmm: VM stopped (guest power off)\n";
        let (gave_up_last, gave_up_first) =
            (format!("{stopped}{GAVE_UP}\n"), format!("{GAVE_UP}\n{stopped}"));
        let in_the_guests_words = format!("[ovmf] {GAVE_UP}\n{stopped}");
        for (end, said) in [
            (stopped, ""),
            // What an exit with status 74 leaves behind, the two lines written by two threads.
            (&gave_up_last, NOT_SAVED),
            (&gave_up_first, NOT_SAVED),
            (&in_the_guests_words, ""),
            // What an exit with status 75 leaves behind.
            (
                "guesthouse-vmm: restart in place failed (port 0xcf9): SMRAM could not be reopened\n\
                 guesthouse-vmm: VM stopped (guest reset, to be started again)\n\
                 guesthouse-vmm: the guest restarts\n",
                RESTART_FAILED,
            ),
            (
                "guesthouse-vmm: VM stopped (triple fault)\nguesthouse-vmm: fatal VM exit: x\n",
                STOPPED_BY_ITSELF,
            ),
            ("guesthouse-vmm: VM stopped (quit requested)\n", STOPPED_BY_ITSELF),
            // Only whole lines count: a guest can have its own words in the output.
            ("[ovmf] guesthouse-vmm: VM stopped (guest power off)\n", STOPPED_BY_ITSELF),
            ("", STOPPED_BY_ITSELF),
        ] {
            after_action(&context, "start");
            fs::write(folder.join(OUTPUT_FILE), format!("{up}{end}")).unwrap();
            note_if_stopped_by_itself(&context, &machine(), 1);
            assert_eq!(read_task(&context, Some(slots::number(1))).error, said, "{end}");
        }
        assert!(crate::log::read_log(&context).contains("SMRAM could not be reopened"));
        assert_eq!(failed_end(NATIVE_RESTART), Some(RESTART_FAILED));
        assert_eq!(failed_end(NATIVE_POWER_OFF), None);
    }

    #[test]
    fn the_row_says_so_until_the_next_start() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        after_action(&context, "start");
        note_if_stopped_by_itself(&context, &machine(), 1);
        assert_eq!(crate::tasks::status(&context, &machine()).error, STOPPED_BY_ITSELF);
    }

    #[test]
    fn a_vm_the_app_stopped_says_nothing() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        for action in ["stop", "force", "install"] {
            after_action(&context, action);
            note_if_stopped_by_itself(&context, &machine(), 1);
            assert_eq!(read_task(&context, Some(slots::number(1))).error, "");
        }
    }
}
