use super::*;
use crate::actions::run_task;
use crate::duplicate::{DELETE_WORD, DUPLICATE_TASK, THROWAWAY_WORD, duplicate};
use crate::library::{NewMachine, create, delete_by_itself};
use crate::machine::Kind;
use crate::machine_save::change_saved;
use crate::processes::stand_in::fake_process;
use crate::remote_access::Access;
use crate::testing::{Scratch, scratch_context};
use crate::throwaway::set_throwaway;
use crate::vm_host::stand_in::RecordingHost;
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;

const LEASE: &str = "0123456789abcdef0123456789abcdef";
const KEEPING_TASKS: [&str; 9] = [
    DUPLICATE_TASK,
    crate::export::EXPORT_TASK,
    "take_snapshot",
    "go_back",
    "delete_snapshot",
    crate::actions::clean_state::REFRESH_CLEAN_TASK,
    "grow",
    "install",
    crate::backend_switch::SWITCH_TASK,
];

fn original(scratch: &Scratch, context: &Context) -> Machine {
    let new = NewMachine {
        name: "Base".into(),
        iso: scratch.write("disc.iso", "disc").display().to_string(),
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
        access: Access::NEW,
    };
    let mut machine = create(context, &new).unwrap();
    machine.allow_mcp = true;
    machine.save(context).unwrap();
    machine
}

/// A copy as a program has one made.
fn leased_copy(scratch: &Scratch, context: &Context) -> Machine {
    let base = original(scratch, context);
    let words = ["Copy", THROWAWAY_WORD, DELETE_WORD, &task_word(LEASE)].map(str::to_owned);
    run_task(context, &RecordingHost::default(), DUPLICATE_TASK, &base.id, &words).unwrap();
    load(context, "copy").unwrap()
}

fn removed_by_lease(context: &Context, machine: &Machine) -> Result<()> {
    delete(context, &machine.which(), Goes::ByLease(LEASE))
}

fn finished(context: &Context) -> crate::throwaway::Finished {
    crate::throwaway::delete_finished(context, true)
}

/// As a program sets its copy's size.
fn set_by_lease(context: &Context, machine: &Machine) -> Result<()> {
    let mut held = hold(context, &machine.which(), LEASE)?;
    held.by = By::Lease;
    (held.machine.cores, held.machine.ram_gib) = (2, 2);
    held.save()
}

fn turn_off(context: &Context, machine: &Machine) -> Result<()> {
    run_task(context, &RecordingHost::default(), "force", &machine.id, &[task_word(LEASE)])
}

/// The machine's VM, which is on for as long as this process is there.
fn start_vm(context: &Context, machine: &Machine) -> std::process::Child {
    let vm = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    let drive = format!("file={},format=qcow2", machine.disk);
    fake_process(context, vm.id(), &[&qemu, "-qmp", &socket, "-drive", &drive], &[], "");
    vm
}

#[test]
fn a_leased_copy_has_its_lease_for_this_user_alone_and_nothing_carries_it_on() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    assert_eq!(of(&context, &copy).unwrap().as_deref(), Some(LEASE));
    assert!(!copy.folder(&context).join(crate::throwaway::DELETE_MARK).exists(), "the note has that too");
    let mode = fs::metadata(copy.folder(&context).join(LEASE_FILE)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let host = RecordingHost::default();
    let mut task = crate::actions::Task::new(&context, &host, DUPLICATE_TASK, copy);
    duplicate(&mut task, "Next", true, false).unwrap();
    assert_eq!(of(&context, &load(&context, "next").unwrap()).unwrap(), None);
}

