//! Slot state, human-readable refusal reasons, and free-slot choice for [`crate::tasks`].

use crate::context::Context;
use crate::processes::{MemoryState, any_vm_slots, running_slots, slot_memory, slot_memory_occupied};
use crate::slots;
use crate::tasks::{read_task, task_alive};
use guesthouse_daemon::slot::{SLOTS, Slot};
use std::collections::BTreeMap;
use std::time::Duration;

/// Tasks that only end a VM or tidy up after one. Once QEMU has gone, a launch that arrives while
/// one of these is still finishing waits briefly for the slot to clear.
const TEARDOWN_TASKS: [&str; 3] = ["stop", "force", "clean_up"];
/// How long [`crate::tasks::launch`] waits for a slot that is only clearing out after a VM ended:
/// the daemon waits five seconds after QEMU disconnects before exiting on its own.
pub(crate) const SLOT_CLEAR_WAIT: Duration = Duration::from_secs(8);
pub(crate) const SLOT_CLEAR_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotState {
    Free,
    RunningVm,
    TaskInProgress { teardown: bool },
    OtherUser,
    ClearingMemory,
    Leftovers,
}

pub(crate) enum SlotChoice {
    Free(Slot),
    Clearing(String),
    Busy(String),
}

/// Why no slot is available right now, and whether shutting one of our own VMs down would free one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoSlot {
    pub text: String,
    pub has_running_vm: bool,
}

fn fixed_slot(context: &Context) -> Option<Slot> {
    (context.slot.number() != slots::first().number()).then_some(context.slot)
}

/// Actions that need a free slot for an off machine and should wait briefly while the previous VM
/// finishes clearing. Actions for a running VM (such as `stop`, `force`, `pause`, `resume`, display
/// updates) never wait so callers like the screen window never stall.
pub(crate) fn waits_for_clearing_slot(action: &str) -> bool {
    matches!(
        action,
        "start"
            | "restart"
            | "install"
            | "grow"
            | "take_snapshot"
            | "go_back"
            | "delete_snapshot"
            | crate::actions::clean_state::REFRESH_CLEAN_TASK
            | crate::export::EXPORT_TASK
            | crate::duplicate::DUPLICATE_TASK
            | crate::backend_switch::SWITCH_TASK
            | crate::backend_switch::PUT_BACK_TASK
            | crate::backend_switch::FORGET_TASK
    )
}

pub(crate) fn slot_state(context: &Context, running: &BTreeMap<u8, u32>, slot: Slot) -> SlotState {
    if running.contains_key(&slot.number()) {
        return SlotState::RunningVm;
    }
    let task = read_task(context, Some(slot));
    if task_alive(context, &task) {
        let teardown = TEARDOWN_TASKS.contains(&task.action.as_str())
            && slot_memory(context, slot) != MemoryState::TakenByOther;
        return SlotState::TaskInProgress { teardown };
    }
    match slot_memory(context, slot) {
        MemoryState::Free => SlotState::Free,
        MemoryState::Releasing => SlotState::ClearingMemory,
        MemoryState::TakenByOther => SlotState::OtherUser,
        MemoryState::StaleFile => SlotState::Leftovers,
    }
}

pub(crate) fn fixed_slot_text(slot: Slot, state: SlotState) -> String {
    let number = slot.number();
    match state {
        SlotState::RunningVm => format!("Slot {number} already has a VM running."),
        SlotState::TaskInProgress { .. } => format!("Slot {number} has a task in progress."),
        SlotState::OtherUser => format!("Slot {number} is taken by another user or install on this PC."),
        SlotState::ClearingMemory => format!("Slot {number} is still cleaning up after the last VM."),
        SlotState::Leftovers => format!("Slot {number} still has leftover memory from an earlier VM."),
        SlotState::Free => format!("Slot {number} is taken."),
    }
}

fn all_slots_text(running_vms: usize, other_users: usize) -> String {
    if other_users > 0 {
        return format!(
            "All {SLOTS} slots are taken, {other_users} of them by another user or install on this PC."
        );
    }
    if running_vms >= SLOTS as usize {
        return format!("{SLOTS} VMs are running, which is as many as Guesthouse runs at once.");
    }
    format!("All {SLOTS} slots are busy.")
}

pub(crate) fn choose_free_slot(context: &Context, running: &BTreeMap<u8, u32>) -> SlotChoice {
    if let Some(slot) = fixed_slot(context) {
        let state = slot_state(context, running, slot);
        return match state {
            SlotState::Free => SlotChoice::Free(slot),
            SlotState::TaskInProgress { teardown: true } | SlotState::ClearingMemory => {
                SlotChoice::Clearing(fixed_slot_text(slot, state))
            }
            _ => SlotChoice::Busy(fixed_slot_text(slot, state)),
        };
    }
    let mut clearing = false;
    let mut other_users = 0usize;
    for slot in slots::all() {
        match slot_state(context, running, slot) {
            SlotState::Free => return SlotChoice::Free(slot),
            SlotState::TaskInProgress { teardown: true } | SlotState::ClearingMemory => clearing = true,
            SlotState::OtherUser => other_users += 1,
            SlotState::RunningVm | SlotState::TaskInProgress { teardown: false } | SlotState::Leftovers => {}
        }
    }
    let message = all_slots_text(running.len(), other_users);
    if clearing { SlotChoice::Clearing(message) } else { SlotChoice::Busy(message) }
}

/// Why this specific slot is unavailable, including slot 0 when checked directly.
pub fn slot_taken_text(context: &Context, slot: Slot) -> String {
    let running = running_slots(context);
    fixed_slot_text(slot, slot_state(context, &running, slot))
}

/// Why there's no slot. When a fixed slot was named, this names that slot and the real reason it is
/// unavailable; otherwise it counts only slots actually held by another user or install.
pub fn no_slot_text(context: &Context) -> String {
    let running = running_slots(context);
    if let Some(slot) = fixed_slot(context) {
        return fixed_slot_text(slot, slot_state(context, &running, slot));
    }
    let other_users =
        slots::all().filter(|slot| slot_state(context, &running, *slot) == SlotState::OtherUser).count();
    all_slots_text(running.len(), other_users)
}

/// `None` when a slot is free right now, or why none is available (including whether shutting one
/// of our own VMs down would free a slot). Computed once per background refresh so the UI thread
/// does not scan `/proc`.
pub fn no_slot_reason(context: &Context) -> Option<NoSlot> {
    let running = running_slots(context);
    match choose_free_slot(context, &running) {
        SlotChoice::Free(_) => None,
        SlotChoice::Clearing(text) | SlotChoice::Busy(text) => {
            let has_running_vm = match fixed_slot(context) {
                Some(slot) => running.contains_key(&slot.number()),
                None => !running.is_empty(),
            };
            Some(NoSlot { text, has_running_vm })
        }
    }
}

/// The lowest slot with no VM (of any install), no live task, and no held shared memory.
/// Leftover helpers without a VM do not block a slot: the next start cleans them up.
pub fn free_slot(context: &Context) -> Option<Slot> {
    // A window started with a slot named keeps to it, so it can stay clear of the others.
    let candidates: Vec<Slot> = match fixed_slot(context) {
        Some(slot) => vec![slot],
        None => slots::all().collect(),
    };
    let busy_vms = any_vm_slots(context, &candidates);
    candidates.into_iter().find(|slot| {
        !busy_vms.contains(&slot.number())
            && !task_alive(context, &read_task(context, Some(*slot)))
            && !slot_memory_occupied(context, *slot)
    })
}
