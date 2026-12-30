use super::*;
use crate::disk_image::format::DiskFormat;
use crate::duplicate::Staging;
use crate::library::{NewMachine, create, new_id};
use crate::machine::{Kind, load, load_all};
use crate::testing::{Scratch, scratch_context};
use std::collections::BTreeSet;
use std::sync::Barrier;

fn plain(scratch: &Scratch) -> NewMachine {
    NewMachine {
        name: "Lab".into(),
        iso: scratch.write("linux.iso", "disc").display().to_string(),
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
    }
}

#[test]
fn machines_of_one_name_made_at_the_same_moment_each_get_a_folder_and_a_disk() {
    const TOGETHER: usize = 6;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (new, start) = (plain(&scratch), Barrier::new(TOGETHER));
    let made: Vec<Machine> = std::thread::scope(|scope| {
        let make = || {
            start.wait();
            create(&context, &new).unwrap()
        };
        let threads: Vec<_> = (0..TOGETHER).map(|_| scope.spawn(make)).collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    let ids: BTreeSet<&str> = made.iter().map(|machine| machine.id.as_str()).collect();
    assert_eq!(ids.len(), TOGETHER, "{ids:?}");
    for machine in &made {
        assert_eq!(&load(&context, &machine.id).unwrap(), machine);
        assert!(crate::disk_image::disk_size_gib(&machine.disk, DiskFormat::Qcow2).is_ok());
    }
    assert_eq!(load_all(&context).0.len(), TOGETHER);
}

/// The name was free when the machine was planned.
#[test]
fn a_name_another_program_took_meanwhile_is_left_to_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let plan = |id: &str| Machine { kind: Kind::Plain, cores: 1, ..Machine::new(id, "Lab", "/d", "/v") };
    let mut looks = 0;
    let again = || {
        let id = new_id(&context, "Lab");
        looks += 1;
        if looks == 1 {
            plan(&id).save(&context).unwrap();
        }
        Ok(plan(&id))
    };
    let made = make_new(&context, again, |_, _| Ok(()));
    assert_eq!((made.unwrap().id.as_str(), looks), ("lab-2", 2));
    assert!(load(&context, "lab").is_ok(), "the other's is as it was");
    // One that never finds a free name says so, and takes nothing away.
    make_new(&context, || Ok(plan("lab")), |_, _| unreachable!()).unwrap_err();
    assert!(load(&context, "lab").is_ok());
}

/// Its files take a while to be made. Whoever looks meanwhile can't remove it, and its name goes to nobody.
#[test]
fn a_machine_is_there_for_others_only_once_all_its_files_are() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let new = plain(&scratch);
    let plan = || {
        let id = new_id(&context, "Lab");
        let file = |name: &str| context.paths.machines.join(&id).join(name).display().to_string();
        let lab = Machine::new(&id, "Lab", &file("disk.raw"), &file("vars.fd"));
        Ok(Machine { kind: Kind::Plain, cores: 1, ..lab })
    };
    let made = make_new(&context, plan, |there, machine| {
        assert!(load_all(&context).0.is_empty() && load(&context, "lab").is_err());
        let other = create(&context, &NewMachine { name: "Lab!".into(), ..new.clone() }).unwrap();
        assert_eq!(other.id, "lab-2");
        fs::write(&other.disk, "the other's").unwrap();
        fs::write(&machine.disk, "mine")?;
        assert_eq!(Path::new(&machine.disk).parent().unwrap(), machine.folder(there));
        Ok(())
    });
    let made = made.unwrap();
    assert_eq!(load(&context, "lab").unwrap(), made);
    assert_eq!(fs::read_to_string(&made.disk).unwrap(), "mine");
    assert_eq!(fs::read_to_string(load(&context, "lab-2").unwrap().disk).unwrap(), "the other's");
    // One that fails leaves nothing, and what others have made meanwhile is theirs.
    let before = crate::machine::sorted_names(&context.paths.machines);
    make_new(&context, plan, |_, machine| {
        fs::write(&machine.disk, "half")?;
        Err(Failure::new("the drive is full"))
    })
    .unwrap_err();
    assert_eq!(crate::machine::sorted_names(&context.paths.machines), before);
}

/// Another library on this PC can keep a disk in the same place, and be making it right now.
#[test]
fn a_disk_on_another_drive_is_built_where_nobody_else_builds() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let place = scratch.path("drive");
    fs::create_dir_all(place.join(".duplicate-lab")).unwrap();
    let theirs = scratch.write("drive/.duplicate-lab/disk.qcow2", "another library's");
    let new = NewMachine { disk_place: place.display().to_string(), ..plain(&scratch) };
    let made = create(&context, &new).unwrap();
    assert!(made.owns_files(&context) && made.disk == place.join("lab/disk.qcow2").display().to_string());
    assert_eq!(fs::read_to_string(theirs).unwrap(), "another library's");
    assert_eq!(crate::machine::sorted_names(&place), [".duplicate-lab", "lab"]);
}

#[test]
fn a_new_machine_and_a_copy_never_have_the_same_name_whichever_came_first() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let named = |id: &str| Machine { kind: Kind::Plain, ..Machine::new(id, "Lab", "/d", "/v") };
    let copy = Staging::new(&context, &named("lab")).unwrap().expect("it is free");
    assert!(Staging::new(&context, &named("lab")).unwrap().is_none(), "another copy has it");
    assert!(make(&context, "lab").unwrap().is_none(), "a copy has it");
    assert!(!context.paths.machines.join("lab").exists());
    assert_ne!(new_id(&context, "Lab"), "lab");
    assert!(make(&context, "lab-2").unwrap().is_some());
    assert!(Staging::new(&context, &named("lab-2")).unwrap().is_none(), "a new machine has it");
    // A folder that is there by the end is never written into, nor taken away.
    fs::create_dir(context.paths.machines.join("lab")).unwrap();
    put_in_its_place(&copy.folder(), &context.paths.machines.join("lab")).unwrap_err();
    assert!(copy.folder().is_dir() && context.paths.machines.join("lab").is_dir());
}