#[test]
fn only_a_throwaway_copy_gets_a_lease_and_only_one_that_can_be_told_from_others() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let base = original(&scratch, &context);
    let refused = |words: &[&str]| {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        run_task(&context, &RecordingHost::default(), DUPLICATE_TASK, &base.id, &words).unwrap_err().0
    };
    for lease in ["lease=", "lease=abc", "lease=../../0123456789abcdef0123456789abcdef"] {
        assert!(refused(&["Copy", THROWAWAY_WORD, lease]).contains("lease"), "{lease}");
    }
    assert!(refused(&["Copy", &task_word(LEASE)]).contains("throwaway"));
    // A name is never taken for one.
    let named = [task_word(LEASE), THROWAWAY_WORD.to_owned()];
    run_task(&context, &RecordingHost::default(), DUPLICATE_TASK, &base.id, &named).unwrap();
    let (machines, _) = crate::machine::load_all(&context);
    assert_eq!(machines.len(), 2);
    assert!(machines.iter().all(|machine| of(&context, machine).unwrap().is_none()));
}

#[test]
fn whatever_only_somebody_who_keeps_a_copy_does_ends_its_lease_for_good() {
    type Change = fn(&mut Machine);
    let changes: [(&str, Change); 7] = [
        ("name", |machine| machine.name = "Mine".into()),
        ("icon", |machine| machine.icon = Some("desktop".into())),
        ("allow_mcp", |machine| machine.allow_mcp = false),
        ("start_with_pc", |machine| machine.start_with_pc = true),
        ("throwaway", |machine| machine.throwaway = false),
        ("cores", |machine| machine.cores = 2),
        ("share", |machine| machine.share = "/srv".into()),
    ];
    for (what, change) in changes {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let copy = leased_copy(&scratch, &context);
        change_saved(&context, &copy.which(), |machine| {
            change(machine);
            Ok(())
        })
        .unwrap();
        let removed = delete(&context, &copy.which(), Goes::ByLease(LEASE));
        assert!(removed.unwrap_err().0.contains("lease"), "{what}");
        assert!(turn_off(&context, &copy).unwrap_err().0.contains("lease"), "{what}");
        assert!(find(&context, "copy", LEASE).unwrap().is_none(), "{what}");
        assert!(Path::new(&copy.disk).is_file(), "{what}");
    }
    // Each of these as its task does it, even one that then fails.
    for action in KEEPING_TASKS.into_iter().chain(["what a later version calls it"]) {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let copy = leased_copy(&scratch, &context);
        let _ = run_task(&context, &RecordingHost::default(), action, &copy.id, &[String::new()]);
        assert!(find(&context, "copy", LEASE).unwrap().is_none(), "{action}");
    }
}

#[test]
fn throwaway_off_and_on_again_does_not_bring_the_lease_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut copy = leased_copy(&scratch, &context);
    set_throwaway(&context, &mut copy, false).unwrap();
    set_throwaway(&context, &mut copy, true).unwrap();
    assert!(copy.throwaway && find(&context, "copy", LEASE).unwrap().is_none());
    removed_by_lease(&context, &copy).unwrap_err();
    assert!(Path::new(&copy.disk).is_file());
}

/// Such an app writes the settings with no lock, and knows nothing of the note.
#[test]
fn settings_saved_by_an_app_from_before_the_note_end_it_even_if_they_are_the_same_again() {
    type Change = fn(&mut Machine);
    let changes: [(&str, &[Change]); 3] = [
        ("off and on", &[|machine| machine.throwaway = false, |machine| machine.throwaway = true]),
        ("name", &[|machine| machine.name = "Mine".into()]),
        ("nothing", &[|_| {}]),
    ];
    for (what, changes) in changes {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let copy = leased_copy(&scratch, &context);
        note_started(&context, &copy).unwrap();
        assert!(has_run_and_goes(&context, &copy).unwrap());
        let mut old = copy.clone();
        for change in changes {
            change(&mut old);
            old.save_whole(&context).unwrap();
        }
        assert!(finished(&context).deleted.is_empty(), "{what}");
        assert!(find(&context, "copy", LEASE).unwrap().is_none(), "{what}");
        removed_by_lease(&context, &load(&context, "copy").unwrap()).unwrap_err();
        // Nor does a program's own change have it hold again.
        set_by_lease(&context, &old).unwrap_err();
        change_saved(&context, &old.which(), |machine| {
            machine.cores = 2;
            Ok(())
        })
        .unwrap();
        assert!(find(&context, "copy", LEASE).unwrap().is_none(), "{what}");
        assert!(Path::new(&copy.disk).is_file(), "{what}");
    }
}

