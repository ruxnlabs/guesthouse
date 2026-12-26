//! A VMM can hold the machine without a pause note. Its own launch arguments say whether
//! it does, even after the app has restarted with another environment.

use super::*;
use crate::machine::Machine;
use crate::process_stat::Seen;
use crate::processes::{process_words, running_machine};
use crate::vmm_control::VmmControlClient;
use std::time::Duration;

pub(crate) fn enabled(context: &Context, seen: Seen) -> bool {
    process_words(context, seen.pid)
        .is_some_and(|words| words.windows(2).any(|p| p[0] == b"--on-disk-full" && p[1] == b"pause"))
}

pub(crate) fn message(
    context: &Context,
    machine: &Machine,
    slot: Option<Slot>,
    seen: Option<Seen>,
) -> Option<String> {
    let socket = context.run_folder(slot).join(VMM_CONTROL_SOCKET);
    if !is_there(&socket) {
        return None;
    }
    let seen = seen.or_else(|| {
        let (number, running) = running_machine(context, machine)?;
        (number == slot.unwrap_or(context.slot).number()).then_some(running.seen)
    })?;
    if !enabled(context, seen) {
        return None;
    }
    let client = VmmControlClient::with_timeout(socket, Duration::from_millis(300));
    let mut session = client.open_session().ok()?;
    if session.peer_pid() != seen.pid || !seen.is_alive(context) {
        return None;
    }
    let reply = session.request(&json!({"op":"status"})).ok()?;
    explain(machine, &reply["pause_reason"])
}

fn explain(machine: &Machine, reason: &Value) -> Option<String> {
    if reason["kind"] != "disk_full" {
        return None;
    }
    let mut names = Vec::new();
    for disk in reason["disks"].as_array()?.iter().take(32) {
        let Some(index) = disk["disk"].as_u64().and_then(|n| usize::try_from(n).ok()) else { continue };
        let path = if index == 0 {
            Some(&machine.disk)
        } else {
            machine.extra_disks.get(index - 1).map(|d| &d.path)
        };
        let name = path.map(String::as_str).or_else(|| disk["serial"].as_str()).unwrap_or_default();
        let name: String = name.chars().take(256).filter(|c| !c.is_control()).collect();
        names.push(format!("disk {index} ({name})"));
    }
    Some(format!(
        "The host is out of space for {}. Free space on the host, then continue the machine.",
        names.join(", ")
    ))
}
