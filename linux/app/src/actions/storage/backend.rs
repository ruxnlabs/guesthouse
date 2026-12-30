//! What runs a machine: the switch to the native backend and back, and the disks a switch keeps. The work is
//! app-core's tasks, as `guesthouse-vm set NAME backend` and `old-disk` run them; what can be done now comes
//! with the machine's last read.

use super::{StorageMsg, ask, launch_with, take_ask};
use crate::app::{App, Message};
use guesthouse_app_core::backend_offer::{Kept, Standing, bitlocker_note, leave_virtio_disk, other, plan};
use guesthouse_app_core::backend_switch::{COPY_TASK, FORGET_TASK, PUT_BACK_TASK, SWITCH_TASK};
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::native_limits::override_note;
use guesthouse_app_core::vmm_backend::VmmBackend;
use guesthouse_ui::areas::storage::StorageAsk;

/// A backend's name in a sentence.
pub fn name_of(backend: VmmBackend) -> &'static str {
    if backend == VmmBackend::Native { "the native backend" } else { "QEMU" }
}

/// What is kept, one file to a line with what it takes.
pub fn files_text(kept: &Kept) -> String {
    let lines: Vec<String> = kept.files.iter().map(|(file, gib)| format!("{file} ({gib:.1} GiB)")).collect();
    lines.join("\n")
}

/// Works out what the switch takes first, as that is what the question says.
pub(super) fn plan_switch(app: &mut App, machine: &Machine, keep_old: bool) {
    let offer = app.areas.storage.reads.get(&machine.id).and_then(|read| read.backend.as_ref());
    if offer.is_none_or(|offer| offer.standing != Standing::Ready || offer.kept.is_some()) {
        return;
    }
    let native = other(machine) == VmmBackend::Native;
    ask(app, &machine.id, StorageAsk::SwitchBackend { native, keep_old, cost: None });
    let machine = machine.clone();
    app.jobs.spawn(format!("plan switch {}", machine.id), move |context| {
        let planned = plan(context, &machine, keep_old).map_err(|failure| failure.0);
        Message::Storage(StorageMsg::SwitchPlanned(machine.id, keep_old, planned))
    });
}

pub(super) fn planned(app: &mut App, id: &str, keep: bool, planned: Result<String, String>) {
    // A reply to a cancelled question must not enable the other kind of switch.
    let Some((about, StorageAsk::SwitchBackend { keep_old, cost, .. })) = app.areas.storage.asking.as_mut()
    else {
        return;
    };
    if about != id || keep != *keep_old {
        return;
    }
    match planned {
        Ok(words) => *cost = Some(words),
        Err(problem) => {
            take_ask(app, id);
            app.problem(problem);
        }
    }
}

pub(super) fn leave_virtio(app: &mut App, machine: &Machine) {
    let machine = machine.clone();
    app.jobs.spawn(format!("leave virtio {}", machine.id), move |context| {
        let done = leave_virtio_disk(context, &machine).map_err(|failure| failure.0);
        Message::Storage(StorageMsg::Changed(machine.id, done))
    });
}

fn kept(app: &App, machine: &Machine) -> Option<Kept> {
    app.areas.storage.reads.get(&machine.id)?.backend.as_ref()?.kept.clone()
}

pub(super) fn ask_put_back(app: &mut App, machine: &Machine) {
    let Some(kept) = kept(app, machine) else { return };
    let mut body = format!(
        "{} goes back to {} and to {}, as they were before the switch. What was done on it since is not in \
         there. It stays in {}, which is kept in its place.",
        machine.name,
        name_of(kept.backend),
        kept.disk,
        machine.disk
    );
    if !kept.left.is_empty() {
        body.push_str(&format!(
            " It is then without {}, attached since, which stays where it is.",
            kept.left.join(", ")
        ));
    }
    for note in override_note(kept.backend).as_deref().into_iter().chain(bitlocker_note(machine)) {
        body.push_str(&format!(" {note}"));
    }
    ask(app, &machine.id, StorageAsk::PutOldDiskBack { disk: kept.disk, body });
}

pub(super) fn ask_forget(app: &mut App, machine: &Machine) {
    let Some(kept) = kept(app, machine) else { return };
    let body = format!(
        "{} can't go back to these then. None of them is deleted: do that yourself once you don't need them. \
         The firmware settings, the TPM and the notes kept with them go.\n{}",
        machine.name,
        files_text(&kept)
    );
    ask(app, &machine.id, StorageAsk::ForgetOldDisk { asked: kept.asked, body });
}

/// The yes to one of the questions here.
pub(super) fn confirm(app: &mut App, machine: &Machine, question: StorageAsk) {
    let (task, words) = match question {
        StorageAsk::SwitchBackend { native, keep_old, cost: Some(_) } => {
            let to = if native { VmmBackend::Native } else { VmmBackend::Qemu };
            (if keep_old { COPY_TASK } else { SWITCH_TASK }, vec![to.as_str().to_owned()])
        }
        StorageAsk::PutOldDiskBack { disk, .. } => (PUT_BACK_TASK, vec![disk]),
        StorageAsk::ForgetOldDisk { asked, .. } => (FORGET_TASK, asked.to_vec()),
        _ => return,
    };
    app.areas.storage.asking = None;
    launch_with(app, machine, task, words);
}