/// It writes them after the last look, and before the folder is out of the library.
#[test]
fn settings_that_change_as_the_copy_goes_give_it_its_place_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    let looks = Cell::new(0);
    let kept = delete_by_itself(&context, &copy.which(), |machine, at| {
        check_goes(&context, machine, at, Goes::ByLease(LEASE))?;
        looks.set(looks.get() + 1);
        if looks.get() == 1 {
            Machine { name: "Mine".into(), ..machine.clone() }.save_whole(&context)?;
        }
        Ok(())
    });
    assert!(kept.unwrap_err().0.contains("lease") && looks.get() == 1);
    assert_eq!(load(&context, "copy").unwrap().name, "Mine");
    assert!(Path::new(&copy.disk).is_file());
    assert_eq!(crate::machine::sorted_names(&context.paths.machines), ["base", "copy"]);
}

/// Before its run, during it, and once it is over: the lease and the end of the run go together.
#[test]
fn a_copy_its_user_keeps_is_not_deleted_after_its_run_either() {
    for started_first in [false, true] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let copy = leased_copy(&scratch, &context);
        let start = || crate::throwaway::note_started(&context, &copy);
        if started_first {
            start();
        }
        change_saved(&context, &copy.which(), |machine| {
            machine.name = "Mine".into();
            Ok(())
        })
        .unwrap();
        start();
        assert!(finished(&context).deleted.is_empty(), "{started_first}");
        assert!(Path::new(&copy.disk).is_file() && find(&context, "copy", LEASE).unwrap().is_none());
    }
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    crate::throwaway::note_started(&context, &copy);
    set_by_lease(&context, &copy).unwrap();
    assert_eq!(finished(&context).deleted.len(), 1, "what its program sets keeps nothing");
}

#[test]
fn keeping_a_copy_cut_short_anywhere_leaves_it_whole_and_going_or_kept_for_good() {
    for points in 0..4 {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let copy = leased_copy(&scratch, &context);
        crate::throwaway::note_started(&context, &copy);
        let done = crate::cut::run_cut_at(points, || end(&context, &copy).unwrap()).is_some();
        let goes = has_run_and_goes(&context, &copy).unwrap();
        assert_eq!(goes, find(&context, "copy", LEASE).unwrap().is_some(), "both or none at {points}");
        assert!(!(done && goes), "{points}");
    }
}

/// `lease` is a name anybody can give a file.
#[test]
fn a_file_of_somebodys_by_the_notes_name_is_left_as_it_is_and_goes_along() {
    let foreign = ["my flat, 2026", LEASE, "{\"guesthouse\":\"mine\"}", ""];
    for text in foreign {
        for throwaway in [false, true] {
            let scratch = Scratch::new();
            let context = scratch_context(&scratch);
            let mut machine = original(&scratch, &context);
            let theirs = machine.folder(&context).join(LEASE_FILE);
            fs::write(&theirs, text).unwrap();
            if throwaway {
                set_throwaway(&context, &mut machine, true).unwrap();
            }
            machine.name = "Renamed".into();
            machine.save(&context).unwrap();
            end(&context, &machine).unwrap();
            assert_eq!(fs::read_to_string(&theirs).unwrap(), text);
            assert_eq!(of(&context, &machine).unwrap(), None);
            let mut words = vec!["Next".to_owned()];
            let host = RecordingHost::default();
            run_task(&context, &host, DUPLICATE_TASK, &machine.id, &words).unwrap();
            let next = load(&context, "next").unwrap().folder(&context).join(LEASE_FILE);
            assert_eq!(fs::read_to_string(next).unwrap(), text, "a copy has all that is the machine's");
            words = vec!["Leased".into(), THROWAWAY_WORD.into(), task_word(LEASE)];
            run_task(&context, &host, DUPLICATE_TASK, &machine.id, &words).unwrap();
            assert!(find(&context, "leased", LEASE).unwrap().is_some());
        }
    }
    // Nor is what is no file.
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = original(&scratch, &context);
    fs::create_dir(machine.folder(&context).join(LEASE_FILE)).unwrap();
    assert_eq!(file_in(&machine.folder(&context)).unwrap(), None);
}

