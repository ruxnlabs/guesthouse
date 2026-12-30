//! `pause` and `continue`, by the same tasks as the app's Pause and Continue: see [`crate::pause`].

use super::json_out::{Output, non_empty};
use super::{follow_up, run_task};
use crate::actions::{CONTINUE_TASK, PAUSE_TASK};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::Machine;
use crate::pause::{Reconciled, for_sleep};
use crate::slots;
use crate::tasks::{State, status};
use serde_json::{Value, json};
use std::io::Write;

/// Brings QEMU, the paused note and the daemon back in line for `machine` when no task is active,
/// matching what the open app does on its refresh pass.
pub(super) fn reconcile_machine(context: &Context, machine: &Machine) {
    let found = status(context, machine);
    if found.busy {
        return;
    }
    let Some(slot) = found.slot.map(slots::number) else { return };
    match crate::pause::reconcile(context, machine, slot) {
        Ok(Reconciled::Nothing) => {}
        Ok(action) => {
            let _ = crate::log::write_log(context, &format!("{}: {}", machine.name, action.line()));
        }
        Err(error) => {
            let _ = crate::log::write_log(
                context,
                &format!("{}: its GPU daemon did not answer: {error}", machine.name),
            );
        }
    }
}

pub(super) fn pause(context: &Context, machine: &Machine, out: &mut Output<'_>) -> Result<()> {
    reconcile_machine(context, machine);
    let name = &machine.name;
    let before = status(context, machine);
    match before.state {
        // One the PC's sleep paused is the user's from now on, which the task sees to.
        State::Paused if for_sleep(context, machine, before.slot.map(slots::number)) => {}
        State::Paused => {
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": name,
                    "state": State::Paused,
                    "already_paused": true,
                    "note": Value::Null,
                }));
            }
            return Ok(writeln!(out.plain(), "{name} is already paused.")?);
        }
        State::Running => {}
        other => {
            let state = other.name().to_lowercase();
            return Err(Failure(format!("{name} is {state}. Only a running machine can be paused.")));
        }
    }
    let found = run_task(context, machine, PAUSE_TASK, true, out)?.unwrap_or_default();
    // One that failed can have left the machine held, which its words say.
    if found.state != State::Paused || found.failed {
        return Err(follow_up(&found, format!("{name} was not paused.")));
    }
    if !found.error.is_empty() {
        writeln!(out.progress(), "Note: {}", found.error)?;
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": name,
            "state": State::Paused,
            "already_paused": false,
            "note": non_empty(&found.error),
        }));
    }
    Ok(writeln!(out.plain(), "{name} is paused. continue lets it go on.")?)
}

pub(super) fn go_on(
    context: &Context,
    machine: &Machine,
    out: &mut Output<'_>,
    automatic: bool,
) -> Result<()> {
    reconcile_machine(context, machine);
    let name = &machine.name;
    let before = status(context, machine);
    if before.waits_under_a_task() && !automatic {
        if crate::pause::go_on_from_full_disk(context, machine, &before)? {
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": name,
                    "state": State::Running,
                    "already_running": false,
                    "resumed_under_task": true,
                }));
            }
            return Ok(writeln!(out.plain(), "{name} goes on, and so does what was under way.")?);
        }
        let why = "no longer waits for room on the host's disk, so nothing was done";
        return Err(Failure(format!("{name} {why}. status shows where it stands.")));
    }
    match before.state {
        State::Running => {
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": name,
                    "state": State::Running,
                    "already_running": true,
                    "note": Value::Null,
                }));
            }
            return Ok(writeln!(out.plain(), "{name} is already running.")?);
        }
        State::Paused => {}
        other => return Err(Failure(format!("{name} is {}, not paused.", other.name().to_lowercase()))),
    }
    let guard = automatic && before.qemu.is_some_and(|vm| crate::vm_control::disk_full::enabled(context, vm));
    let args = guard.then(|| crate::actions::KEEP_WORD.to_owned());
    let found = super::run_task_with(context, machine, CONTINUE_TASK, args.as_slice(), true, out)?
        .unwrap_or_default();
    if found.state != State::Running {
        return Err(follow_up(&found, format!("{name} is still paused.")));
    }
    if !found.error.is_empty() {
        writeln!(out.progress(), "Note: {}", found.error)?;
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": name,
            "state": State::Running,
            "already_running": false,
            "note": non_empty(&found.error),
        }));
    }
    Ok(writeln!(out.plain(), "{name} is running.")?)
}
