use super::*;
use crate::actions::tests::{plain_task_context, with_vm_running};
use crate::context::Context;
use crate::library::{NewMachine, create};
use crate::machine::{Kind, Machine};
use crate::snapshots::list_snapshots;
use crate::testing::Scratch;
use crate::throwaway::{clean_folder, set_throwaway};
use crate::vm_args::VmPlan;
use crate::vm_host::VmHost;
use std::process::Command;
use std::sync::Mutex;

const NOTE: &str = "display.json";

fn fill(disk: &str, byte: u8) {
    let write = format!("write -P {byte} 0 64k");
    let done = Command::new("qemu-io").args(["-f", "qcow2", "-c", &write, disk]).output().unwrap();
    assert!(done.status.success());
}

fn holds(disk: &str, byte: u8) -> bool {
    let read = format!("read -P {byte} 0 64k");
    Command::new("qemu-io").args(["-f", "qcow2", "-r", "-c", &read, disk]).output().unwrap().status.success()
}

/// A throwaway whose clean disk holds 0x11, with a clean note that says "clean".
fn throwaway(context: &Context, scratch: &Scratch) -> Machine {
    let iso = scratch.write("linux.iso", "disc").display().to_string();
    let new = NewMachine {
        name: "Clean".into(),
        iso,
        kind: Kind::Plain,
        windows_disc: false,
        cores: 1,
        ram_gib: 1,
        disk_gib: 1,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: crate::remote_access::Access::NEW,
    };
    let mut machine = create(context, &new).unwrap();
    fill(&machine.disk, 0x11);
    fs::write(machine.folder(context).join(NOTE), "clean").unwrap();
    set_throwaway(context, &mut machine, true).unwrap();
    // What the last run left beside its settings, which the refresh must not take for the clean state.
    fs::write(machine.folder(context).join(NOTE), "last run").unwrap();
    machine
}

/// A VM whose run writes 0x22 to the disk it is given and a note beside the settings, and is then
/// up, or gone if `stays` is false.
struct Run<'a> {
    context: &'a Context,
    stays: bool,
    disks: Mutex<Vec<String>>,
}

impl VmHost for Run<'_> {
    fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()> {
        self.disks.lock().unwrap().push(plan.disk.clone());
        fill(&plan.disk, 0x22);
        fs::write(machine.folder(self.context).join(NOTE), "refreshed").unwrap();
        if self.stays {
            with_vm_running(self.context);
        }
        Ok(())
    }

    fn stop(&self, _machine: &Machine, _seconds: u64) -> Result<Stopped> {
        Ok(Stopped::Cleanly)
    }

    fn release(&self) -> Result<()> {
        Ok(())
    }
}

fn clean_note(context: &Context, machine: &Machine) -> String {
    fs::read_to_string(clean_folder(context, machine).join(NOTE)).unwrap()
}

#[test]
fn only_a_throwaway_has_a_clean_state_to_refresh() {
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let mut machine = throwaway(&context, &scratch);
    set_throwaway(&context, &mut machine, false).unwrap();
    let host = Run { context: &context, stays: true, disks: Mutex::default() };
    let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, machine);
    assert_eq!(refresh_clean_state(&mut task).unwrap_err().0, NOT_A_THROWAWAY);
    assert!(host.disks.lock().unwrap().is_empty());
}

#[test]
fn the_run_writes_to_the_disk_itself_and_that_is_the_clean_state_after() {
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let machine = throwaway(&context, &scratch);
    let host = Run { context: &context, stays: true, disks: Mutex::default() };
    let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, machine.clone());
    refresh_clean_state(&mut task).unwrap();
    assert_eq!(
        *host.disks.lock().unwrap(),
        std::slice::from_ref(&machine.disk),
        "its own disk, not an overlay"
    );
    assert!(holds(&machine.disk, 0x22));
    assert_eq!(clean_note(&context, &machine), "refreshed", "the run's notes are the clean ones now");
    assert!(task.machine.throwaway, "it stays a throwaway");
    assert!(crate::machine::load(&context, &machine.id).unwrap().throwaway);
    assert!(list_snapshots(&context, &machine).is_empty(), "the snapshot taken before goes");
    assert!(!machine.folder(&context).join(MARK_FILE).exists());
}

