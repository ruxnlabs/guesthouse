//! The end of a QEMU install of Windows made for the native backend. Setup has no virtio network
//! driver. The first start on QEMU puts the driver in. So the default install runs
//! on QEMU up to and with that start, with the disk on NVMe, which both backends have, and then this shuts
//! Windows down and starts it on the native backend, keeping the raw disk in place.
//!
//! None of it can undo the install. A machine that can't be switched is started on QEMU again, and so is one
//! that doesn't start on the native backend, from the disk it had. The install then says why. It is tried
//! once: after that the machine is its user's, and moves when they ask.

use super::{Task, allow_virtio, leave_virtio, start, start_if_there_is_room, stop};
use crate::backend_switch::{check_to_native, go_back, switch_when_off};
use crate::disk_image::format::DiskFormat;
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::machine::load;
use crate::made_for_native;
use crate::old_disk::old_disk;
use crate::vmm_backend::VmmBackend;

pub(super) const STEP: &str = "Moving Windows to the native backend";
const ON_QEMU: &str = "Windows is installed, and stays on QEMU:";
const NOT_STARTED: &str = "it has to start there once before it can move to the native backend. Start it, shut \
                           it down, and switch it in its settings.";

/// Part of an install, once Windows has had its first start on QEMU.
pub(super) fn after_install(task: &mut Task) {
    let made_for_it = made_for_native::take(task.context, &task.machine);
    if made_for_it == Ok(false) {
        return;
    }
    let started = std::mem::take(&mut task.error);
    let Err(why) = made_for_it.and_then(|_| to_native(task)) else { return };
    let where_left = match load(task.context, &task.machine.id) {
        Ok(saved) if saved.vmm_backend == VmmBackend::Qemu => ON_QEMU,
        Ok(_) => "Windows is installed. Check its native start before switching it again.",
        Err(_) => "Windows is installed. Its saved backend could not be read.",
    };
    let _ = write_log(task.context, &format!("{} {where_left} {}", task.machine.id, why.0));
    let told = [where_left, &why.0, &started, &task.error].map(str::trim);
    task.error = told.into_iter().filter(|text| !text.is_empty()).collect::<Vec<_>>().join(" ");
}

/// The first start on QEMU failed, for `why`, and with it the install's end. The machine is installed, so
/// this says too where it is left and how its user can still move it.
pub(super) fn first_start_failed(task: &Task, why: Failure) -> Failure {
    match made_for_native::take(task.context, &task.machine) {
        Ok(false) => why,
        _ => Failure(format!("{} {ON_QEMU} {NOT_STARTED}", why.0.trim_end())),
    }
}

fn to_native(task: &mut Task) -> Result<()> {
    if task.pid().is_none() {
        return Err(Failure::new(NOT_STARTED));
    }
    // While Windows is still up, as one that can't move has no need to be shut down.
    check_to_native(task.context, &task.machine)?;
    task.step(STEP);
    stop(task)?;
    // Finish old installs on their original terms. New ones start on raw even during Setup.
    let legacy =
        task.machine.disk_format.is_none() && DiskFormat::of_main(&task.machine) == DiskFormat::Qcow2;
    if let Err(why) = switch_when_off(task, VmmBackend::Native, legacy) {
        return Err(on_qemu_again(task, why));
    }
    let without = std::mem::take(&mut task.error);
    if let Err(why) = start_if_there_is_room(task, "Windows") {
        let why = Failure(format!("it did not start on the native backend. {}", why.0));
        if task.pid().is_some() || crate::stopped::was_not_saved(task.context) {
            return Err(why);
        }
        let back = match old_disk(task.context, &task.machine) {
            Some(old) => go_back(task, &old),
            None if !legacy => switch_when_off(task, VmmBackend::Qemu, false),
            None => Err(Failure::new("Its previous disk could not be found.")),
        };
        return Err(match back {
            Ok(()) => on_qemu_again(task, why),
            Err(failure) => Failure(format!("{} Its disk from QEMU was not put back: {}", why.0, failure.0)),
        });
    }
    // The first native start must still use NVMe. Only a running Windows can learn native virtio.
    if task.pid().is_some() {
        allow_virtio(task.context, &task.machine)?;
    }
    task.error = [without.as_str(), &task.error].join(" ").trim().to_owned();
    Ok(())
}

/// Starts the machine where it was, and gives `why` it is there, with what is wrong if that fails too.
fn on_qemu_again(task: &mut Task, why: Failure) -> Failure {
    let Ok(saved) = load(task.context, &task.machine.id) else { return why };
    if saved.vmm_backend != VmmBackend::Qemu
        || task.pid().is_some()
        || crate::stopped::was_not_saved(task.context)
    {
        return why;
    }
    task.machine = saved;
    task.error.clear();
    // Going back lets the starts move the disk to QEMU's virtio, and then it could not be switched again.
    if let Err(failure) = leave_virtio(task.context, &task.machine) {
        return Failure(format!("{} {}", why.0, failure.0));
    }
    match start(task) {
        Ok(()) => why,
        Err(failure) => Failure(format!("{} It did not start on QEMU again: {}", why.0, failure.0)),
    }
}

#[cfg(test)]
#[path = "native_after_install_tests.rs"]
mod tests;
