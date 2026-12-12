use super::*;
use crate::actions::Task;
use crate::machine::{Kind, load};
use crate::snapshots::{go_back, make_snapshot, snapshot_file};
use crate::testing::{Scratch, scratch_context};
use crate::vm_host::stand_in::RecordingHost;
use std::process::Command;

/// A stopped Windows machine on NVMe with a qcow2 disk of its own, and its disk and network card on
/// virtio if `moved`.
fn windows(context: &Context, scratch: &Scratch, moved: bool) -> Machine {
    let disk = scratch.path("windows.qcow2").display().to_string();
    let made = Command::new("qemu-img").args(["create", "-q", "-f", "qcow2", &disk, "1G"]).status().unwrap();
    assert!(made.success());
    let firmware = scratch.write("windows.fd", "firmware").display().to_string();
    let machine = Machine {
        kind: Kind::Windows,
        nvme: true,
        virtio_disk: moved,
        virtio_net: moved,
        ..Machine::new("windows", "Windows", &disk, &firmware)
    };
    machine.save_disk_place(context).unwrap();
    machine
}

/// Where the machine's file has the disk and the network card: on virtio or not.
fn saved_place(context: &Context, machine: &Machine) -> (bool, bool) {
    let saved = load(context, &machine.id).unwrap();
    assert!(saved.nvme, "a disk on NVMe or virtio stays off SATA");
    (saved.virtio_disk, saved.virtio_net)
}

/// What the disk's trial file holds, if there is one.
fn trial(context: &Context, machine: &Machine) -> Option<String> {
    let [trial, _] = virtio_disk_state_files(context, machine);
    fs::read_to_string(trial).ok()
}

/// A disk from after the move boots from virtio, and only from there.
#[test]
fn going_back_to_a_snapshot_from_after_the_move_keeps_the_disk_and_card_on_virtio() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, true);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let tag = make_snapshot(&mut task, "Automatic: before a start", true).unwrap();
    go_back(&mut task, &tag).unwrap();
    assert_eq!(saved_place(&context, &machine), (true, true));
    assert_eq!(trial(&context, &machine), None, "it booted from virtio when the snapshot was taken");
}

/// A disk from before the move has no driver for virtio's disk or card.
#[test]
fn going_back_to_a_snapshot_from_before_the_move_puts_the_disk_and_card_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, false);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let tag = make_snapshot(&mut task, "before", false).unwrap();
    task.machine = Machine { virtio_disk: true, virtio_net: true, ..machine.clone() };
    task.machine.save_disk_place(&context).unwrap();
    go_back(&mut task, &tag).unwrap();
    assert_eq!(saved_place(&context, &machine), (false, false));
    assert!(!task.machine.virtio_disk && !task.machine.virtio_net, "the task's copy goes back too");
}

/// An older app's note says nothing of virtio. A disk on virtio now stays there on a trial that a
/// Windows from before the move can fail without being kept off virtio; the card goes to Intel's.
#[test]
fn a_note_from_before_virtio_was_written_tries_the_disk_on_virtio_and_puts_the_card_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, true);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let tag = make_snapshot(&mut task, "older", false).unwrap();
    let note = snapshot_file(&context, &machine, &tag, ".json");
    fs::write(&note, r#"{"auto":false,"name":"older","nvme":true}"#).unwrap();
    go_back(&mut task, &tag).unwrap();
    assert_eq!(saved_place(&context, &machine), (true, false));
    assert_eq!(trial(&context, &machine).as_deref(), Some("unsure"));
}

/// An older note that doesn't have the disk on NVMe, or a snapshot whose notes keep it off virtio,
/// says the disk was not on virtio then. Nor does an older note put a disk on virtio that isn't now.
#[test]
fn an_older_note_puts_the_disk_on_nvme_when_the_snapshot_says_it_was_not_on_virtio() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, true);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let [_, refused] = virtio_disk_state_files(&context, &machine);
    fs::write(&refused, "did not start\n").unwrap();
    let kept_off = make_snapshot(&mut task, "kept off virtio", false).unwrap();
    fs::remove_file(&refused).unwrap();
    let on_sata = make_snapshot(&mut task, "on SATA", false).unwrap();
    let older = r#"{"name":"x","nvme":true}"#;
    fs::write(snapshot_file(&context, &machine, &kept_off, ".json"), older).unwrap();
    fs::write(snapshot_file(&context, &machine, &on_sata, ".json"), r#"{"name":"y"}"#).unwrap();
    for tag in [&kept_off, &on_sata] {
        task.machine = machine.clone();
        task.machine.save_disk_place(&context).unwrap();
        go_back(&mut task, tag).unwrap();
        assert!(!load(&context, &machine.id).unwrap().virtio_disk, "{tag}");
        assert_eq!(trial(&context, &machine), None, "{tag}");
    }
    task.machine = Machine { virtio_disk: false, ..machine.clone() };
    task.machine.save_disk_place(&context).unwrap();
    fs::write(snapshot_file(&context, &machine, &on_sata, ".json"), older).unwrap();
    go_back(&mut task, &on_sata).unwrap();
    assert!(!load(&context, &machine.id).unwrap().virtio_disk && trial(&context, &machine).is_none());
}