#[test]
fn refreshing_a_clean_state_carries_or_reverts_the_sealed_agent_note() {
    struct MarkingRun<'a>(&'a Context, bool);
    impl VmHost for MarkingRun<'_> {
        fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()> {
            fill(&plan.disk, 0x22);
            crate::agent_link::write_mark(self.0, machine)?;
            if self.1 {
                with_vm_running(self.0);
            }
            Ok(())
        }
        fn stop(&self, _machine: &Machine, _seconds: u64) -> Result<Stopped> {
            Ok(Stopped::Cleanly)
        }
        fn release(&self) -> Result<()> {
            Ok(())
        }
    }

    // Successful refresh carries `agent-v2` into `throwaway-clean`.
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let machine = throwaway(&context, &scratch);
    let host = MarkingRun(&context, true);
    let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, machine.clone());
    refresh_clean_state(&mut task).unwrap();
    assert!(clean_folder(&context, &machine).join("agent-v2").is_file());

    // Failed refresh reverts `throwaway-clean` back to having no `agent-v2`.
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let machine = throwaway(&context, &scratch);
    let host = MarkingRun(&context, false);
    let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, machine.clone());
    assert!(refresh_clean_state(&mut task).is_err());
    assert!(!clean_folder(&context, &machine).join("agent-v2").exists());
}

#[test]
fn a_refresh_that_fails_leaves_the_old_clean_state() {
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let machine = throwaway(&context, &scratch);
    let host = Run { context: &context, stays: false, disks: Mutex::default() };
    let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, machine.clone());
    let failure = refresh_clean_state(&mut task).unwrap_err();
    assert!(failure.0.ends_with(KEPT), "{}", failure.0);
    assert!(holds(&machine.disk, 0x11), "the disk is the old clean state");
    assert_eq!(clean_note(&context, &machine), "clean");
    assert!(task.machine.throwaway);
    assert!(list_snapshots(&context, &machine).is_empty());
    assert!(!machine.folder(&context).join(MARK_FILE).exists());
}

#[test]
fn a_refresh_that_fails_puts_the_disk_back_on_the_controller_it_had() {
    /// Its start moves the disk, as one of an ordinary Windows machine does, and then fails.
    struct Moves<'a>(&'a Context);
    impl VmHost for Moves<'_> {
        fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()> {
            fill(&plan.disk, 0x22);
            let mut moved = machine.clone();
            moved.nvme = !machine.nvme;
            moved.save_disk_place(self.0)
        }

        fn stop(&self, _machine: &Machine, _seconds: u64) -> Result<Stopped> {
            Ok(Stopped::Cleanly)
        }

        fn release(&self) -> Result<()> {
            Ok(())
        }
    }
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let machine = throwaway(&context, &scratch);
    let host = Moves(&context);
    let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, machine.clone());
    refresh_clean_state(&mut task).unwrap_err();
    assert!(holds(&machine.disk, 0x11));
    assert_eq!(load(&context, &machine.id).unwrap().nvme, machine.nvme, "the disk's Windows starts from it");
    assert_eq!(task.machine.nvme, machine.nvme);
}

/// Its own start is one step of the refresh, which has a snapshot behind it already.
#[test]
fn a_refresh_of_one_set_to_a_snapshot_before_every_start_takes_none_and_keeps_its_way_back() {
    for stays in [true, false] {
        let scratch = Scratch::new();
        let context = plain_task_context(&scratch);
        let mut machine = throwaway(&context, &scratch);
        machine.start_snapshots = 1;
        machine.save(&context).unwrap();
        // From a start that failed before it was a throwaway.
        let waits = record::Record {
            tag: "guesthouse-0a1b2c3d".into(),
            name: "Automatic: before a start".into(),
            pending: true,
            ..record::Record::default()
        };
        record::write(&context, &machine, &waits).unwrap();
        let host = Run { context: &context, stays, disks: Mutex::default() };
        let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, machine.clone());
        let done = refresh_clean_state(&mut task);
        assert_eq!(done.is_ok(), stays, "{done:?}");
        assert!(holds(&machine.disk, if stays { 0x22 } else { 0x11 }));
        assert!(list_snapshots(&context, &machine).is_empty());
        assert!(!machine.folder(&context).join(MARK_FILE).exists());
        assert_eq!(record::read(&context, &machine), waits);
        assert_eq!(crate::machine::load(&context, &machine.id).unwrap(), machine);
    }
}

