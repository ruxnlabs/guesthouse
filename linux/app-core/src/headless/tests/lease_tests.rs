use super::*;
use crate::lease::{self, LEASE_FILE};
use crate::machine::load;
use serde_json::Value;
use std::path::Path;
use std::process::{Child, Command};

const LEASE: &str = "0123456789abcdef0123456789abcdef";

/// A throwaway copy with a lease, with files enough to be removed.
fn leased_copy(context: &Context) -> Machine {
    let folder = context.paths.machines.join("copy");
    fs::create_dir_all(&folder).unwrap();
    for file in ["disk.qcow2", "vars.fd"] {
        fs::write(folder.join(file), "").unwrap();
    }
    let own = |file: &str| folder.join(file).display().to_string();
    let machine = Machine {
        kind: Kind::Plain,
        throwaway: true,
        ..Machine::new("copy", "Copy", &own("disk.qcow2"), &own("vars.fd"))
    };
    machine.save(context).unwrap();
    lease::write(&folder, "copy", Some(LEASE), false).unwrap();
    load(context, "copy").unwrap()
}

fn answered(context: &Context, command: &str) -> (Value, std::result::Result<(), Problem>) {
    let (out, _, result) = said_io(context, command);
    (serde_json::from_str(&out).unwrap_or(Value::Null), result)
}

fn has_ended(context: &Context, command: &str) -> bool {
    let (json, result) = answered(context, command);
    matches!(result, Err(Problem::LeaseEnded(_)))
        && json["error"] == "lease_ended"
        && json["machines"] == context.paths.machines.display().to_string()
}

fn vm_of(context: &Context, machine: &Machine) -> Child {
    let vm = Command::new("sleep").arg("60").spawn().unwrap();
    running(context, machine, vm.id());
    vm
}

#[test]
fn a_lease_is_checked_like_the_other_words() {
    for typed in ["off copy --lease abc", "remove copy --lease new", "duplicate a --throwaway --lease 1"] {
        assert!(usage_of(typed).contains("--lease takes 32 to 64 digits"), "{typed}");
    }
    assert!(usage_of("off copy --lease").contains("--lease needs a value."));
    assert!(usage_of("duplicate a --lease new").contains("--lease is for a --throwaway copy."));
    assert!(usage_of("stop copy --lease new").contains("stop has no option --lease."));
}

#[test]
fn a_copy_is_removed_by_its_lease_and_by_no_other() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&context);
    assert_eq!(answered(&context, "show copy --json").0["lease"], LEASE);
    let other = LEASE.replace('0', "f");
    assert!(has_ended(&context, &format!("remove copy --yes --lease {other} --json")));
    assert!(has_ended(&context, &format!("off copy --lease {other} --json")));
    let (asked, result) = answered(&context, &format!("remove copy --lease {LEASE} --json"));
    assert!(result.is_err() && asked["error"] == "confirmation_required");
    assert!(copy.folder(&context).exists());
    let (off, result) = answered(&context, &format!("off copy --lease {LEASE} --json"));
    assert_eq!((result, &off["already_off"]), (Ok(()), &Value::Bool(true)));
    let (gone, result) = answered(&context, &format!("remove copy --yes --lease {LEASE} --json"));
    assert_eq!((result, &gone["removed"]), (Ok(()), &Value::Bool(true)));
    assert!(!copy.folder(&context).exists());
    assert!(has_ended(&context, &format!("remove copy --yes --lease {LEASE} --json")), "it is gone");
    // Another machine that is called as the copy's id was is not meant.
    make(&context, "precious", "copy", Kind::Plain);
    assert!(has_ended(&context, &format!("remove copy --yes --lease {LEASE} --json")));
    assert!(has_ended(&context, &format!("off copy --lease {LEASE} --json")));
}

#[test]
fn a_copy_that_somebody_keeps_is_not_removed_and_not_turned_off() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&context);
    for value in ["off", "on"] {
        assert_eq!(said(&context, &format!("set copy throwaway {value}")).1, Ok(()));
        assert!(has_ended(&context, &format!("remove copy --yes --lease {LEASE} --json")), "{value}");
        assert!(has_ended(&context, &format!("off copy --lease {LEASE} --json")), "{value}");
    }
    assert!(Path::new(&copy.disk).exists());
}

