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
    status(context, machine, slot, seen).filter(|problem| problem.held).map(|problem| problem.message)
}

pub(crate) struct Problem {
    pub(crate) held: bool,
    pub(crate) message: String,
}

pub(crate) fn status(
    context: &Context,
    machine: &Machine,
    slot: Option<Slot>,
    seen: Option<Seen>,
) -> Option<Problem> {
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
    let reason = &reply["pause_reason"];
    let failed = reply["disk_flush_error"].is_string();
    if reason["kind"] == "disk_full" {
        return Some(Problem { held: true, message: explain(machine, reason, failed)? });
    }
    // Continue releases the guest. The warning must stay visible without blocking shutdown.
    failed.then(|| Problem {
        held: false,
        message: format!("The host ran out of space while saving a disk. {FLUSH_FAILED}"),
    })
}

const FLUSH_FAILED: &str = "Earlier writes may be lost. Free space on the host. After continuing, the \
    guest will see disk errors until you shut down the machine completely and start it again. \
    Check the disk before restarting.";

fn explain(machine: &Machine, reason: &Value, mut failed: bool) -> Option<String> {
    let mut names = Vec::new();
    for disk in reason["disks"].as_array()?.iter().take(32) {
        failed |= disk["operation"] == "flush";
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
    let advice = if failed { FLUSH_FAILED } else { "Free space on the host, then continue the machine." };
    Some(format!("The host is out of space for {}. {advice}", names.join(", ")))
}

#[test]
fn a_full_flush_warns_about_errors_until_a_fresh_start_even_among_held_writes() {
    let vm = Machine::new("one", "One", "/disk.qcow2", "/vars.fd");
    let mut reason = json!({"kind":"disk_full","disks":[{"disk":0},{"disk":1,"serial":"data"}]});
    let write = explain(&vm, &reason, false).unwrap();
    assert!(write.contains("then continue the machine"));
    reason["disks"][1]["operation"] = json!("flush");
    let flush = explain(&vm, &reason, false).unwrap();
    assert!(flush.contains("disk 1 (data)") && flush.contains("may be lost"), "{flush}");
    assert!(flush.contains("errors") && flush.contains("start it again"), "{flush}");
    assert!(!flush.contains("then continue the machine"), "{flush}");
}
