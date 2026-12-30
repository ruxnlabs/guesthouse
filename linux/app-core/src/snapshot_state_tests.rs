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
    machine.save_whole(context).unwrap();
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
    task.machine.save_whole(&context).unwrap();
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
        task.machine.save_whole(&context).unwrap();
        go_back(&mut task, tag).unwrap();
        assert!(!load(&context, &machine.id).unwrap().virtio_disk, "{tag}");
        assert_eq!(trial(&context, &machine), None, "{tag}");
    }
    task.machine = Machine { virtio_disk: false, ..machine.clone() };
    task.machine.save_whole(&context).unwrap();
    fs::write(snapshot_file(&context, &machine, &on_sata, ".json"), older).unwrap();
    go_back(&mut task, &on_sata).unwrap();
    assert!(!load(&context, &machine.id).unwrap().virtio_disk && trial(&context, &machine).is_none());
}

/// The disk would be the snapshot's by the time the note is missed.
#[test]
fn going_back_is_refused_before_anything_changes_if_a_note_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, true);
    let notes = [gpu_identity::state_file(&context, &machine), display::state_file(&context, &machine)];
    notes.iter().for_each(|note| fs::write(note, "{}").unwrap());
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "go_back", machine.clone());
    let tag = make_snapshot(&mut task, "Mine", false).unwrap();
    let state = snapshot_file(&context, &machine, &tag, ".state");
    let write = |byte: u8| {
        let words = ["-f", "qcow2", "-c", &format!("write -P {byte} 0 64k"), &machine.disk];
        assert!(Command::new("qemu-io").args(words).output().unwrap().status.success());
    };
    let is_still = |byte: u8| {
        let words = ["-f", "qcow2", "-r", "-c", &format!("read -P {byte} 0 64k"), &machine.disk];
        Command::new("qemu-io").args(words).output().unwrap().status.success()
    };
    write(0x22);
    let kept = state.join(name_of(&notes[0]));
    fs::set_permissions(&kept, fs::Permissions::from_mode(0o000)).unwrap();
    let refused = go_back(&mut task, &tag).unwrap_err().0;
    assert!(refused.contains("can't be read") && is_still(0x22), "{refused}");
    fs::set_permissions(&kept, fs::Permissions::from_mode(0o600)).unwrap();
    // A folder or a link by the name of a note is none, and doesn't say that there was none either.
    let mark = state.join(name_of(&notes[1]));
    fs::remove_file(&mark).unwrap();
    fs::create_dir(&mark).unwrap();
    assert!(go_back(&mut task, &tag).unwrap_err().0.contains("is not a file") && is_still(0x22));
    fs::remove_dir(&mark).unwrap();
    std::os::unix::fs::symlink("nowhere", &mark).unwrap();
    assert!(go_back(&mut task, &tag).unwrap_err().0.contains("is not a file") && is_still(0x22));
    fs::remove_file(&mark).unwrap();
    fs::write(&mark, "{}").unwrap();
    go_back(&mut task, &tag).unwrap();
    assert!(!is_still(0x22) && notes[1].is_file());
}

/// It would lack them later, and going back would take them for notes there were none of.
#[test]
fn no_snapshot_is_taken_of_a_throwaway_whose_clean_notes_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { throwaway: true, ..windows(&context, &scratch, true) };
    machine.save_whole(&context).unwrap();
    let note = gpu_identity::state_file(&context, &machine);
    fs::write(&note, "{}").unwrap();
    throwaway::keep_notes(&machine.folder(&context)).unwrap();
    let clean = throwaway::clean_folder(&context, &machine);
    fs::set_permissions(&clean, fs::Permissions::from_mode(0o000)).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
    let refused = make_snapshot(&mut task, "Mine", false);
    fs::set_permissions(&clean, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(refused.unwrap_err().0.contains("can't be read"));
    let tag = make_snapshot(&mut task, "Mine", false).unwrap();
    assert!(snapshot_file(&context, &machine, &tag, ".state").join(name_of(&note)).is_file());
}
