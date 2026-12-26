//! Tasks as the app sees them: the small file each one writes, what is going on with a machine, and
//! starting one. Actions themselves are in [`crate::actions`].

use crate::auto_snapshot::{RestorePoint, restore_point};
use crate::context::{Context, SLOT_VARIABLE, make_private_folder};
use crate::daemon::detached;
use crate::display::{read_state, ring_in, screen_text};
use crate::failure::{Failure, Result};
use crate::gpu_identity::read_state as read_identity;
use crate::gpu_maker::GpuMaker;
use crate::jailing;
use crate::linux::amd::{amd_mode, fallback_reason, linux_maker};
use crate::linux::xe::{HELD_ON_VENUS, held_on_venus};
use crate::linux::{amd_says, guest_says};
use crate::log::open_for_appending;
use crate::machine::Machine;
use crate::process_stat::{self, Seen};
use crate::processes::{running_machine, running_slots, still_running};
use crate::render_cards::render_card;
use crate::settings::write_json;
use crate::setup::cards::{card_in_use_note, nvidia_card_note};
use crate::slots;
use crate::task_for::TaskFor;
use crate::tasks_slot::{
    SLOT_CLEAR_POLL, SLOT_CLEAR_WAIT, SlotChoice, SlotState, choose_free_slot, fixed_slot_text, slot_state,
    waits_for_clearing_slot,
};
use guesthouse_daemon::gpu_note::read_note;
use guesthouse_daemon::slot::Slot;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub use crate::tasks_slot::{NoSlot, free_slot, no_slot_reason, no_slot_text, slot_taken_text};

pub const TASK_PROGRAM: &str = "guesthouse-task";
const TASK_FILE: &str = "guesthouse-task.json";
const STILL_BUSY: &str = "Something else is still in progress.";
const TOO_LATE: &str = "It was no longer wanted once it could start.";
const QEMU_PAUSED_WORDS: [&str; 2] = ["paused", "debug"];
/// The tasks that set the guest's screen to the size in the machine's settings: the ones that end
/// with Windows' desktop up, and a change to the display's settings.
const SCREEN_TASKS: [&str; 6] =
    ["start", "restart", "install", "after_reboot", "install_display", "apply_display"];
const TASK_DIED: &str = "The task stopped before it finished. The log has more.";
/// How long [`launch`] waits under its lock for `/proc/PID/cmdline` to name the new task after
/// `spawn` returns, so a simultaneous launch cannot claim the same slot.
const LAUNCH_VISIBLE_WAIT: Duration = Duration::from_secs(2);
const LAUNCH_VISIBLE_POLL: Duration = Duration::from_millis(1);

/// Whether QEMU's word for the guest means it was left stopped.
pub fn is_paused(state: &str) -> bool {
    QEMU_PAUSED_WORDS.contains(&state)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub machine: String,
    /// Zero once it has finished, so a pid left here means it was killed and couldn't say so.
    #[serde(default)]
    pub pid: u32,
    /// When that process started, as the system counts it, if it's known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
    #[serde(default)]
    pub step: String,
    #[serde(default)]
    pub error: String,
    /// The task ended without doing what it was for, and `error` says why. Otherwise that is only a note.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
}

/// Where a machine stands. Every host's states are in `guesthouse_state_core`.
pub use guesthouse_state_core::linux_host::State;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    /// What is happening now.
    pub step: String,
    /// What went wrong last.
    pub error: String,
    /// The machine's last task failed, for what `error` says.
    pub failed: bool,
    /// A task for this machine is running.
    pub busy: bool,
    /// The running task's action, such as `start`, while there is one.
    pub action: String,
    /// The running task gives the guest's screen the size in the machine's settings, as a start does.
    pub sets_screen: bool,
    /// Which VM it is, if it's running or has a task.
    pub slot: Option<u8>,
    /// The machine waits for room on the host's disk, whatever task has it.
    pub holds_write: bool,
    /// The VM's QEMU, while it's running.
    pub qemu: Option<Seen>,
    /// What's really on the guest's screen, in words, while it's up.
    pub screen: String,
    /// Why the screen isn't what was asked for.
    pub display_problem: String,
    /// What stands in the way of the card maker's vendor ID, or when it comes.
    pub identity_note: String,
    /// The guest refused its new agent token and still shares the old one with another machine.
    pub token_note: String,
    /// What the running machine's jail is missing, if anything.
    pub jail_note: String,
    /// Which card a GPU machine runs on, on a PC with more than one NVIDIA card.
    pub card_note: String,
    /// What a running Linux guest last said about its GPU.
    pub guest_gpu: String,
    /// The running Linux guest said its desktop is on the plain screen this boot.
    pub plain_desktop: bool,
    /// The machine is off after a start that did not succeed, and Guesthouse took a snapshot before
    /// it. Going back to it is offered, never done by itself.
    pub restore_point: Option<RestorePoint>,
}

