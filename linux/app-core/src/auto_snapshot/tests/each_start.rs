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
    delete_these(&context, &off, &automatic_tags(&context, &off)).unwrap();
    assert!(names(&context, &off).is_empty());
}

/// A plain machine on a real disk and what its start needs of the PC.
fn plain(scratch: &Scratch, raw: bool) -> (Context, Machine) {
    let mut context = scratch_context(scratch);
    context.cpus = crate::host::stand_in::fake_cpus(scratch, "cpus", &[32768; 8]);
    context.meminfo = scratch.write("meminfo", "MemTotal: 100000000 kB\nMemAvailable: 100000000 kB\n");
    let machine = Machine { kind: Kind::Plain, cores: 2, ram_gib: 2, ..keeping(&context, scratch, 2) };
    let machine = if raw {
        crate::testing::with_native_backend(scratch, &context);
        let disk = scratch.write("plain.raw", vec![1; 4096]).display().to_string();
        Machine { disk, vmm_backend: crate::vmm_backend::VmmBackend::Native, ..machine }
    } else {
        machine
    };
    machine.save(&context).unwrap();
    (context, machine)
}

/// The whole of a plain machine's start, not only this part of it.
fn start_whole(context: &Context, machine: &Machine, host: &RecordingHost) -> (Result<()>, String) {
    let mut task = Task::new(context, host, "start", machine.clone());
    let done = crate::actions::start(&mut task);
    (done, task.error.clone())
}

#[test]
fn a_plain_machines_own_start_takes_them_and_a_failed_one_offers_the_way_back() {
    use crate::tasks::status;
    for raw in [false, true] {
        let scratch = Scratch::new();
        let (context, machine) = plain(&scratch, raw);
        let host = RecordingHost::default();
        for started in 1..=3 {
            assert_eq!(start_whole(&context, &machine, &host), (Ok(()), String::new()), "raw {raw}");
            assert_eq!(automatic_tags(&context, &machine).len(), started.min(2));
        }
        assert_eq!(host.said(), ["start plain"; 3]);
        assert_eq!(status(&context, &machine).restore_point, None);

        fs::write(&machine.vars, "as the guest left it").unwrap();
        *host.start_failure.lock().unwrap() = Some(Failure::new("It did not start."));
        let (failed, _) = start_whole(&context, &machine, &host);
        assert_eq!(failed.unwrap_err().0, "It did not start.");
        let offered = status(&context, &machine).restore_point.expect("an offer");
        assert_eq!(automatic_tags(&context, &machine).last(), Some(&offered.tag));
        // Another try takes none over it, and once one works there is nothing to offer.
        let before = automatic_tags(&context, &machine);
        start_whole(&context, &machine, &host).0.unwrap_err();
        assert_eq!(automatic_tags(&context, &machine), before);
        fs::write(&machine.vars, "half of something").unwrap();
        go_back(&mut Task::new(&context, &host, "go_back", machine.clone()), &offered.tag).unwrap();
        assert_eq!(fs::read_to_string(&machine.vars).unwrap(), "as the guest left it");
        *host.start_failure.lock().unwrap() = None;
        assert_eq!(start_whole(&context, &machine, &host).0, Ok(()));
        assert_eq!(automatic_tags(&context, &machine), before, "the disk is that snapshot already");
        assert_eq!(status(&context, &machine).restore_point, None);
    }
}

#[test]
fn a_plain_machine_whose_snapshot_cannot_be_taken_starts_and_says_so() {
    let scratch = Scratch::new();
    let (context, machine) = plain(&scratch, true);
    let host = RecordingHost::default();
    let start = || crate::disk_image::whole::tests::with_only(0.0, || start_whole(&context, &machine, &host));
    let (done, said) = start();
    assert_eq!(done, Ok(()));
    assert!(said.starts_with("No snapshot was taken before this start:"), "{said}");
    *host.start_failure.lock().unwrap() = Some(Failure::new("It did not start."));
    let failed = start().0.unwrap_err().0;
    assert!(failed.starts_with("It did not start. No snapshot was taken"), "{failed}");
    let off = Machine { start_snapshots: 0, ..machine.clone() };
    *host.start_failure.lock().unwrap() = None;
    assert_eq!(start_whole(&context, &off, &host), (Ok(()), String::new()));
    assert!(names(&context, &off).is_empty());
}

#[test]
fn a_throwaways_run_leaves_the_way_back_its_own_disk_has() {
    let scratch = Scratch::new();
    let (context, machine) = plain(&scratch, false);
    let machine = Machine { start_snapshots: 1, ..machine };
    let host = RecordingHost::default();
    *host.start_failure.lock().unwrap() = Some(Failure::new("It did not start."));
    start_whole(&context, &machine, &host).0.unwrap_err();
    let offered = restore_point(&context, &machine).expect("an offer");
    *host.start_failure.lock().unwrap() = None;
    let throwaway = Machine { throwaway: true, ..machine.clone() };
    assert_eq!(start_whole(&context, &throwaway, &host), (Ok(()), String::new()));
    assert_eq!(restore_point(&context, &machine), Some(offered.clone()), "that run was on an overlay");
    *host.start_failure.lock().unwrap() = Some(Failure::new("It did not start."));
    start_whole(&context, &machine, &host).0.unwrap_err();
    assert_eq!(automatic_tags(&context, &machine), [offered.tag]);
}

/// As when the drive is so busy that `qemu-img` runs out of time: it is a qcow2, and could hold one.
#[test]
fn a_disk_that_cannot_be_looked_at_costs_the_snapshot_and_that_is_said() {
    let scratch = Scratch::new();
    let (context, machine) = plain(&scratch, false);
    fs::write(&machine.disk, [&b"QFI\xfb"[..], &[0xff; 512]].concat()).unwrap();
    let host = RecordingHost::default();
    let (done, said) = start_whole(&context, &machine, &host);
    assert_eq!(done, Ok(()));
    assert!(said.starts_with("No snapshot was taken before this start: "), "{said}");
}

#[test]
fn a_failed_start_says_that_no_snapshot_was_taken_as_its_record_cannot_be_read() {
    let scratch = Scratch::new();
    let (context, machine) = plain(&scratch, true);
    let machine = Machine { start_snapshots: 1, ..machine };
    let host = RecordingHost::default();
    assert_eq!(start_whole(&context, &machine, &host), (Ok(()), String::new()));
    let first = automatic_tags(&context, &machine);
    // Its name is taken by a folder.
    let record = machine.folder(&context).join(record::RECORD_FILE);
    fs::remove_file(&record).unwrap();
    fs::create_dir_all(record.join("kept")).unwrap();
    *host.start_failure.lock().unwrap() = Some(Failure::new("It did not start."));
    let failed = start_whole(&context, &machine, &host).0.unwrap_err().0;
    assert!(failed.starts_with("It did not start. No snapshot was taken before this start: "), "{failed}");
    assert_eq!(automatic_tags(&context, &machine), first, "the one there was stays");
}