/// The machine went back to a snapshot, and that is the disk the failed refresh puts back.
#[test]
fn a_disk_that_is_a_snapshot_is_it_still_after_a_refresh_that_failed() {
    for touched in [false, true] {
        let scratch = Scratch::new();
        let context = plain_task_context(&scratch);
        let machine = throwaway(&context, &scratch);
        let back = record::BackTo {
            tag: "guesthouse-0a1b2c3d".into(),
            name: "Mine".into(),
            written: record::disk_written(&machine).unwrap(),
        };
        let known = record::Record { back_to: Some(back), ..record::Record::default() };
        record::write(&context, &machine, &known).unwrap();
        if touched {
            fill(&machine.disk, 0x11);
        }
        let host = Run { context: &context, stays: false, disks: Mutex::default() };
        refresh_clean_state(&mut Task::new(&context, &host, REFRESH_CLEAN_TASK, machine.clone()))
            .unwrap_err();
        assert!(holds(&machine.disk, 0x11));
        assert_eq!(record::is_back(&context, &machine), !touched);
    }
}

#[test]
fn a_clean_state_with_no_way_back_to_it_is_not_refreshed() {
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let machine = throwaway(&context, &scratch);
    let native =
        Machine { disk: "/dev/null".into(), vmm_backend: crate::vmm_backend::VmmBackend::Native, ..machine };
    let host = Run { context: &context, stays: true, disks: Mutex::default() };
    let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, native);
    let refused = refresh_clean_state(&mut task).unwrap_err().0;
    assert_eq!(refused, format!("{} {KEPT}", crate::native_limits::NO_SNAPSHOTS));
    assert!(host.disks.lock().unwrap().is_empty(), "nothing was started");
}

/// The app went while a refresh ran: the next start of the throwaway goes back first.
#[test]
fn a_refresh_cut_short_is_put_back_before_the_next_run() {
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let machine = throwaway(&context, &scratch);
    let host = Run { context: &context, stays: false, disks: Mutex::default() };
    let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, machine.clone());
    let tag = make_snapshot(&mut task, SNAPSHOT_NAME, true).unwrap();
    fs::write(machine.folder(&context).join(MARK_FILE), &tag).unwrap();
    fill(&machine.disk, 0x22);
    put_back_cut_short(&mut task).unwrap();
    assert!(holds(&machine.disk, 0x11));
    assert!(list_snapshots(&context, &machine).is_empty());
    assert!(!machine.folder(&context).join(MARK_FILE).exists());
    put_back_cut_short(&mut task).unwrap();
}

/// Its disk is the snapshot its user went back to, and is it again once the refresh is undone, so the next
/// start as an ordinary machine takes none in place of the one there is.
#[test]
fn a_refresh_cut_short_leaves_the_disk_the_snapshot_it_was() {
    for touched in [false, true] {
        let scratch = Scratch::new();
        let context = plain_task_context(&scratch);
        let machine = throwaway(&context, &scratch);
        let back = record::BackTo {
            tag: "guesthouse-0a1b2c3d".into(),
            name: "Mine".into(),
            written: record::disk_written(&machine).unwrap(),
        };
        let known = record::Record { back_to: Some(back), ..record::Record::default() };
        record::write(&context, &machine, &known).unwrap();
        if touched {
            fill(&machine.disk, 0x11);
        }
        let host = Dies;
        let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, machine.clone());
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| refresh_clean_state(&mut task)));
        assert!(died.is_err() && holds(&machine.disk, 0x22));
        let host = Run { context: &context, stays: false, disks: Mutex::default() };
        put_back_cut_short(&mut Task::new(&context, &host, "start", machine.clone())).unwrap();
        assert!(holds(&machine.disk, 0x11));
        assert_eq!(record::is_back(&context, &machine), !touched);
    }
}

