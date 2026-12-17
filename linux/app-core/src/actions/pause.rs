//! Pause and continue as tasks, by the rules in [`crate::pause`]. Each is a list of steps, taken in
//! order: one that fails undoes those before it, the latest first, so a refused `stop` leaves no
//! note. The daemon's own park, once it has one, is a step after `Hold`, and its unpark one before
//! `Release`.

use super::Task;
use crate::failure::{Failure, Result};
use crate::machine::Kind;
use crate::monitor::{Command as Qmp, failed};
use crate::pause;
use crate::tasks::is_paused;
use std::time::{SystemTime, UNIX_EPOCH};

const NOT_RUNNING: &str = "The machine is not running.";
const STOP_REFUSED: &str = "QEMU would not pause the machine, so it runs on.";
const CONT_REFUSED: &str = "QEMU would not let the machine go on, so it is still paused.";
const NOT_SHUT_DOWN: &str = "The machine is paused and would not continue, so it can't be asked to shut down. Force Off turns it off.";
/// A guest whose clock wasn't set runs behind by the time it was held, until its own time service
/// sets it.
pub(crate) const CLOCK_NOT_SET: &str =
    "The machine runs again, but its clock could not be set, so it is behind by the time it was paused.";
/// What the guest says once its clock is right.
const CLOCK_SET: &str = "clock set";
const CLOCK_SECONDS: u64 = 10;
/// Less than this is left to the guest's own time service, as the script takes a moment to get there.
const CLOCK_SLACK_MS: u64 = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The note that the machine is paused on purpose, so nothing resumes it.
    Note,
    /// QMP `stop`, and `query-status` to see it held.
    Hold,
    /// QMP `cont`, and `query-status` to see it go on.
    Release,
    /// The note goes.
    Unnote,
    /// The guest's wall clock is set, as well as it can be: what goes wrong is a line on its row.
    Clock,
}

const PAUSE: [Step; 2] = [Step::Note, Step::Hold];
const CONTINUE: [Step; 3] = [Step::Release, Step::Unnote, Step::Clock];
/// A guest that is about to shut down is let go so it hears the power button. Its clock can wait.
const BEFORE_SHUTDOWN: [Step; 2] = [Step::Release, Step::Unnote];

/// Holds the running machine in this task's slot. A second pause changes nothing.
pub(super) fn pause(task: &mut Task) -> Result<()> {
    if !task.context.pause {
        return Err(Failure::new(pause::TURNED_OFF));
    }
    if let Some(why) = pause::refusal(task.context, &task.machine) {
        return Err(Failure(why));
    }
    if task.pid().is_none() {
        return Err(Failure::new(NOT_RUNNING));
    }
    if pause::on_purpose(task.context, &task.machine, None) {
        return Ok(());
    }
    task.step("Pausing the machine");
    take(task, &PAUSE)
}

/// Lets a machine paused on purpose go on, and sets its guest's clock. One that isn't paused is left
/// as it is. This is never turned off, so a machine paused before still goes on.
pub(super) fn go_on(task: &mut Task) -> Result<()> {
    if !pause::on_purpose(task.context, &task.machine, None) {
        return Ok(());
    }
    if task.pid().is_none() {
        // Its QEMU has gone, and the note with it.
        pause::remove_note(task.context)?;
        return Err(Failure::new(NOT_RUNNING));
    }
    task.step("Continuing the machine");
    take(task, &CONTINUE)
}

/// A machine paused on purpose goes on before it is asked to shut down, so its guest hears it.
pub(super) fn before_shutdown(task: &mut Task) -> Result<()> {
    if !pause::on_purpose(task.context, &task.machine, None) || task.pid().is_none() {
        return Ok(());
    }
    task.step("Continuing the machine, so it can shut down");
    take(task, &BEFORE_SHUTDOWN).map_err(|_| Failure::new(NOT_SHUT_DOWN))
}

fn take(task: &mut Task, steps: &[Step]) -> Result<()> {
    for (at, step) in steps.iter().enumerate() {
        if let Err(failure) = one(task, *step) {
            for done in steps[..at].iter().rev() {
                undo(task, *done);
            }
            return Err(failure);
        }
    }
    Ok(())
}

fn one(task: &mut Task, step: Step) -> Result<()> {
    match step {
        Step::Note => Ok(pause::write_note(task.context, &task.machine)?),
        Step::Hold => ask_qemu(task, "stop", is_paused, STOP_REFUSED),
        Step::Release => ask_qemu(task, "cont", |state| state == "running", CONT_REFUSED),
        Step::Unnote => Ok(pause::remove_note(task.context)?),
        Step::Clock => {
            set_clock(task);
            Ok(())
        }
    }
}

/// What undoes a step a later one failed after. A guest let go is not held again: it runs, and
/// its note is what is still to go.
fn undo(task: &mut Task, step: Step) {
    match step {
        Step::Note => {
            let _ = pause::remove_note(task.context);
        }
        Step::Hold => {
            task.context.ask_monitor(None, &Qmp::bare("cont"));
        }
        Step::Release | Step::Unnote | Step::Clock => {}
    }
}

/// Sends `command`, then asks QEMU where the guest stands. A busy monitor that answered the command
/// is taken at its word, as a stop that went through and is then rolled back would leave a held
/// guest with nothing offering Continue.
fn ask_qemu(task: &Task, command: &str, done: fn(&str) -> bool, refused: &str) -> Result<()> {
    let answer = task.context.ask_monitor(None, &Qmp::bare(command));
    match task.context.run_state(None) {
        Some(state) if done(&state) => Ok(()),
        None if !failed(&answer) => Ok(()),
        _ => Err(Failure::new(refused)),
    }
}

/// A Windows guest's clock is set through its agent. Other guests are left to their own time service:
/// Guesthouse has no way in to set theirs.
fn set_clock(task: &mut Task) {
    if task.machine.kind != Kind::Windows {
        return;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    if !task.ask_guest(&clock_script(now), CLOCK_SECONDS).contains(CLOCK_SET) {
        task.error = CLOCK_NOT_SET.to_owned();
    }
}

/// Moves the guest's clock by how far it is from the host's time when this was written.
fn clock_script(host_ms: u128) -> String {
    format!(
        "$behind = {host_ms} - [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()\n\
         if ([Math]::Abs($behind) -gt {CLOCK_SLACK_MS}) {{\n\
         \x20   Set-Date -Adjust ([TimeSpan]::FromMilliseconds($behind)) -ErrorAction Stop | Out-Null\n\
         }}\n\
         '{CLOCK_SET}'"
    )
}

#[cfg(test)]
mod tests;