#[test]
fn a_note_of_a_later_version_lets_nothing_be_deleted_and_is_still_known_for_ours() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    let file = copy.folder(&context).join(LEASE_FILE);
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.replacen('{', "{\"unless\":\"somebody has it open\",", 1)).unwrap();
    assert!(find(&context, "copy", LEASE).unwrap().is_none());
    end(&context, &copy).unwrap();
    assert!(!file.exists());
}

/// Somebody gives the folder another name, or puts a copy of it beside it.
#[test]
fn a_folder_that_was_moved_or_copied_by_hand_is_kept() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    crate::throwaway::note_started(&context, &copy);
    fs::rename(copy.folder(&context), context.paths.machines.join("mine")).unwrap();
    assert!(find(&context, "mine", LEASE).unwrap().is_none());
    let done = std::process::Command::new("cp")
        .args(["-a", "mine", "copy"])
        .current_dir(&context.paths.machines)
        .status();
    assert!(done.unwrap().success());
    assert!(find(&context, "copy", LEASE).unwrap().is_none());
    assert!(finished(&context).deleted.is_empty());
}

#[test]
fn a_programs_own_copy_of_its_copy_leaves_the_lease_and_its_users_does_not() {
    let duplicate = |words: &[&str]| {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let copy = leased_copy(&scratch, &context);
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        run_task(&context, &RecordingHost::default(), DUPLICATE_TASK, &copy.id, &words).unwrap();
        find(&context, "copy", LEASE).unwrap().is_some()
    };
    let other = task_word(&LEASE.replace('0', "f"));
    assert!(duplicate(&["Next", THROWAWAY_WORD, &other]));
    assert!(!duplicate(&["Next", THROWAWAY_WORD]));
    assert!(!duplicate(&["Next", THROWAWAY_WORD, DELETE_WORD]));
    assert!(!duplicate(&[&other, THROWAWAY_WORD]), "a name is no lease");
}

/// Its user is the one who asked for that, and it has no lease that says otherwise.
#[test]
fn a_copy_that_its_user_has_made_to_go_goes_unless_they_keep_it() {
    let copy_that = |change: fn(&mut Machine)| {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let base = original(&scratch, &context);
        let words = ["Copy", THROWAWAY_WORD, DELETE_WORD].map(str::to_owned);
        run_task(&context, &RecordingHost::default(), DUPLICATE_TASK, &base.id, &words).unwrap();
        let mut copy = load(&context, "copy").unwrap();
        change(&mut copy);
        copy.save(&context).unwrap();
        crate::throwaway::note_started(&context, &copy);
        !finished(&context).deleted.is_empty()
    };
    assert!(copy_that(|_| {}));
    assert!(copy_that(|machine| (machine.cores, machine.overlay) = (2, true)));
    assert!(!copy_that(|machine| machine.name = "Mine".into()));
    assert!(!copy_that(|machine| machine.share = "/srv".into()));
}

/// Version 0.26 deletes a copy by this mark alone, so none may be left when its user keeps the copy.
#[test]
fn the_mark_of_an_earlier_version_goes_as_its_copy_is_kept() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = original(&scratch, &context);
    set_throwaway(&context, &mut machine, true).unwrap();
    let mark = machine.folder(&context).join(crate::throwaway::DELETE_MARK);
    fs::write(&mark, "waiting").unwrap();
    crate::throwaway::note_started(&context, &machine);
    assert_eq!(fs::read_to_string(&mark).unwrap(), "waiting", "it is not carried on");
    machine.name = "Mine".into();
    machine.save(&context).unwrap();
    assert!(!mark.exists() && finished(&context) == Default::default(), "they know that they keep it");
    fs::write(&mark, "started").unwrap();
    assert!(end(&context, &machine).unwrap() && !mark.exists());
    fs::write(&mark, "a file of somebody's").unwrap();
    assert!(!end(&context, &machine).unwrap() && mark.exists());
}