/// The id is another machine's by then, which must not be told that it was set.
#[test]
fn a_program_sets_only_a_copy_that_has_its_lease() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&context);
    let set = format!("set copy cores 3 --lease {LEASE} --json");
    let (json, result) = answered(&context, &set);
    assert_eq!((result, &json["value"]), (Ok(()), &Value::from("3")), "{json}");
    assert_eq!(answered(&context, "show copy --json").0["lease"], LEASE, "it says nothing of its being kept");
    fs::remove_dir_all(copy.folder(&context)).unwrap();
    make(&context, "copy", "Copy", Kind::Plain);
    let before = load(&context, "copy").unwrap();
    assert!(has_ended(&context, &set));
    assert_eq!(load(&context, "copy").unwrap(), before);
    for typed in ["set copy name Mine", "set copy throwaway off", "set copy backend native"] {
        let usage = usage_of(&format!("{typed} --lease {LEASE}"));
        assert!(usage.contains("--lease is only for cores, ram, vram."), "{typed}");
    }
}

/// What can't be told now is asked again later, so it must not pass for a lease that has ended.
#[test]
fn a_running_copy_or_one_that_can_not_be_read_fails_as_ever() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&context);
    let mut vm = vm_of(&context, &copy);
    let remove = format!("remove copy --yes --lease {LEASE} --json");
    let (json, result) = answered(&context, &remove);
    assert!(matches!(result, Err(Problem::Failed(_))) && json["error"] == "failed", "{json}");
    vm.kill().unwrap();
    vm.wait().unwrap();
    fs::write(copy.folder(&context).join("machine.json"), "{").unwrap();
    assert!(matches!(answered(&context, &remove).1, Err(Problem::Failed(_))));
    assert!(copy.folder(&context).join(LEASE_FILE).exists());
}

/// Its user keeps it right after `guesthouse-vm` had a look and before its task does the work.
#[test]
fn a_running_copy_kept_after_the_look_is_not_turned_off() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let copy = leased_copy(&context);
    context.make_run_folder(None).unwrap();
    let mut vm = vm_of(&context, &copy);
    let word = lease::task_word(LEASE);
    // What the task is told, and by it the task is run here once the name has changed.
    let asked = scratch.path("asked");
    scratch.program("program/guesthouse-task", &format!("#!/bin/sh\necho \"$@\" > '{}'\n", asked.display()));
    let _ = said(&context, &format!("off copy --lease {LEASE}"));
    let shown = (0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        fs::read_to_string(&asked).is_ok_and(|text| text == format!("force copy {word}\n"))
    });
    assert!(shown);
    crate::machine_save::change_saved(&context, &copy.which(), |machine| {
        machine.name = "Mine".into();
        Ok(())
    })
    .unwrap();
    context.processes = scratch.path("proc");
    let host = crate::vm_host::stand_in::RecordingHost::default();
    let refused = crate::actions::run_task(&context, &host, "force", "copy", &[word]).unwrap_err();
    assert!(refused.0.contains("lease"), "{refused}");
    assert!(vm.try_wait().unwrap().is_none());
    assert!(has_ended(&context, &format!("off copy --lease {LEASE} --json")));
    vm.kill().unwrap();
    vm.wait().unwrap();
}

/// A copy or an export of it is for whoever keeps it, and their task has just begun.
#[test]
fn a_task_for_a_machine_to_keep_is_not_cut_short_by_the_lease() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = leased_copy(&context);
    context.make_run_folder(None).unwrap();
    let mut task = Command::new("sleep").arg("60").spawn().unwrap();
    let program = context.paths.binary(crate::tasks::TASK_PROGRAM).display().to_string();
    fake_process(&context, task.id(), &[&program, "export", &copy.id], &[], "");
    let record = TaskRecord {
        action: "export".into(),
        machine: copy.id.clone(),
        pid: task.id(),
        step: "Getting ready".into(),
        ..TaskRecord::default()
    };
    write_task(&context, Some(slots::first()), &record).unwrap();
    let (json, result) = answered(&context, &format!("off copy --lease {LEASE} --json"));
    assert!(matches!(result, Err(Problem::Failed(_))), "{json}");
    assert!(task.try_wait().unwrap().is_none());
    task.kill().unwrap();
    task.wait().unwrap();
}

