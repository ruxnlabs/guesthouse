use super::*;
use crate::host_drives::tests::pc_with_a_disk;
use crate::machine::{Drive, load};

const DISK: &str = "ata-Samsung_SSD_860_S3Z";

fn refused(context: &Context, words: &str) -> String {
    match said(context, words).1 {
        Err(Problem::Failed(failure)) => failure.0,
        other => panic!("{words:?} gave {other:?}"),
    }
}

/// Whether `show` gives the setting this value.
fn has_line(shown: &str, key: &str, value: &str) -> bool {
    shown
        .lines()
        .any(|line| line.split_once(' ').is_some_and(|(name, rest)| name == key && rest.trim() == value))
}

/// A PC with one disk, and a Windows machine that starts from it.
fn on_drive(scratch: &Scratch) -> Context {
    let context = pc_with_a_disk(scratch);
    make(&context, "win", "Win", Kind::Windows);
    let (out, result) = said(&context, &format!("set win system-drive {DISK}"));
    assert_eq!(result, Ok(()), "{out}");
    assert!(out.starts_with(&format!("system-drive is now {DISK}.\n")), "{out}");
    assert!(out.contains("NVAPI wrapper is off") && out.contains("set win dlss on"), "{out}");
    context
}

#[test]
fn the_system_drive_is_set_shown_and_cleared() {
    let scratch = Scratch::new();
    let context = on_drive(&scratch);
    let shown = said(&context, "show win").0;
    assert!(has_line(&shown, "system-drive", DISK), "{shown}");
    assert!(has_line(&shown, "auto-snapshot", "none, as it starts from a drive"), "{shown}");
    assert_eq!(said(&context, "set win system-drive none").0, "system-drive is now none.\n");
    assert_eq!(load(&context, "win").unwrap().system_drive, None);
    assert!(has_line(&said(&context, "show win").0, "system-drive", "none"));
}

#[test]
fn only_a_windows_machine_that_is_off_gets_one() {
    let scratch = Scratch::new();
    let context = pc_with_a_disk(&scratch);
    make(&context, "box", "Box", Kind::Plain);
    assert!(
        refused(&context, &format!("set box system-drive {DISK}")).contains("only for a Windows machine")
    );
    let win = make(&context, "win", "Win", Kind::Windows);
    running(&context, &win, 4242);
    assert!(refused(&context, &format!("set win system-drive {DISK}")).contains("must be off"));
}

#[test]
fn what_needs_a_disk_image_is_refused_in_words() {
    let scratch = Scratch::new();
    let context = on_drive(&scratch);
    let to = scratch.path("win.ghx").display().to_string();
    for command in [
        "snapshots win".to_owned(),
        "take-snapshot win Before".to_owned(),
        "delete-snapshot win Before --yes".to_owned(),
        "go-back win".to_owned(),
        "set win throwaway on".to_owned(),
        "set win auto-snapshot on".to_owned(),
        "set win backing-files /b/base.qcow2".to_owned(),
        "set win backing-files none".to_owned(),
        "duplicate win".to_owned(),
        format!("export win {to}"),
    ] {
        let said = refused(&context, &command);
        assert!(
            said.starts_with(&format!("Win starts from the drive {DISK}, not a disk image")),
            "{command}: {said}"
        );
    }
    assert_eq!(load(&context, "win").unwrap().system_drive, Some(Drive { id: DISK.into() }));
}

#[test]
fn the_command_for_other_tools_opens_the_drive_by_its_name() {
    let scratch = Scratch::new();
    let context = on_drive(&scratch);
    let out = said(&context, "command win").0;
    let node = format!(
        "driver=host_device,node-name=hd0,filename={}/{DISK},cache.direct=on,discard=unmap",
        context.drive_ids.display()
    );
    assert!(out.contains(&node), "{out}");
    assert!(!out.contains("/d/win") && !out.contains("fdset/40"), "{out}");
    assert!(out.contains("# Here nothing stops that: don't mount a drive while QEMU has it."), "{out}");
    assert!(out.contains("must be able to read and write it."), "{out}");
}