/// Its disk is moved to another drive by hand, with a link in its place.
#[test]
fn a_copy_that_has_run_and_is_not_all_in_its_folder_stays_and_its_user_is_told_once() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    crate::throwaway::note_started(&context, &copy);
    let far = scratch.path("far.qcow2");
    fs::rename(&copy.disk, &far).unwrap();
    std::os::unix::fs::symlink(&far, &copy.disk).unwrap();
    // A start tells nobody, so it leaves that to the next look.
    assert_eq!(crate::throwaway::delete_finished(&context, false), Default::default());
    let told = finished(&context);
    assert!(told.deleted.is_empty() && told.stay.len() == 1, "{told:?}");
    assert!(told.stay[0].contains("Copy stays") && told.stay[0].contains(&copy.disk));
    assert_eq!(finished(&context), Default::default());
    assert!(far.is_file() && copy.folder(&context).exists());
}

#[test]
fn a_start_moves_the_disk_of_a_copy_and_leaves_its_note() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    let moved = Machine { virtio_disk: true, ..copy.clone() };
    moved.save_disk_place(&context).unwrap();
    assert!(load(&context, "copy").unwrap().virtio_disk);
    assert!(find(&context, "copy", LEASE).unwrap().is_some());
    // The same by its user is a change like any other.
    change_saved(&context, &copy.which(), |machine| {
        machine.virtio_disk = false;
        Ok(())
    })
    .unwrap();
    assert!(find(&context, "copy", LEASE).unwrap().is_none());
}

#[test]
fn a_choice_that_is_kept_beside_the_settings_ends_a_programs_note_and_leaves_its_users() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    crate::pause::write_settings(&context, &copy, &crate::pause::PauseSettings::default()).unwrap();
    assert!(file_in(&copy.folder(&context)).unwrap().is_none());
    write(&copy.folder(&context), &copy.id, None, true).unwrap();
    crate::pause::write_settings(&context, &copy, &crate::pause::PauseSettings::default()).unwrap();
    assert!(file_in(&copy.folder(&context)).unwrap().is_some());
}

#[test]
fn what_a_program_sets_for_its_copy_leaves_the_lease() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    set_by_lease(&context, &copy).unwrap();
    assert!(find(&context, "copy", LEASE).unwrap().is_some());
    removed_by_lease(&context, &load(&context, "copy").unwrap()).unwrap();
    assert!(!copy.folder(&context).exists());
}

/// Its user makes it one to keep after the first look at it, at the last moment there is before the removal.
#[test]
fn a_copy_made_one_to_keep_between_the_look_and_the_removal_stays() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    assert!(find(&context, "copy", LEASE).unwrap().is_some(), "as the program that removes it sees it");
    set_throwaway(&context, &mut copy.clone(), false).unwrap();
    let removed = delete(&context, &copy.which(), Goes::ByLease(LEASE));
    assert!(removed.unwrap_err().0.contains("lease"));
    assert!(Path::new(&copy.disk).is_file());
}

/// From the look on, its user is told that it goes, rather than that they keep it.
#[test]
fn nobody_makes_it_one_to_keep_once_its_removal_or_its_turning_off_has_begun() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    let held = hold(&context, &copy.which(), LEASE).unwrap();
    let refused = set_throwaway(&context, &mut copy.clone(), false).unwrap_err().0;
    assert!(refused.contains("another program holds it"), "{refused}");
    drop(held);
    let looks = Cell::new(0);
    delete_by_itself(&context, &copy.which(), |machine, at| {
        looks.set(looks.get() + 1);
        assert_eq!(at == machine.folder(&context), looks.get() < 2);
        assert!(Path::new(at).join("disk.qcow2").is_file(), "all of it is there until the last look");
        check_goes(&context, machine, at, Goes::ByLease(LEASE))
    })
    .unwrap();
    assert_eq!(looks.get(), 2, "before its folder goes, and out of the library");
    assert!(set_throwaway(&context, &mut copy.clone(), false).is_err());
}

