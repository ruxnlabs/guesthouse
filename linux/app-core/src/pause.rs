//! Pause and continue of a running machine, with the Mac host's names and rules
//! (`mac/host/src/agent/pause.rs`). Pause is QMP `stop`: the guest's processors stand, QEMU flushes
//! the disks, and its memory, QEMU and the daemon stay as they are. A guest the daemon serves then has
//! its daemon parked, so none of its deadlines runs out on the host's clock ([`parks_daemon`],
//! [`crate::parking`]). Continue unparks it, sends `cont`, and then the guest's clock is set, as its
//! wall clock is behind by the length of the hold. The task's side is in `actions::pause`; here is
//! what every program asks of it.
//!
//! - What QEMU, the note and the daemon say are brought back in line by the app's look
//!   ([`reconcile`]).
//! - A machine is paused on purpose when its slot's notes hold [`NOTE_FILE`] naming it. The note is
//!   written before `stop` and taken away when QEMU refuses, so a QEMU held without one was left
//!   paused by something else, and the app resumes it as it always has ([`left_paused`]).
//! - The note is the app's own, in the notes folder beside the run folder, as the run folder is the
//!   jailed programs' to write in. A start takes it away.
//! - Pause has been tried on a machine with no GPU, a macOS guest, and a GPU machine on an AMD or
//!   NVIDIA card, with QEMU and with the native backend. A machine on any other maker's card is refused ([`refusal`]); [`TESTED_ON`] is the
//!   one place a maker is added.
use crate::context::Context;
use crate::gpu_maker::GpuMaker;
use crate::machine::Machine;
use crate::tasks::{State, Status, is_paused};
use guesthouse_daemon::slot::Slot;
use std::fs;
use std::path::PathBuf;

/// The note that a machine was paused on purpose, in its slot's notes folder. It holds the
/// machine's id, as a slot is any machine's, and then [`FOR_SLEEP`] on a line of its own if the PC's
/// sleep paused it and not the user.
pub const NOTE_FILE: &str = "guesthouse-paused";
const FOR_SLEEP: &str = "sleep";
/// What anything that needs the guest says of a paused machine, rather than waiting on it.
pub const PAUSED: &str = "The machine is paused. Continue it first.";
/// The makers whose cards a GPU machine has been paused and continued on. One is added here once
/// that has been seen working on a real PC.
pub const TESTED_ON: [GpuMaker; 2] = [GpuMaker::Amd, GpuMaker::Nvidia];

/// Refuses what needs the guest of a machine in this state, if it is paused, rather than wait on it.
pub fn refuse(state: State) -> crate::Result<()> {
    if state == State::Paused { Err(crate::Failure::new(PAUSED)) } else { Ok(()) }
}

fn note_file(context: &Context, slot: Option<Slot>) -> PathBuf {
    context.notes_folder(slot).join(NOTE_FILE)
}

/// Whether this machine was paused on purpose in this slot, or in this process's own.
pub fn on_purpose(context: &Context, machine: &Machine, slot: Option<Slot>) -> bool {
    noted(context, machine, slot)
        || crate::vm_control::disk_full::message(context, machine, slot, None).is_some()
}

/// Lets a machine go on that was `seen` waiting for room on the host's disk under a task, such as its install,
/// start or stop, which goes on with it ([`Status::waits_under_a_task`]). Says whether that VM still waited.
pub fn go_on_from_full_disk(context: &Context, machine: &Machine, seen: &Status) -> crate::Result<bool> {
    let (Some(slot), Some(vm)) = (seen.slot, seen.qemu) else { return Ok(false) };
    crate::vm_control::disk_full::go_on(context, machine, crate::slots::number(slot), vm)
}

pub(crate) fn noted(context: &Context, machine: &Machine, slot: Option<Slot>) -> bool {
    let noted = fs::read_to_string(note_file(context, slot)).unwrap_or_default();
    noted.lines().next().is_some_and(|id| id.trim() == machine.id)
}

/// Whether that was for the PC's sleep, so that its wake may continue it. A pause of the user's never is,
/// whenever it came.
pub fn for_sleep(context: &Context, machine: &Machine, slot: Option<Slot>) -> bool {
    let noted = fs::read_to_string(note_file(context, slot)).unwrap_or_default();
    noted.lines().nth(1) == Some(FOR_SLEEP)
        && noted.lines().next().is_some_and(|id| id.trim() == machine.id)
        && crate::vm_control::disk_full::message(context, machine, slot, None).is_none()
}

/// Notes that the machine in this process's slot is being paused on purpose.
pub fn write_note(context: &Context, machine: &Machine) -> std::io::Result<()> {
    crate::context::make_private_folder(&context.notes_folder(None))?;
    fs::write(note_file(context, None), &machine.id)
}

/// The same for the PC's sleep.
pub fn write_sleep_note(context: &Context, machine: &Machine) -> std::io::Result<()> {
    crate::context::make_private_folder(&context.notes_folder(None))?;
    fs::write(note_file(context, None), format!("{}\n{FOR_SLEEP}\n", machine.id))
}

/// Takes the note away from this process's slot, if there is one.
pub fn remove_note(context: &Context) -> std::io::Result<()> {
    remove_note_in(context, None)
}