#[test]
fn a_chosen_lease_or_a_new_one_goes_to_the_task_and_is_said() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    watching_real_tasks(&mut context);
    let copy = leased_copy(&context);
    let made = Command::new("qemu-img").args(["create", "-q", "-f", "qcow2", &copy.disk, "1M"]).status();
    assert!(made.unwrap().success());
    fs::remove_file(context.paths.machines.join("copy").join(LEASE_FILE)).unwrap();
    let asked = scratch.path("asked");
    scratch.program("program/guesthouse-task", &format!("#!/bin/sh\necho \"$@\" > '{}'\n", asked.display()));
    let mut before = String::new();
    for given in [LEASE, "new", "new"] {
        let _ = fs::remove_file(&asked);
        let ask = format!("duplicate copy --name Next --throwaway --lease {given} --no-wait --json");
        let (json, result) = answered(&context, &ask);
        assert_eq!(result, Ok(()), "{json}");
        let said = json["lease"].as_str().unwrap().to_owned();
        assert!(lease::is_lease(&said) && said != before && (given == "new" || said == given), "{said}");
        let told = (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            fs::read_to_string(&asked)
                .is_ok_and(|text| text == format!("duplicate copy Next throwaway lease={said}\n"))
        });
        assert!(told, "{given}");
        // The next one is refused until this one is over.
        wait_for_the_task(&context);
        before = said;
    }
}

/// The same copy with its disk in a folder on another drive, as an earlier version made one.
fn with_its_disk_elsewhere(scratch: &Scratch, context: &Context) -> Machine {
    let copy = leased_copy(context);
    let disk = scratch.write("drive/copy/disk.qcow2", "the copy's");
    let far = Machine {
        disk: disk.display().to_string(),
        disk_folder: disk.parent().unwrap().display().to_string(),
        ..copy.clone()
    };
    far.save(context).unwrap();
    fs::remove_file(&copy.disk).unwrap();
    lease::write(&far.folder(context), "copy", Some(LEASE), true).unwrap();
    load(context, "copy").unwrap()
}

#[test]
fn a_copy_with_a_disk_elsewhere_is_turned_off_stays_and_whoever_asked_is_told() {
    type Meanwhile = fn(&Scratch);
    let cases: [(&str, Meanwhile); 3] = [
        ("its own disk", |_| {}),
        ("another drive with a file of that name", |scratch| {
            fs::rename(scratch.path("drive"), scratch.path("unplugged")).unwrap();
            scratch.write("drive/copy/disk.qcow2", "somebody's photos");
        }),
        ("nothing mounted", |scratch| {
            fs::rename(scratch.path("drive"), scratch.path("unplugged")).unwrap();
            fs::create_dir(scratch.path("drive")).unwrap();
        }),
    ];
    for (what, meanwhile) in cases {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let copy = with_its_disk_elsewhere(&scratch, &context);
        meanwhile(&scratch);
        let before = fs::read(&copy.disk).ok();
        assert_eq!(answered(&context, &format!("off copy --lease {LEASE} --json")).1, Ok(()), "{what}");
        let remove = format!("remove copy --yes --lease {LEASE} --json");
        let (told, result) = answered(&context, &remove);
        assert!(copy.folder(&context).join("machine.json").exists(), "{what}: {told}");
        assert_eq!(fs::read(&copy.disk).ok(), before, "{what}");
        // As when somebody keeps it, so that the program can forget it.
        assert!(matches!(result, Err(Problem::LeaseEnded(_))) && told["error"] == "lease_ended", "{what}");
        let said = told["message"].as_str().unwrap();
        assert!(said.contains("Copy stays") && said.contains(&copy.disk_folder), "{what}: {said}");
        assert!(crate::log::read_log(&context).contains("Copy stays"), "{what}");
        assert!(
            has_ended(&context, &remove) && has_ended(&context, &format!("off copy --lease {LEASE} --json"))
        );
        // Its user can delete it as ever, and an entry whose drive is away still goes alone.
        assert_eq!(said_io(&context, "remove copy --yes").2, Ok(()), "{what}");
        assert!(!copy.folder(&context).exists(), "{what}");
    }
}