impl Status {
    /// The machine waits for room on the host's disk, and a task that has it waits for its guest. Such a machine
    /// is continued beside the task ([`crate::pause::go_on_from_full_disk`]). Any other task is let finish, as a
    /// pause would undo what a continue did meanwhile.
    pub fn waits_under_a_task(&self) -> bool {
        self.holds_write && matches!(self.state, State::Starting | State::Installing | State::Stopping)
    }
}

/// In the slot's notes folder, as Force off signals the pid it names.
pub fn task_path(context: &Context, slot: Option<Slot>) -> PathBuf {
    context.notes_folder(slot).join(TASK_FILE)
}

pub fn read_task(context: &Context, slot: Option<Slot>) -> TaskRecord {
    let text = fs::read_to_string(task_path(context, slot)).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn write_task(context: &Context, slot: Option<Slot>, record: &TaskRecord) -> Result<()> {
    write_json(&task_path(context, slot), record)
}

/// When the process with this pid started, for a task's record.
pub(crate) fn start_of(context: &Context, pid: u32) -> Option<u64> {
    Seen::now(context, pid).map(|seen| seen.started)
}

/// Whether the task in this record is running. `spawn` returns while the kernel is still loading the
/// task, and until that's done its name isn't there to find. So the process is known by when it started.
pub fn task_alive(context: &Context, record: &TaskRecord) -> bool {
    if record.started.is_some() {
        return start_of(context, record.pid) == record.started;
    }
    // A task of an older version doesn't say when it started, and has only its name.
    let file = context.processes.join(record.pid.to_string()).join("cmdline");
    let words = fs::read(file).unwrap_or_default();
    words.windows(TASK_PROGRAM.len()).any(|part| part == TASK_PROGRAM.as_bytes())
}

/// Whether the task with this pid still says it is working, in any slot. A task clears its pid when it
/// is done, and a start can go on watching a desktop after that: see [`crate::actions`].
pub fn still_working(context: &Context, pid: u32) -> bool {
    slots::all().any(|slot| read_task(context, Some(slot)).pid == pid)
}

/// Whether a task's process has really gone. `task_alive` can't say it of a record without a start time,
/// as the task's name may only not be there yet.
fn task_ended(context: &Context, record: &TaskRecord) -> bool {
    if record.started.is_some() {
        return !task_alive(context, record);
    }
    process_stat::has_ended(process_stat::read(context, record.pid).as_deref())
}

/// The slot this machine is running in or has a task in.
pub fn slot_of(context: &Context, machine: &Machine) -> Option<Slot> {
    running_machine(context, machine).map(|(number, _)| slots::number(number)).or_else(|| {
        slots::all().find(|slot| {
            let task = read_task(context, Some(*slot));
            task.machine == machine.id && task_alive(context, &task)
        })
    })
}

/// What a guest on an AMD card said of its GPU, which is also kept for its next start: see
/// [`amd_says::learn`]. Before it says anything, a machine on Venus says why it is.
fn amd_guest_gpu(context: &Context, machine: &Machine, run_folder: Option<&Path>, learn: bool) -> String {
    let mode = amd_mode(context, machine);
    match run_folder.and_then(amd_says::read) {
        Some(says) => {
            if learn {
                amd_says::learn(context, machine, mode, &says);
            }
            says.text(mode, linux_maker(context, &machine.amd_gpu))
        }
        None => fallback_reason(context, machine)
            .map(|reason| format!("The guest is on Venus, as native context failed: {reason}"))
            .or_else(|| held_on_venus(context, &machine.amd_gpu).then(|| HELD_ON_VENUS.to_owned()))
            .unwrap_or_default(),
    }
}

/// What is going on with a machine, and if its GPU has stopped, that comes first.
pub fn status(context: &Context, machine: &Machine) -> Status {
    status_since(context, machine, None)
}

/// The same, for a machine whose QEMU was seen in a slot at the last look. While that process is
/// going and has words the machine is running, whatever those words read as now.
pub fn status_since(context: &Context, machine: &Machine, before: Option<(u8, Seen)>) -> Status {
    status_looking(context, machine, before, true)
}

/// [`status_since`], and with `learn` false it writes nothing: what an AMD guest said of its GPU is
/// not kept for its next start (`amd_says::learn`). For a look that must leave the store as it is.
pub fn status_looking(
    context: &Context,
    machine: &Machine,
    before: Option<(u8, Seen)>,
    learn: bool,
) -> Status {
    status_with(context, machine, before, learn, None)
}

/// [`status`] for whoever knows which slot the machine's last task ran in: how it ended is told by that one,
/// whatever another task of the machine has said since, or is doing now.
pub(crate) fn status_after(context: &Context, machine: &Machine, slot: Slot) -> Status {
    status_with(context, machine, None, true, Some(slot))
}

fn status_with(
    context: &Context,
    machine: &Machine,
    before: Option<(u8, Seen)>,
    learn: bool,
    last: Option<Slot>,
) -> Status {
    let mut found = what_is_running(context, machine, before, last);
    if learn
        && found.state == State::Off
        && !found.busy
        && let Err(why) = crate::actions::clear_interrupted_setup(context, machine)
    {
        found.error = format!("{} {}", found.error, why.0).trim().to_owned();
    }
    let folder = found.slot.map(|number| context.run_folder(Some(slots::number(number))));
    if found.state == State::Running
        && let Some(note) = folder.as_ref().and_then(|folder| read_note(folder))
    {
        found.error = format!("{note} {}", found.error).trim_end().to_owned();
    }
    if found.state == State::Running && machine.amd_card().is_some() {
        // A guest on an AMD card shows its desktop on QEMU's display, whatever its GPU does.
        found.plain_desktop = true;
        found.guest_gpu = amd_guest_gpu(context, machine, folder.as_deref(), learn);
    } else if found.state == State::Running && (machine.own_linux_gpu() || machine.wants_forwarded_gpu()) {
        let said = folder.as_deref().and_then(guest_says::read);
        found.guest_gpu = said.as_ref().map(guest_says::GuestSays::text).unwrap_or_default();
        found.plain_desktop = said.is_some_and(|said| said.plain_desktop());
    }
    if found.state == State::Off && !found.busy {
        found.restore_point = restore_point(context, machine);
    }
    if machine.has_gpu() {
        let shown = read_state(context, machine);
        found.display_problem = shown.problem(found.state == State::Running).to_owned();
        let identity = read_identity(context, machine);
        found.identity_note = identity.row_text(found.state == State::Running, machine);
        found.token_note = crate::token_change::refused_note(context, machine).unwrap_or_default();
        found.card_note = match machine.windows_maker() {
            Some(maker @ (GpuMaker::Amd | GpuMaker::Intel)) => card_note(context, maker, &machine.amd_gpu),
            Some(GpuMaker::Nvidia) => nvidia_card_note(context, &machine.amd_gpu).unwrap_or_default(),
            None => card_in_use_note(context).unwrap_or_default(),
        };
        if found.state == State::Running {
            let slot = found.slot.map(slots::number);
            found.screen = screen_text(&shown, ring_in(context, slot));
        }
    }
    if found.state == State::Running {
        found.jail_note = folder.as_deref().and_then(jailing::read_note).unwrap_or_default();
    }
    // Last, so a paused machine keeps what was found of it running: its screen and its GPU's words.
    let slot = found.slot.map(slots::number);
    let full =
        found.qemu.and_then(|vm| crate::vm_control::disk_full::status(context, machine, slot, Some(vm)));
    found.holds_write = full.as_ref().is_some_and(|problem| problem.held);
    if found.state == State::Running && (found.holds_write || crate::pause::noted(context, machine, slot)) {
        found.state = State::Paused;
    }
    // A start or install still owns the slot. Show why it cannot make progress too.
    if let Some(problem) = full
        && !found.error.contains(&problem.message)
    {
        found.error = format!("{} {}", problem.message, found.error).trim_end().to_owned();
    }
    found
}

/// Which card a Windows machine runs on, as a machine on a card other than NVIDIA's is the rarer case.
fn card_note(context: &Context, maker: GpuMaker, pci: &str) -> String {
    render_card(context, maker, pci).map_or_else(
        || format!("Runs on the {} card at {pci}.", maker.name()),
        |card| format!("Runs on the {} at {pci}.", card.name),
    )
}

/// Whether the task in `read` ended without finishing. A task's last act is to clear its pid, so this
/// looks again once it has ended: after that it can't write anything more.
fn task_died(context: &Context, number: u8, read: &TaskRecord) -> bool {
    read.pid != 0
        && task_ended(context, read)
        && read_task(context, Some(slots::number(number))).pid == read.pid
}

/// What the task that ended in slot `number` left to say, and whether it did not do what it was for.
fn how_it_ended(context: &Context, state: State, number: u8, task: &TaskRecord) -> (String, bool) {
    let died = if task_died(context, number, task) { TASK_DIED } else { "" };
    let error = if state == State::Off
        && let Some(result) = crate::stopped::late_install_end(context, number, task, None)
    {
        result
    } else if task.error.is_empty() {
        died.to_owned()
    } else {
        task.error.clone()
    };
    (error, task.failed || !died.is_empty())
}

/// Which of these slots a task wrote its record in last. A task writes it once more as it ends.
fn last_to_say(context: &Context, slots: &[u8]) -> Option<u8> {
    let written = |number: &u8| {
        let file = task_path(context, Some(slots::number(*number)));
        fs::metadata(file).and_then(|found| found.modified()).ok()
    };
    // Of two at the same moment it is the lower one.
    slots.iter().copied().rev().max_by_key(written)
}

/// Looks at what is really running, so a VM started some other way counts like any other.
fn what_is_running(
    context: &Context,
    machine: &Machine,
    before: Option<(u8, Seen)>,
    last: Option<Slot>,
) -> Status {
    let found = running_machine(context, machine).map(|(number, qemu)| (number, qemu.seen));
    let running = found.or_else(|| before.filter(|(_, qemu)| still_running(context, *qemu)));
    let (slot, qemu) = running.unzip();
    let state = if slot.is_some() { State::Running } else { State::Off };
    let tasks: BTreeMap<u8, TaskRecord> =
        slots::all().map(|number| (number.number(), read_task(context, Some(number)))).collect();
    let mine: Vec<u8> =
        tasks.iter().filter(|(_, task)| task.machine == machine.id).map(|(number, _)| *number).collect();
    // A finished task's words stay in its slot. The slot it's running in counts first, then the one of a task
    // at work, and then that of the one that ended last.
    let Some(number) = slot
        .filter(|running| mine.contains(running))
        .or_else(|| mine.iter().copied().find(|number| task_alive(context, &tasks[number])))
        .or_else(|| last_to_say(context, &mine))
    else {
        return Status { state, slot, qemu, ..Status::default() };
    };
    let task = &tasks[&number];
    let last = last.map(Slot::number).filter(|last| mine.contains(last) && *last != number);
    let last = last.filter(|last| !task_alive(context, &tasks[last]));
    let last = last.map(|last| how_it_ended(context, state, last, &tasks[&last]));
    if !task_alive(context, task) {
        let (error, failed) = last.unwrap_or_else(|| how_it_ended(context, state, number, task));
        return Status { state, error, failed, slot, qemu, ..Status::default() };
    }
    let state = match task.action.as_str() {
        "start" | "restart" | "force_restart" => State::Starting,
        "install" => State::Installing,
        "stop" | "force" | "clean_up" => State::Stopping,
        _ => state,
    };
    let step = task.step.clone();
    let (error, failed) = last.unwrap_or_else(|| (task.error.clone(), false));
    let sets_screen = SCREEN_TASKS.contains(&task.action.as_str());
    let action = task.action.clone();
    Status {
        state,
        step,
        error,
        failed,
        busy: true,
        action,
        sets_screen,
        slot: Some(number),
        qemu,
        ..Status::default()
    }
}

/// Held from the look for a free slot until the task's record says that it is taken. Two commands at the
/// same moment would find the same slot free, and the second's record would be written over the first's.
fn one_launch_at_a_time(context: &Context) -> Result<fs::File> {
    make_private_folder(&context.paths.runtime)?;
    let folder = fs::File::open(&context.paths.runtime)?;
    folder.lock()?;
    Ok(folder)
}

/// Has the task program wait until whoever launched it has written its record, so that what it says of itself
/// is not written over, however soon it ends. It goes on without if that can't be told.
pub(crate) fn wait_for_launch(context: &Context) {
    drop(one_launch_at_a_time(context));
}

/// `spawn` can return while the kernel is still setting up the new process's arguments in
/// `/proc/PID/cmdline`. Waiting under [`one_launch_at_a_time`] ensures the next launch sees either
/// a live task or one that has already ended, without hanging past [`LAUNCH_VISIBLE_WAIT`].
fn wait_until_visible(context: &Context, record: &TaskRecord) {
    let clock = &context.clock;
    let deadline = clock.now() + LAUNCH_VISIBLE_WAIT;
    while !task_alive(context, record) && !task_ended(context, record) && clock.now() < deadline {
        clock.sleep(LAUNCH_VISIBLE_POLL);
    }
}

/// Starts a task that will outlive the app, and returns at once. It runs in the machine's slot, or
/// the one named, or a free one. If the only obstacle is a slot clearing out after a VM ended, this
/// waits briefly (releasing the launch lock between polls) before refusing.
pub fn launch(
    context: &Context,
    action: &str,
    machine: &Machine,
    arguments: &[String],
    slot: Option<Slot>,
) -> Result<Child> {
    launch_if(context, action, machine, arguments, slot, None, || true).map(|(_, task)| task)
}

/// The same, and says the slot. `still` is asked once no other launch is under way, as waiting for that can
/// take longer than what the task is for lasts, and again right before the task is started. A task that is
/// only for the VM that runs now is told which that is, and does nothing with any other.
pub(crate) fn launch_if(
    context: &Context,
    action: &str,
    machine: &Machine,
    arguments: &[String],
    slot: Option<Slot>,
    vm: Option<Seen>,
    still: impl Fn() -> bool,
) -> Result<(Slot, Child)> {
    let waits = slot.is_none() && !context.second_instance() && waits_for_clearing_slot(action);
    let deadline = context.clock.now() + SLOT_CLEAR_WAIT;
    let (_alone, slot) = loop {
        let alone = one_launch_at_a_time(context)?;
        if !still() {
            return Err(Failure::new(TOO_LATE));
        }
        if let Some(explicit) = slot {
            break (alone, explicit);
        }
        let existing = slot_of(context, machine);
        let running = running_slots(context);
        if let Some(existing) = existing {
            match slot_state(context, &running, existing) {
                SlotState::RunningVm => break (alone, existing),
                state @ SlotState::TaskInProgress { teardown: true } if waits => {
                    if context.clock.now() < deadline {
                        drop(alone);
                        context.clock.sleep(SLOT_CLEAR_POLL);
                        continue;
                    }
                    return Err(Failure(fixed_slot_text(existing, state)));
                }
                SlotState::TaskInProgress { .. } if action == "force" => break (alone, existing),
                SlotState::TaskInProgress { .. } => return Err(Failure::new(STILL_BUSY)),
                // The VM or task ended between `slot_of` and `slot_state`: fall through to normal
                // slot selection so a fixed slot, clearing memory, leftovers, or another user are
                // still respected instead of blindly reusing `existing`.
                SlotState::Free | SlotState::ClearingMemory | SlotState::OtherUser | SlotState::Leftovers => {
                }
            }
        }
        if context.second_instance() {
            break (alone, context.slot);
        }
        match choose_free_slot(context, &running) {
            SlotChoice::Free(chosen) => break (alone, chosen),
            SlotChoice::Clearing(_) if waits && context.clock.now() < deadline => {
                drop(alone);
                context.clock.sleep(SLOT_CLEAR_POLL);
            }
            SlotChoice::Busy(message) | SlotChoice::Clearing(message) => {
                return Err(Failure(message));
            }
        }
    };
    let task = read_task(context, Some(slot));
    let mut arguments = arguments.to_vec();
    if task_alive(context, &task) {
        if action != "force" {
            return Err(Failure::new(STILL_BUSY));
        }
        arguments.insert(0, task.pid.to_string());
    }
    context.make_run_folder(Some(slot))?;
    let log = open_for_appending(context)?;
    let mut task = Command::new(context.paths.binary(TASK_PROGRAM));
    detached(task.arg(action).arg(&machine.id).args(arguments))
        .env(SLOT_VARIABLE, slot.number().to_string())
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    TaskFor::new(machine, vm).tell(&mut task)?;
    // The folders and the log are on a drive, which can take its time.
    if !still() {
        return Err(Failure::new(TOO_LATE));
    }
    let process = task.spawn()?;
    crate::scope::place_task(context, action, process.id(), &machine.id);
    let record = TaskRecord {
        action: action.to_owned(),
        machine: machine.id.clone(),
        pid: process.id(),
        started: start_of(context, process.id()),
        step: "Getting ready".to_owned(),
        error: String::new(),
        failed: false,
    };
    write_task(context, Some(slot), &record)?;
    wait_until_visible(context, &record);
    Ok((slot, process))
}

#[cfg(test)]
mod tests;