/// Takes the note away from this slot, if there is one.
pub fn remove_note_in(context: &Context, slot: Option<Slot>) -> std::io::Result<()> {
    match fs::remove_file(note_file(context, slot)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Whether a daemon serves this machine's guest, and is parked while it is paused. Only a Windows
/// guest's GPU is the daemon's (`Boot::Gpu`): a machine with no GPU, a macOS or Android guest, and a
/// Linux guest on the forwarded GPU or a card of its own have none.
pub fn parks_daemon(machine: &Machine) -> bool {
    machine.has_gpu()
}

/// Whether QEMU in this slot holds the machine without its being paused on purpose: as a stop it
/// asked for itself, or something else did. Only such a machine is resumed by the app.
pub fn left_paused(context: &Context, machine: &Machine, slot: Option<Slot>) -> bool {
    context.run_state(slot).is_some_and(|state| is_paused(&state)) && !on_purpose(context, machine, slot)
}

/// The GPU maker attached to a currently running Linux VM, read from its live process arguments
/// rather than probing on-disk binaries or workers that may have changed since the VM booted.
fn running_linux_gpu_maker(
    context: &Context,
    machine: &Machine,
    words: &[Vec<u8>],
) -> Option<Result<GpuMaker, ()>> {
    let has_word = |needle: &[u8]| words.iter().any(|word| word == needle);
    let has_prefix = |prefix: &[u8]| words.iter().any(|word| word.starts_with(prefix));
    let has_sub =
        |needle: &[u8]| words.iter().any(|word| word.windows(needle.len()).any(|chunk| chunk == needle));
    if has_sub(b"virtio-vga-gl") || has_word(b"--virgl-sock") || has_prefix(b"--virgl-sock=") {
        let told_intel = words.iter().any(|word| {
            word.windows(b"opt/guesthouse/gpu-maker".len()).any(|chunk| chunk == b"opt/guesthouse/gpu-maker")
                && word.windows(b"intel".len()).any(|chunk| chunk == b"intel")
        });
        if told_intel {
            return Some(Ok(GpuMaker::Intel));
        }
        return Some(match machine.amd_card() {
            Some(pci) => Ok(crate::linux::amd::linux_card(context, pci)
                .map(|(maker, _)| maker)
                .unwrap_or_else(|| crate::linux::amd::linux_maker(context, pci))),
            None => Err(()),
        });
    }
    if has_prefix(b"nvfwd,")
        || has_word(b"nvfwd")
        || has_word(b"--nvfwd-sock")
        || has_prefix(b"--nvfwd-sock=")
    {
        return Some(Ok(GpuMaker::Nvidia));
    }
    None
}

/// The maker of the card this machine's GPU runs on, if it has one. `Err` for one whose card can't
/// be found now.
fn card_maker(context: &Context, machine: &Machine) -> Option<Result<GpuMaker, ()>> {
    if machine.macos() {
        // Tried, whatever card it draws on.
        return None;
    }
    if machine.android() {
        return Some(
            crate::actions::android_card_of(context, machine).map(|card| card.maker).map_err(|_| ()),
        );
    }
    if machine.has_gpu() {
        return machine.windows_maker().map(Ok);
    }
    if let Some((_, running)) = crate::processes::running_machine(context, machine) {
        return running_linux_gpu_maker(context, machine, &running.words);
    }
    if machine.wants_forwarded_gpu() || machine.own_linux_gpu() {
        let native = crate::vmm_backend::find_native_vmm_binaries(&context.paths);
        let runs_on = if crate::vmm_backend::runs_native(machine) {
            crate::linux::gpu_choice::RunsOn::Native(native.as_ref())
        } else {
            crate::linux::gpu_choice::RunsOn::Qemu(&context.paths.qemu)
        };
        return match crate::linux::gpu_choice::linux_gpu(context, machine, runs_on) {
            crate::linux::gpu_choice::LinuxGpu::Off { .. } => None,
            crate::linux::gpu_choice::LinuxGpu::Nvidia(_) => Some(Ok(GpuMaker::Nvidia)),
            crate::linux::gpu_choice::LinuxGpu::Render { maker, .. } => Some(Ok(maker)),
        };
    }
    None
}

/// Why this machine can't be paused, if it can't: it is being installed, or its card's maker is not
/// one pause has been tried on.
pub fn refusal(context: &Context, machine: &Machine) -> Option<String> {
    if machine.installing {
        return Some("The machine is being installed, so it can't be paused.".to_owned());
    }
    match card_maker(context, machine)? {
        Ok(maker) if TESTED_ON.contains(&maker) => None,
        Ok(maker) => Some(format!("Pause has not been tested on {} cards yet.", maker.name())),
        Err(()) => Some("Pause has not been tested on this machine's card yet.".to_owned()),
    }
}

mod reconcile;
pub mod settings;
pub use reconcile::{Reconciled, reconcile};
pub use settings::{
    DEFAULT_IDLE_MINUTES, IdleAction, MAX_IDLE_MINUTES, MIN_IDLE_MINUTES, OnClose, PauseSettings,
    apply_on_close, continue_after_sleep, pause_for_sleep, read_settings, write_settings,
};

#[cfg(test)]
mod tests;