/// Such an app writes the settings with no lock, at any moment.
#[test]
fn a_copy_that_an_older_app_renames_as_it_goes_is_whole_again_with_all_of_its_disks() {
    for is_far in [false, true] {
        let mut renamed = 0;
        for points in 0.. {
            let scratch = Scratch::new();
            let context = scratch_context(&scratch);
            let copy =
                if is_far { with_its_disk_elsewhere(&scratch, &context) } else { leased_copy(&context) };
            let (there, old) = (context.clone(), Machine { name: "Mine".into(), ..copy.clone() });
            let rename = move || {
                if old.folder(&there).exists() {
                    old.save_whole(&there).unwrap();
                }
            };
            let remove = format!("remove copy --yes --lease {LEASE} --json");
            let (_, met) = crate::cut::run_met_at(points, rename, || answered(&context, &remove));
            if !met {
                break;
            }
            let left = load(&context, "copy").ok().filter(|left| left.name == "Mine");
            if left.is_some() {
                renamed += 1;
                assert!(Path::new(&copy.disk).exists(), "it lost its disk at {points}, far: {is_far}");
                assert!(Path::new(&copy.vars).exists(), "{points}");
            } else {
                assert!(!copy.folder(&context).exists(), "{points}");
            }
        }
        assert!(is_far || renamed > 0, "nobody came between");
    }
}

/// Whoever hears that it has ended forgets the copy for good.
#[test]
fn a_look_while_harmless_settings_are_saved_never_says_that_the_lease_has_ended() {
    for points in 0.. {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        leased_copy(&context);
        let (say, said) = std::sync::mpsc::channel();
        let there = context.clone();
        let look = move || {
            std::thread::spawn(move || {
                let found = lease::find(&there, "copy", LEASE).map(|found| found.is_some());
                say.send((found, lease::of(&there, &load(&there, "copy").unwrap()))).unwrap();
            });
            // Time enough for a look that doesn't wait.
            std::thread::sleep(Duration::from_millis(200));
        };
        let set = format!("set copy cores 3 --lease {LEASE} --json");
        let ((_, result), met) = crate::cut::run_met_at(points, look, || answered(&context, &set));
        assert_eq!(result, Ok(()));
        if !met {
            assert!(points > 0, "nobody came between");
            return;
        }
        let looked = said.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(looked, (Ok(true), Ok(Some(LEASE.to_owned()))), "{points}");
    }
}

/// 0.26.0 deletes by it whatever has become of the copy.
#[test]
fn the_mark_of_an_earlier_version_deletes_nothing_and_its_user_is_told_once() {
    for (word, is_told) in [("started", true), ("waiting", true), ("a file of somebody's", false)] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let copy = leased_copy(&context);
        fs::remove_file(copy.folder(&context).join(LEASE_FILE)).unwrap();
        let mark = copy.folder(&context).join("delete-when-stopped");
        fs::write(&mark, word).unwrap();
        // A program that reads the list shows nobody what is said beside it.
        let (_, beside, result) = said_io(&context, "list --json");
        assert!(result.is_ok() && !beside.contains("stays"), "{beside}");
        assert!(Path::new(&copy.disk).exists() && mark.exists(), "{word}");
        let told = said(&context, "list").0.contains("Copy stays. An earlier version");
        assert_eq!((told, mark.exists()), (is_told, !is_told), "{word}");
        assert!(!said(&context, "list").0.contains("Copy stays"), "it is said once");
        assert!(Path::new(&copy.disk).exists());
    }
}

#[test]
fn a_copy_that_would_go_by_itself_is_not_made_with_a_disk_elsewhere() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let copy = with_its_disk_elsewhere(&scratch, &context);
    let made = Command::new("qemu-img").args(["create", "-q", "-f", "qcow2", &copy.disk, "1M"]).status();
    assert!(made.unwrap().success());
    for asked in ["--delete-when-stopped", "--lease new"] {
        let (json, result) =
            answered(&context, &format!("duplicate copy --name Next --throwaway {asked} --json"));
        assert!(matches!(result, Err(Problem::Failed(_))), "{asked}: {json}");
        assert_eq!((&json["error"], &json["reason"]), (&"failed".into(), &"disk_elsewhere".into()));
        assert!(json["message"].as_str().unwrap().contains("Nothing was copied"), "{json}");
        assert_eq!(crate::machine::sorted_names(&scratch.path("drive")), ["copy"], "{asked}");
    }
}