/// The task ends with the PC once its VM has written to the disk.
struct Dies;

impl VmHost for Dies {
    fn start(&self, plan: &VmPlan, _machine: &Machine) -> Result<()> {
        fill(&plan.disk, 0x22);
        std::panic::resume_unwind(Box::new("the PC went off"))
    }

    fn stop(&self, _machine: &Machine, _seconds: u64) -> Result<Stopped> {
        Ok(Stopped::Cleanly)
    }

    fn release(&self) -> Result<()> {
        Ok(())
    }
}

/// The app or the PC goes while a refresh that failed is undone, at any moment of it and then once more.
#[test]
fn undoing_a_refresh_is_gone_on_with_wherever_it_was_cut_short() {
    const MOST_POINTS: usize = 20;
    for points in 0..MOST_POINTS {
        let scratch = Scratch::new();
        let context = plain_task_context(&scratch);
        let machine = throwaway(&context, &scratch);
        let host = Run { context: &context, stays: false, disks: Mutex::default() };
        let mut task = Task::new(&context, &host, "go_back", machine.clone());
        let mine = make_snapshot(&mut task, "Mine", false).unwrap();
        go_back(&mut task, &mine).unwrap();
        let refresh = || {
            let mut task = Task::new(&context, &host, REFRESH_CLEAN_TASK, load(&context, "clean").unwrap());
            refresh_clean_state(&mut task).unwrap_err();
        };
        let done = cut::run_cut_at(points, refresh).is_some();
        let mut next = Task::new(&context, &host, "start", load(&context, "clean").unwrap());
        cut::run_cut_at(points % 5, || put_back_cut_short(&mut next).unwrap());
        // Any task goes on with it, before it does anything of its own.
        let mut last = Task::new(&context, &host, "take_snapshot", load(&context, "clean").unwrap());
        super::super::finish_all_cut_short(&mut last).unwrap();
        assert!(cut_short(&context, &machine).unwrap().is_none(), "cut at {points}");
        assert!(holds(&machine.disk, 0x11), "cut at {points}");
        assert_eq!(clean_note(&context, &machine), "clean");
        let known = record::read(&context, &machine).back_to.expect("it is what its user went back to");
        assert_eq!(known.tag, mine, "cut at {points}");
        assert!(record::is_back(&context, &machine), "cut at {points}");
        let left: Vec<String> = list_snapshots(&context, &machine).into_iter().map(|kept| kept.tag).collect();
        assert_eq!(left, [mine], "cut at {points}");
        if done {
            assert!(points > 3);
            return;
        }
    }
    panic!("it has more places to be cut at than were tried");
}

/// The app or the PC went while the refresh was at work on the disk, and with it part of what is needed to go
/// back. Nobody can say then that the disk is back already.
#[test]
fn a_refresh_whose_snapshot_cannot_be_used_leaves_the_disk_and_its_mark_as_they_are() {
    for lost in ["note", "empty note", "half a note", "firmware", "mark's words", "record"] {
        let scratch = Scratch::new();
        let context = plain_task_context(&scratch);
        let machine = throwaway(&context, &scratch);
        let mut task = Task::new(&context, &Dies, REFRESH_CLEAN_TASK, machine.clone());
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| refresh_clean_state(&mut task)));
        assert!(died.is_err() && holds(&machine.disk, 0x22));
        let mark = mark_file(&task);
        let tag = fs::read_to_string(&mark).unwrap();
        let beside = |ending: &str| crate::snapshots::snapshot_file(&context, &machine, &tag, ending);
        let (file, left) = match lost {
            "note" => (beside(".json"), None),
            "empty note" => (beside(".json"), Some("")),
            "half a note" => (beside(".json"), Some("{\"name\": ")),
            "firmware" => (beside(".fd"), None),
            "mark's words" => (mark.clone(), Some("")),
            _ => (machine.folder(&context).join("clean-refresh-record.json"), Some("{")),
        };
        let whole = fs::read(&file).unwrap();
        match left {
            Some(left) => fs::write(&file, left).unwrap(),
            None => fs::remove_file(&file).unwrap(),
        }
        let mut next = Task::new(&context, &Dies, "start", machine.clone());
        for _ in 0..2 {
            put_back_cut_short(&mut next).unwrap_err();
            assert!(mark.exists() && holds(&machine.disk, 0x22), "{lost}");
            assert!(!record::is_back(&context, &machine), "{lost}");
        }
        fs::write(&file, whole).unwrap();
        put_back_cut_short(&mut next).unwrap();
        assert!(!mark.exists() && holds(&machine.disk, 0x11), "{lost}");
        assert!(list_snapshots(&context, &machine).is_empty());
    }
}

