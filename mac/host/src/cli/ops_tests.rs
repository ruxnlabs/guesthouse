use super::*;

#[test]
fn finish_stopped_cleanup_removes_pids_and_delete_when_stopped_throwaway_machine() {
    let root = std::env::temp_dir().join(format!("gh-ops-stop-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let machines = root.join("Machines");
    let machine_dir = machines.join("throwaway-vm");
    let run_dir = store::run_folder(&machines, "throwaway-vm");
    fs::create_dir_all(&machine_dir).unwrap();
    fs::create_dir_all(run_dir.join(throwaway::RUN_COPY_DIR)).unwrap();
    fs::write(machine_dir.join(throwaway::DELETE_WHEN_STOPPED), "").unwrap();
    let pid_file = run_dir.join(crate::agent::PID_FILE);
    let host_pid_file = run_dir.join("host.pid");
    fs::write(&pid_file, "999999\n").unwrap();
    fs::write(&host_pid_file, "999999\n").unwrap();

    let finish = |limit| finish_stopped_cleanup(&machines, "throwaway-vm", &run_dir, &pid_file, limit);

    let busy = fs::File::open(&machine_dir).unwrap();
    busy.try_lock().unwrap();
    assert!(finish(Duration::from_millis(100)));
    assert!(machine_dir.exists() && pid_file.exists() && host_pid_file.exists());

    let own = process::identify(std::process::id() as i32).unwrap();
    process::write_file(&pid_file, &own).unwrap();
    assert!(!finish(Duration::from_secs(30)));
    assert!(machine_dir.exists() && pid_file.exists());
    fs::write(&pid_file, "999999\n").unwrap();

    let done = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(busy);
    });
    assert!(finish(Duration::from_secs(30)));
    done.join().unwrap();

    assert!(!machine_dir.exists(), "delete-when-stopped folder should be removed");
    assert!(!run_dir.exists(), "run folder for deleted throwaway copy should be removed");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn finish_stopped_cleanup_removes_stale_pause_stamp_and_keeps_event_log() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let machine_dir = machines.join("normal-vm");
    let run_dir = store::run_folder(&machines, "normal-vm");
    fs::create_dir_all(&machine_dir).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    let pid_file = run_dir.join(crate::agent::PID_FILE);
    fs::write(&pid_file, "999999\n").unwrap();
    let stamp = run_dir.join(crate::agent::lens::LENS_PAUSE_STAMP_FILE);
    fs::write(&stamp, "12345\n").unwrap();
    let log = run_dir.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE);
    fs::write(&log, "{\"kind\":\"vm.pause\"}\n").unwrap();

    assert!(finish_stopped_cleanup(&machines, "normal-vm", &run_dir, &pid_file, Duration::from_secs(5)));
    assert!(!pid_file.exists());
    assert!(!stamp.exists(), "finish_stopped_cleanup must remove stale lens-pause.ts");
    assert_eq!(fs::read_to_string(&log).unwrap(), "{\"kind\":\"vm.pause\"}\n");
}
