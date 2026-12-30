use super::*;
use crate::actions::Task;
use crate::snapshots::raw::tests::{live_on, native};
use crate::snapshots::{go_back, make_snapshot, snapshot_file};
use crate::testing::{Scratch, scratch_context};
use crate::token_change::plan_token_change;
use crate::vm_host::stand_in::RecordingHost;
use std::os::unix::fs::PermissionsExt;

const FIRST: &str = "11111111111111111111111111111111";
const SECOND: &str = "22222222222222222222222222222222";

struct Rig {
    _scratch: Scratch,
    context: Context,
    machine: Machine,
}

impl Rig {
    fn new() -> Self {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = native(&context);
        let rig = Self { _scratch: scratch, context, machine };
        write(&rig.file("guest.token"), FIRST).unwrap();
        rig
    }

    fn file(&self, name: &str) -> PathBuf {
        self.machine.folder(&self.context).join(name)
    }

    /// The token in use, the waiting one, and whether another change is owed after that.
    fn has(&self) -> (Option<String>, Option<String>, bool) {
        let [token, next] = KEPT_FILES.map(|name| read(&self.file(name)).unwrap());
        (token, next, self.file("guest.token.next.again").exists())
    }

    fn snapshot(&self) -> String {
        let host = RecordingHost::default();
        let mut task = Task::new(&self.context, &host, "take_snapshot", self.machine.clone());
        make_snapshot(&mut task, "Automatic: before a start", true).unwrap()
    }

    fn back_to(&self, tag: &str) {
        let host = RecordingHost::default();
        live_on(&self.context, &self.machine, 2);
        go_back(&mut Task::new(&self.context, &host, "go_back", self.machine.clone()), tag).unwrap();
    }

    fn kept_file(&self, tag: &str, name: &str) -> PathBuf {
        snapshot_file(&self.context, &self.machine, tag, ".state").join(name)
    }
}

/// A copy was made and both were started since, so the copy's guest knew the first token once.
#[test]
fn going_back_to_an_older_windows_goes_back_to_its_token_and_moves_it_on_at_the_next_start() {
    let rig = Rig::new();
    let tag = rig.snapshot();
    let mode = fs::metadata(rig.kept_file(&tag, "guest.token")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    plan_token_change(&rig.context, &rig.machine).unwrap();
    fs::rename(rig.file("guest.token.next"), rig.file("guest.token")).unwrap();
    fs::write(rig.file("guest.token.refused"), "of the other Windows").unwrap();
    let moved_on = rig.has().0.unwrap();
    rig.back_to(&tag);
    let (token, next, again) = rig.has();
    assert_eq!((token.as_deref(), again), (Some(FIRST), false));
    let next = next.expect("another machine may know the first one");
    assert!(next.len() == 2 * TOKEN_BYTES && next != FIRST && next != moved_on, "{next}");
    assert!(!rig.file("guest.token.refused").exists());
    let mode = fs::metadata(rig.file("guest.token")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // Done again, as after a crash, it is as it was.
    rig.back_to(&tag);
    assert_eq!(rig.has(), (Some(FIRST.to_owned()), Some(next), false));
}

#[test]
fn a_change_that_was_waiting_then_waits_again_as_the_guest_may_have_had_it() {
    let rig = Rig::new();
    write(&rig.file("guest.token.next"), SECOND).unwrap();
    let tag = rig.snapshot();
    // The guest took it at its next start.
    fs::rename(rig.file("guest.token.next"), rig.file("guest.token")).unwrap();
    rig.back_to(&tag);
    assert_eq!(rig.has(), (Some(FIRST.to_owned()), Some(SECOND.to_owned()), true));
}

#[test]
fn a_token_that_has_not_changed_since_stays_and_so_does_the_change_owed() {
    let rig = Rig::new();
    let tag = rig.snapshot();
    rig.back_to(&tag);
    assert_eq!(rig.has(), (Some(FIRST.to_owned()), None, false), "nobody else has it");
    write(&rig.file("guest.token.next"), SECOND).unwrap();
    rig.back_to(&tag);
    assert_eq!(rig.has(), (Some(FIRST.to_owned()), Some(SECOND.to_owned()), false));
}

#[test]
fn a_snapshot_from_before_tokens_were_kept_leaves_the_machines_as_they_are() {
    let rig = Rig::new();
    let tag = rig.snapshot();
    fs::remove_file(rig.kept_file(&tag, "guest.token")).unwrap();
    write(&rig.file("guest.token"), SECOND).unwrap();
    rig.back_to(&tag);
    assert_eq!(rig.has(), (Some(SECOND.to_owned()), None, false));
    // Nor does a machine with no agent get one, or a lock for one.
    for name in ["guest.token", "guest.token.lock"] {
        fs::remove_file(rig.file(name)).unwrap();
    }
    let tag = rig.snapshot();
    rig.back_to(&tag);
    assert!(rig.has().0.is_none() && !rig.file("guest.token.lock").exists());
}

/// It is no older snapshot, whose Windows nobody knows the token of.
#[test]
fn going_back_is_refused_before_anything_changes_if_a_token_cannot_be_read() {
    let host = RecordingHost::default();
    for (name, in_snapshot) in [("guest.token", true), ("guest.token.next", true), ("guest.token", false)] {
        let rig = Rig::new();
        write(&rig.file("guest.token.next"), SECOND).unwrap();
        let tag = rig.snapshot();
        write(&rig.file("guest.token"), SECOND).unwrap();
        live_on(&rig.context, &rig.machine, 2);
        let file = if in_snapshot { rig.kept_file(&tag, name) } else { rig.file(name) };
        let readable = fs::metadata(&file).unwrap().permissions();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        let mut task = Task::new(&rig.context, &host, "go_back", rig.machine.clone());
        let refused = go_back(&mut task, &tag).unwrap_err().0;
        assert!(refused.contains("can't be read"), "{refused}");
        assert_eq!(crate::snapshots::raw::tests::time_of(&rig.context, &rig.machine), (2, true));
        // Nor is a snapshot taken without what it would be missing later.
        if !in_snapshot {
            make_snapshot(&mut task, "Another", false).unwrap_err();
            assert_eq!(crate::snapshots::list_snapshots(&rig.context, &rig.machine).len(), 1);
        }
        fs::set_permissions(&file, readable).unwrap();
        go_back(&mut task, &tag).unwrap();
        assert_eq!(rig.has().0.as_deref(), Some(FIRST));
    }
}