/// An older app starts it at the last moment, and knows nothing of who holds its settings.
#[test]
fn no_vm_opens_a_disk_of_a_copy_that_is_about_to_go() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    let looks = Cell::new(0);
    delete_by_itself(&context, &copy.which(), |machine, at| {
        looks.set(looks.get() + 1);
        let disk = at.join("disk.qcow2");
        let mut open = std::process::Command::new("qemu-io");
        open.args(["-f", "qcow2", "-c", "length"]).arg(disk);
        assert_eq!(open.output()?.status.success(), looks.get() < 2);
        check_goes(&context, machine, at, Goes::ByLease(LEASE))
    })
    .unwrap();
    assert!(!copy.folder(&context).exists());
}

#[test]
fn a_task_turns_off_only_the_vm_of_a_copy_that_has_the_lease() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    context.make_run_folder(None).unwrap();
    let mut vm = start_vm(&context, &copy);
    change_saved(&context, &copy.which(), |machine| {
        machine.name = "Mine".into();
        Ok(())
    })
    .unwrap();
    assert!(turn_off(&context, &copy).unwrap_err().0.contains("lease"));
    assert!(vm.try_wait().unwrap().is_none(), "it is its user's by now");
    write(&copy.folder(&context), &copy.id, Some(LEASE), false).unwrap();
    // Its process ends, and what this test shows of it as well.
    let shown = context.processes.join(vm.id().to_string());
    let ending = std::thread::spawn(move || {
        let ended = vm.wait();
        fs::remove_dir_all(shown).unwrap();
        ended
    });
    turn_off(&context, &copy).unwrap();
    assert!(!ending.join().unwrap().unwrap().success());
    assert!(!crate::machine_save::is_held(&copy.folder(&context)), "and nobody holds it any more");
}

#[test]
fn another_machine_of_its_id_is_left_alone_and_one_that_can_not_be_read_is_not_taken_for_gone() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&scratch, &context);
    fs::rename(copy.folder(&context), scratch.path("gone")).unwrap();
    assert!(find(&context, "copy", LEASE).unwrap().is_none());
    let other = Machine { throwaway: true, ..Machine::new("copy", "Copy", &copy.disk, &copy.vars) };
    fs::create_dir_all(other.folder(&context)).unwrap();
    other.save(&context).unwrap();
    assert!(find(&context, "copy", LEASE).unwrap().is_none());
    delete(&context, &copy.which(), Goes::ByLease(LEASE)).unwrap_err();
    assert!(turn_off(&context, &other).is_err() && other.folder(&context).exists());

    fs::write(other.folder(&context).join(MACHINE_FILE), "{").unwrap();
    find(&context, "copy", LEASE).unwrap_err();
    fs::rename(&context.paths.machines, scratch.path("not-mounted")).unwrap();
    find(&context, "copy", LEASE).unwrap_err();
}

#[test]
fn a_removal_cut_short_anywhere_is_gone_on_with_by_the_same_lease() {
    for points in 0..10 {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let copy = leased_copy(&scratch, &context);
        fs::write(copy.folder(&context).join("notes"), "").unwrap();
        if crate::cut::run_cut_at(points, || removed_by_lease(&context, &copy)).is_some() {
            assert!(points > 1 && !copy.folder(&context).exists());
            return;
        }
        // It is there whole, or gone.
        if let Some(left) = find(&context, "copy", LEASE).unwrap() {
            assert!(Path::new(&left.disk).is_file() && left.which() == copy.which(), "{points}");
            removed_by_lease(&context, &left).unwrap();
        }
        crate::duplicate::sweep_abandoned(&context);
        assert_eq!(crate::machine::sorted_names(&context.paths.machines), ["base"], "{points}");
    }
    panic!("it never came to its end");
}
