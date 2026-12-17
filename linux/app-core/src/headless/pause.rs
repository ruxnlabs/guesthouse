//! `pause` and `continue`, by the same tasks as the app's Pause and Continue: see [`crate::pause`].

use super::{follow_up, run_task};
use crate::actions::{CONTINUE_TASK, PAUSE_TASK};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::Machine;
use crate::tasks::{State, status};
use std::io::Write;

pub(super) fn pause(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    let name = &machine.name;
    match status(context, machine).state {
        State::Paused => return Ok(writeln!(out, "{name} is already paused.")?),
        State::Running => {}
        other => {
            let state = other.name().to_lowercase();
            return Err(Failure(format!("{name} is {state}. Only a running machine can be paused.")));
        }
    }
    let found = run_task(context, machine, PAUSE_TASK, true, out)?.unwrap_or_default();
    if found.state != State::Paused {
        return Err(follow_up(&found, format!("{name} was not paused.")));
    }
    Ok(writeln!(out, "{name} is paused. continue lets it go on.")?)
}

pub(super) fn go_on(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    let name = &machine.name;
    match status(context, machine).state {
        State::Running => return Ok(writeln!(out, "{name} is already running.")?),
        State::Paused => {}
        other => return Err(Failure(format!("{name} is {}, not paused.", other.name().to_lowercase()))),
    }
    let found = run_task(context, machine, CONTINUE_TASK, true, out)?.unwrap_or_default();
    if found.state != State::Running {
        return Err(follow_up(&found, format!("{name} is still paused.")));
    }
    if !found.error.is_empty() {
        writeln!(out, "Note: {}", found.error)?;
    }
    Ok(writeln!(out, "{name} is running.")?)
}
