//! A snapshot before every start, with the last few kept.

use super::*;

const BEFORE_A_START: &str = "Automatic: before a start";

/// A machine that keeps `kept` and has no change of Windows due to snapshot for.
fn keeping(context: &Context, scratch: &Scratch, kept: u32) -> Machine {
    let machine = Machine { auto_snapshot: Some(false), start_snapshots: kept, ..windows(context, scratch) };
    machine.save(context).unwrap();
    machine
}

fn automatic_tags(context: &Context, machine: &Machine) -> Vec<String> {
    list_snapshots(context, machine)
        .into_iter()
        .filter(|found| found.automatic)
        .map(|found| found.tag)
        .collect()
}

#[test]
fn every_start_takes_one_and_the_oldest_go_past_the_count() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = keeping(&context, &scratch, 2);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take", machine.clone());
    take_snapshot(&mut task, "Mine").unwrap();
    let mut taken = Vec::new();
    for _ in 0..4 {
        start(&context, &machine, true);
        taken.push(record::read(&context, &machine).tag);
    }
    assert_eq!(automatic_tags(&context, &machine), taken[2..], "the last two, oldest first");
    let all = names(&context, &machine);
    assert!(all.contains(&("Mine".to_owned(), false)), "the user's own stays: {all:?}");
    assert_eq!(all.iter().filter(|(name, _)| name == BEFORE_A_START).count(), 2);
    assert!(!record::read(&context, &machine).pending);
}

#[test]
fn a_start_that_failed_offers_the_newest_and_the_next_start_takes_none_over_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = keeping(&context, &scratch, 3);
    start(&context, &machine, true);
    start(&context, &machine, false);
    let newest = record::read(&context, &machine).tag;
    let offered = restore_point(&context, &machine).expect("an offer");
    assert_eq!(
        (offered.tag.as_str(), offered.name.as_str(), offered.automatic),
        (&*newest, BEFORE_A_START, true)
    );
    // The disk may hold part of what the failed start did: the snapshot behind it is the way back.
    start(&context, &machine, false);
    assert_eq!(automatic_tags(&context, &machine).len(), 2);
    assert_eq!(record::read(&context, &machine).tag, newest);
    start(&context, &machine, true);
    assert_eq!(restore_point(&context, &machine), None);
    start(&context, &machine, true);
    assert_eq!(automatic_tags(&context, &machine).len(), 3);
}

#[test]
fn a_change_of_windows_names_the_snapshot_and_counts_as_one_of_those_kept() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { auto_snapshot: Some(true), ..keeping(&context, &scratch, 2) };
    machine.save(&context).unwrap();
    // The first start meets this build's files; the next ones have nothing of Windows due.
    for _ in 0..3 {
        start(&context, &machine, true);
    }
    let all = names(&context, &machine);
    assert_eq!(all.len(), 2, "{all:?}");
    assert!(all.iter().all(|(name, automatic)| name == BEFORE_A_START && *automatic));
    restart_due(&context, &machine);
    start(&context, &machine, true);
    let all = names(&context, &machine);
    assert_eq!(all.last().unwrap().0, "Automatic: before the vendor ID");
    assert_eq!(all.len(), 2);
}

#[test]
fn a_plain_machine_takes_them_and_a_throwaway_an_ubuntu_or_one_that_is_off_takes_none() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let windows = keeping(&context, &scratch, 1);
    let plain = Machine { kind: Kind::Plain, ..windows.clone() };
    start(&context, &plain, true);
    start(&context, &plain, true);
    assert_eq!(names(&context, &plain), [(BEFORE_A_START.to_owned(), true)]);
    crate::snapshots::delete_tag(&context, &plain, &automatic_tags(&context, &plain)[0]).unwrap();

    let none = [
        Machine { start_snapshots: 0, ..windows.clone() },
        Machine { throwaway: true, ..windows.clone() },
        Machine { kind: Kind::Linux, ..windows.clone() },
        Machine { installing: true, ..windows.clone() },
    ];
    for machine in none {
        assert_eq!(each_start(&machine), 0);
        start(&context, &machine, true);
        assert!(names(&context, &machine).is_empty(), "{machine:?}");
    }
    assert_eq!(each_start(&Machine { start_snapshots: 500, ..windows }), MOST_KEPT);
}

#[test]
fn turning_it_off_leaves_what_it_took_and_removing_the_machine_takes_them_all() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = keeping(&context, &scratch, 3);
    for _ in 0..3 {
        start(&context, &machine, true);
    }
    let off = Machine { start_snapshots: 0, ..machine.clone() };
    start(&context, &off, true);
    assert_eq!(automatic_tags(&context, &off).len(), 3);
    delete_all(&context, &off).unwrap();
    assert!(names(&context, &off).is_empty());
}
