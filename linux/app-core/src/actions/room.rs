//! Whether a machine fits in the RAM that is free as it starts.

use super::{KEY_POLL, Task, start};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::guest_memory::is_no_room;
use crate::host::{GIB, PlainRoom, fits_now, plain_room, ram_limit_for};
use crate::machine::Machine;
use std::time::Duration;

const MEMORY_WAIT: Duration = Duration::from_secs(20);

/// Why it can't start now, if it can't.
fn short_of_ram(context: &Context, machine: &Machine) -> Option<String> {
    let ram = u64::from(machine.ram_gib) * GIB;
    if machine.has_gpu() {
        return fits_now(context, ram);
    }
    match plain_room(context, ram, takes_it_whole(machine)) {
        PlainRoom::None(short) => Some(short),
        PlainRoom::Fits | PlainRoom::Tight(_) => None,
    }
}

/// Its QEMU fills all of a Mac's RAM before the guest runs.
fn takes_it_whole(machine: &Machine) -> bool {
    machine.macos()
}

/// A VM's memory comes back a few seconds after it stops, once the daemon has really gone. If it's
/// still short after that, the start says so.
pub(super) fn wait_for_memory(task: &Task) {
    let end = task.now() + MEMORY_WAIT;
    let machine = task.machine_this_run();
    while short_of_ram(task.context, &machine).is_some() && task.now() < end {
        task.sleep(KEY_POLL);
    }
}

/// Refuses to start a machine with no GPU, one that is being installed included, if not even half of its RAM
/// is free: later the kernel would end it, or another program, in the middle of its work. If it only gets
/// tight it starts, and this is what its user is told. It is never given less than its user said, as a GPU
/// machine is, which says so itself.
pub(super) fn check_without_gpu(task: &Task) -> Result<Option<String>> {
    // One that runs already has its memory, and is refused for that.
    if task.machine.has_gpu() || task.pid().is_some() {
        return Ok(None);
    }
    wait_for_memory(task);
    let machine = task.machine_this_run();
    let fixed = (machine.kind == crate::machine::Kind::Linux && task.ram_this_run.is_some())
        .then_some("Ubuntu's installer");
    let ram = u64::from(machine.ram_gib) * GIB;
    match crate::host::plain_room_for(task.context, ram, takes_it_whole(&machine), fixed) {
        PlainRoom::Fits => Ok(None),
        PlainRoom::Tight(note) => Ok(Some(note)),
        PlainRoom::None(short) => Err(Failure(short)),
    }
}

/// What a machine that started with less RAM than its own is told.
pub fn smaller_start_note(gib: u32, own: u32) -> String {
    format!(
        "Only room for {gib} GiB of RAM, so Windows has {gib} GiB this time, not {own}. Close some programs \
         before the next start to give it all {own}."
    )
}

/// Starts what has just been installed, if it fits. An install that worked is good news, and a full
/// PC doesn't change that: the machine stays Off with Start ready.
pub(super) fn start_if_there_is_room(task: &mut Task, what: &str) -> Result<()> {
    let too_large = !task.machine.uses_startup_ram()
        && u64::from(task.machine.ram_gib) > ram_limit_for(task.context, &task.machine)?;
    let started = if too_large { Err(Failure::new("")) } else { start(task) };
    match started {
        Err(failure) if too_large || is_no_room(&failure) => {
            task.error = format!("{what} is installed. There isn't room to start it right now.");
            Ok(())
        }
        other => other,
    }
}

#[cfg(test)]
#[path = "room_tests.rs"]
mod tests;
