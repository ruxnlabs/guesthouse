// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Turning a machine off without asking its guest.

use super::*;

/// Immediate hard reset by whatever runs the VM, without waiting on guest ACPI (#1003).
pub(super) fn force_restart(task: &mut Task) -> Result<()> {
    #[cfg(feature = "live-ram-preview")]
    if live_ram::started(task).is_some() {
        return Err(Failure::new("Shut this VM down and start it again so its memory can be checked."));
    }
    task.step("Force restarting the VM");
    let _ = write_log(task.context, "force_restart: asking the VM to reset");
    vm_in_slot(task.context, None)
        .reset()
        .map_err(|error| Failure(format!("The machine was not restarted: {}.", reason(&error))))
}

fn signal(pid: u32, sent: Signal) {
    if let Some(pid) = Pid::from_raw(pid as i32) {
        let _ = kill_process(pid, sent);
    }
}

const OTHER_TASK_WAIT_SECONDS: u64 = 2;

/// Takes over from another task, if given one. For the guest this is a power cut.
pub(super) fn force(task: &mut Task, other: Option<&str>) -> Result<()> {
    if let Some(raw_pid) = other.and_then(|text| text.parse::<u32>().ok())
        && raw_pid != std::process::id()
        && let Some(pid) = Pid::from_raw(raw_pid as i32)
    {
        let _ = kill_process_group(pid, Signal::TERM);
        // Let the superseded task exit before sweeping its slot's helpers so it cannot spawn more.
        let end = task.now() + Duration::from_secs(OTHER_TASK_WAIT_SECONDS);
        while !crate::process_stat::has_ended(crate::process_stat::read(task.context, raw_pid).as_deref())
            && task.now() < end
        {
            task.sleep(FORCE_POLL);
        }
    }
    task.step("Turning off the VM");
    let was_up = task.pid().is_some();
    // SIGTERM lets QEMU write out its disk cache, and then nothing is left to stop.
    for (sent, seconds) in [(Signal::TERM, SIGTERM_WAIT_SECONDS), (Signal::KILL, SIGKILL_WAIT_SECONDS)] {
        let Some(pid) = task.pid() else { break };
        if !crate::processes::closing_images(task.context, pid) {
            signal(pid, sent);
        }
        let end = task.now() + Duration::from_secs(seconds);
        while task.pid().is_some() && task.now() < end {
            task.sleep(FORCE_POLL);
        }
    }
    if task.pid().is_some() {
        return Err(Failure::new("The VM will not stop, even when killed."));
    }
    if !crate::processes::wait_slot_clear(task.context, None, crate::processes::SLOT_CLEAR_WAIT) {
        return Err(Failure::new("The VM is still ending and will not stop, even when killed."));
    }
    let closing = crate::qcow2::force_close_leftovers(task.context, &task.machine);
    if was_up && let Err(failure) = crate::stopped::saved(task.context, &task.machine) {
        task.error = failure.0;
    }
    if let Ok(Some(note)) = &closing {
        task.error = [task.error.as_str(), note].join(" ").trim().to_owned();
    }
    crate::remote_view::end(task.context, None);
    crate::remote_view::sweep_clocks(task.context, &task.machine);
    crate::plugins::end(task.context, None);
    // Helpers live in their own process groups and survive killing the start task; end them for
    // every machine kind, not only Windows GPU machines that go on to `release()`, unless another
    // live VM still uses this slot.
    crate::vm_host::end_helpers(task.context);
    crate::vm_host::clean_recorded_native_files(task.context);
    let release = if task.machine.has_gpu() { task.host.release() } else { Ok(()) };
    let result = crate::stopped::with_cleanup(closing.map(drop), release);
    if result.is_err() && !task.error.is_empty() {
        return crate::stopped::with_cleanup(Err(Failure(task.error.clone())), result);
    }
    result
}

pub(super) fn clean_up(task: &mut Task) -> Result<()> {
    task.step("Cleaning up after the VM");
    if !crate::processes::any_vm_in_slot(task.context, None) {
        crate::remote_view::end(task.context, None);
        crate::remote_view::sweep_clocks(task.context, &task.machine);
        crate::plugins::end(task.context, None);
    }
    task.host.release()
}

#[cfg(test)]
#[path = "force_tests.rs"]
mod tests;