/// The mark is from a version that didn't note how far it was, or its snapshot was deleted by hand.
#[test]
fn a_mark_whose_snapshot_is_gone_says_what_to_do_and_stays() {
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let machine = throwaway(&context, &scratch);
    let host = Run { context: &context, stays: false, disks: Mutex::default() };
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let mark = mark_file(&task);
    fs::write(&mark, "guesthouse-0a1b2c3d").unwrap();
    assert!(set_throwaway(&context, &mut machine.clone(), false).is_err(), "it is put right first");
    let refused = put_back_cut_short(&mut task).unwrap_err().0;
    assert!(refused.contains(&format!("move {} away", mark.display())), "{refused}");
    assert!(mark.exists() && holds(&machine.disk, 0x11));
    // A note of another refresh says nothing of this one.
    record::note_put_back(&context, &machine, "guesthouse-99999999").unwrap();
    put_back_cut_short(&mut task).unwrap_err();
    fs::rename(&mark, scratch.path("away")).unwrap();
    put_back_cut_short(&mut task).unwrap();
}

/// Its entry is removed at the same time, whose automatic snapshots would go first.
#[test]
fn a_refresh_keeps_its_way_back_whoever_wants_to_remove_the_machine_meanwhile() {
    struct Removes<'a>(&'a Context, crate::library::Removal);
    impl VmHost for Removes<'_> {
        fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()> {
            fill(&plan.disk, 0x22);
            let refused = crate::library::remove_entry(self.0, &self.1).unwrap_err().0;
            assert!(refused.contains("Shut the VM down"), "{refused}");
            assert_eq!(list_snapshots(self.0, machine).len(), 1);
            Err(Failure::new("it did not start"))
        }

        fn stop(&self, _machine: &Machine, _seconds: u64) -> Result<Stopped> {
            Ok(Stopped::Cleanly)
        }

        fn release(&self) -> Result<()> {
            Ok(())
        }
    }
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let mut machine = throwaway(&context, &scratch);
    let disk = scratch.path("external.qcow2");
    fs::rename(&machine.disk, &disk).unwrap();
    machine.disk = disk.display().to_string();
    machine.save_whole(&context).unwrap();
    let agreed = crate::library::Removal::of(&context, &machine);
    let host = Removes(&context, agreed.clone());
    // As the task program does, whose record says that it is at work.
    let program = context.paths.binary(crate::tasks::TASK_PROGRAM).display().to_string();
    let words = [&*program, REFRESH_CLEAN_TASK, "clean"];
    crate::processes::stand_in::fake_process(&context, std::process::id(), &words, &[], "");
    crate::actions::run_task(&context, &host, REFRESH_CLEAN_TASK, "clean", &[]).unwrap_err();
    assert!(holds(&machine.disk, 0x11));
    assert!(cut_short(&context, &machine).unwrap().is_none());
    // Nor does an entry go whose disk is half changed: it stays, and nobody could put it right any more.
    fs::write(machine.folder(&context).join(MARK_FILE), "guesthouse-0a1b2c3d").unwrap();
    let refused = crate::library::remove_entry(&context, &agreed).unwrap_err().0;
    assert!(refused.contains("was cut short"), "{refused}");
}
