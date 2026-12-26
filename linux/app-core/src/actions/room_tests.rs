use super::*;
use crate::actions::tests::{machine, plain_task_context};
use crate::actions::{run_task, start};
use crate::machine::Kind;
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;

fn with_free(scratch: &Scratch, available_gib: u64, swap_gib: u64) -> Context {
    let mut context = plain_task_context(scratch);
    context.ram_limit = None;
    let [available, swap] = [available_gib, swap_gib].map(|gib| gib << 20);
    let text = format!("MemTotal: 67108864 kB\nMemAvailable: {available} kB\nSwapFree: {swap} kB\n");
    context.meminfo = scratch.write("meminfo", text);
    context
}

fn plain(context: &Context) -> Machine {
    let plain = Machine { kind: Kind::Plain, ram_gib: 8, ..machine(context) };
    plain.save_whole(context).unwrap();
    plain
}

/// What ran before still does, as few guests use all of their RAM.
#[test]
fn a_machine_with_no_gpu_starts_with_half_of_its_ram_free_and_hears_when_that_is_tight() {
    let gib = |gib: u64| gib << 30;
    let zfs = format!("name type data\nhits 4 9\nc_min 4 {}\nsize 4 {}\n", gib(1), gib(5));
    for (available, swap, zfs, starts, tight) in [
        (3, 0, "", false, false),
        (4, 0, "", true, true),
        (8, 0, "", true, true),
        (9, 0, "", true, false),
        (1, 2, "", false, false),
        (1, 3, "", true, true),
        (0, 0, &zfs, true, true),
        (5, 0, &zfs, true, false),
    ] {
        let scratch = Scratch::new();
        let context = with_free(&scratch, available, swap);
        scratch.write("proc/spl/kstat/zfs/arcstats", zfs);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", plain(&context));
        let started = start(&mut task);
        let case = format!("{available} GiB, {swap} of swap, ZFS {}: {started:?}", !zfs.is_empty());
        assert_eq!((started.is_ok(), !task.error.is_empty()), (starts, tight), "{case} {}", task.error);
        assert_eq!(host.plans.lock().unwrap().len(), usize::from(starts));
        if let Err(refused) = started {
            assert!(refused.0.starts_with("This machine needs 8 GiB of RAM, and 3 GiB is free"), "{refused}");
            assert!(crate::guest_memory::is_no_room(&refused));
        }
    }
}

#[test]
fn a_mac_starts_only_if_all_of_its_ram_fits() {
    for (available, swap, fits) in [(5, 0, false), (7, 0, false), (5, 3, true), (8, 0, true)] {
        let scratch = Scratch::new();
        let context = with_free(&scratch, available, swap);
        let mac = Machine { opencore: "/m/opencore.qcow2".into(), ..plain(&context) };
        assert_eq!(short_of_ram(&context, &mac).is_none(), fits, "{available} GiB, {swap} of swap");
    }
}

/// A restart, whose first VM's memory takes a moment to come back.
#[test]
fn a_start_waits_for_memory_that_is_about_to_be_free() {
    struct Frees(std::path::PathBuf, std::sync::atomic::AtomicU64);
    impl crate::clock::Clock for Frees {
        fn now(&self) -> Duration {
            Duration::from_millis(self.1.load(std::sync::atomic::Ordering::Relaxed))
        }
        fn sleep(&self, time: Duration) {
            self.1.fetch_add(time.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
            if self.now() >= Duration::from_secs(3) {
                std::fs::write(&self.0, "MemTotal: 67108864 kB\nMemAvailable: 33554432 kB\n").unwrap();
            }
        }
    }
    let scratch = Scratch::new();
    let mut context = with_free(&scratch, 2, 0);
    context.clock = std::sync::Arc::new(Frees(context.meminfo.clone(), Default::default()));
    let host = RecordingHost::default();
    plain(&context);
    run_task(&context, &host, "start", "x", &[]).unwrap();
    assert_eq!(host.plans.lock().unwrap().len(), 1);
}

#[test]
fn a_pc_that_does_not_say_what_is_free_refuses_no_machine() {
    let scratch = Scratch::new();
    for text in [None, Some(""), Some("MemTotal: 67108864 kB\n")] {
        let mut context = with_free(&scratch, 0, 0);
        match text {
            Some(text) => std::fs::write(&context.meminfo, text).unwrap(),
            None => context.meminfo = scratch.path("no meminfo"),
        }
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "install", plain(&context));
        start_if_there_is_room(&mut task, "Ubuntu").unwrap();
        assert_eq!((task.error.as_str(), host.plans.lock().unwrap().len()), ("", 1), "{text:?}");
    }
}
