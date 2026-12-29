use super::super::{NewMachine, Removal, create, delete};
use super::*;
use crate::duplicate::sweep_abandoned;
use crate::machine::{Kind, Machine, load, sorted_names};
use crate::remote_access::Access;
use crate::testing::{Scratch, scratch_context};

fn mine(context: &Context, scratch: &Scratch) -> Machine {
    let new = NewMachine {
        name: "Mine".into(),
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
        access: Access::NEW,
    };
    create(context, &new).unwrap()
}

#[test]
fn a_removal_cut_short_anywhere_leaves_a_whole_machine_or_none() {
    for points in 0..10 {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = mine(&context, &scratch);
        let folder = machine.folder(&context);
        let files = sorted_names(&folder);
        if crate::cut::run_cut_at(points, || delete(&context, &Removal::of(&context, &machine))).is_some() {
            assert!(points > 1 && !folder.exists());
            return;
        }
        // Until that is decided it can be out of the library.
        put_back_undecided(&context).unwrap();
        let mut left = sorted_names(&folder);
        left.retain(|name| name != crate::reserved::LOCK_FILE);
        assert!(left.is_empty() || left == files, "{points}: {left:?}");
        if !left.is_empty() {
            delete(&context, &Removal::of(&context, &machine)).unwrap();
        }
        // The rest goes with the next look at the library.
        sweep_abandoned(&context);
        assert!(sorted_names(&context.paths.machines).is_empty(), "{points}");
    }
    panic!("it never came to its end");
}

#[test]
fn a_machine_whose_removal_by_itself_is_cut_short_is_back_until_that_is_decided_and_then_gone() {
    for (points, is_back) in [(0, true), (1, true), (2, false)] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let folder = mine(&context, &scratch).folder(&context);
        let files = sorted_names(&folder);
        let removed = || remove_once_decided(&context, &folder, |_| Ok(()));
        assert!(crate::cut::run_cut_at(points, removed).is_none());
        sweep_abandoned(&context);
        assert_eq!(sorted_names(&folder), if is_back { files } else { Vec::new() }, "{points}");
        assert_eq!(sorted_names(&context.paths.machines).len(), usize::from(is_back), "nothing else is left");
    }
}

#[test]
fn a_machine_that_is_being_removed_right_now_is_not_put_back_by_somebody_else() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = mine(&context, &scratch);
    let held = crate::machine_save::Held::of(&context, &machine.which()).unwrap();
    let kept = remove_once_decided(&context, &machine.folder(&context), |moved| {
        assert!(put_back_undecided(&context).unwrap_err().0.contains("being removed"));
        assert!(moved.is_dir() && !machine.folder(&context).exists());
        Err(Failure::new("It is one to keep."))
    });
    assert_eq!(kept.unwrap_err().0, "It is one to keep.");
    drop(held);
    assert_eq!(load(&context, "mine").unwrap(), machine);
    assert_eq!(sorted_names(&context.paths.machines), ["mine"]);
}
