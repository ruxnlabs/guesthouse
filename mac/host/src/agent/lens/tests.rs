// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::agent::pause;
use serde_json::Value;
use std::ffi::OsStr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::symlink;
use std::sync::mpsc;

fn agent_with_slot(id: &str, run: u64) -> (tempfile::TempDir, Agent, PathBuf) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let run_dir = store::run_folder(&machines, id);
    fs::create_dir_all(&run_dir).unwrap();
    let agent = Agent::new(pause::tests::config(machines));
    let mut slots = lock(&agent.shared.slots);
    let slot = slots.entry(id.to_owned()).or_default();
    slot.run = run;
    drop(slots);
    (dir, agent, run_dir)
}

fn read_rows(run_dir: &Path) -> Vec<Value> {
    let text = fs::read_to_string(run_dir.join(LENS_EVENTS_FILE)).unwrap();
    assert!(!text.contains("possible_causes"));
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn assert_v1_envelope(row: &Value, expected_id: &str, vm: &str, kind: &str) {
    let obj = row.as_object().unwrap();
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["data", "guest_ts_ns", "id", "kind", "pid", "proc", "source", "ts_ns", "vm"]);
    assert_eq!(obj["id"], expected_id);
    assert!(obj["ts_ns"].is_u64());
    assert!(obj["guest_ts_ns"].is_null());
    assert_eq!(obj["source"], "host");
    assert_eq!(obj["vm"], vm);
    assert_eq!(obj["kind"], kind);
    assert!(obj["pid"].is_null());
    assert!(obj["proc"].is_null());
}

fn pause_on_seq_hook(target_seq: u64) -> (BeforeIoHook, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(Some(release_rx));
    let hook: BeforeIoHook = Arc::new(move |seq| {
        if seq != target_seq {
            return;
        }
        if let Some(tx) = lock(&entered_tx).take() {
            let _ = tx.send(());
        }
        if let Some(rx) = lock(&release_rx).take() {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
    });
    (hook, entered_rx, release_tx)
}

#[test]
fn disabled_creates_no_event_log() {
    let (_dir, agent, run_dir) = agent_with_slot("win-off", 1);
    agent.set_lens_enabled_for_test("win-off", false);
    agent.lens_note_paused("win-off", 1);
    agent.lens_note_resumed("win-off", 1);
    agent.lens_note_host_exited_at("win-off", 1, 123, true);
    agent.flush_lens_for_test("win-off");
    assert!(!run_dir.join(LENS_EVENTS_FILE).exists());
}

#[test]
fn pause_resume_deduplicates_tracks_sequence_and_suppresses_orphan_resumes() {
    let (_dir, agent, run_dir) = agent_with_slot("win-a", 1);
    agent.set_lens_enabled_for_test("win-a", true);

    // Orphan resume when not paused emits nothing.
    agent.lens_note_resumed_at("win-a", 1, 50);
    agent.lens_note_paused_at("win-a", 1, 100);
    // Duplicate pause must not emit a second row.
    agent.lens_note_paused_at("win-a", 1, 110);
    agent.lens_note_resumed_at("win-a", 1, 245);
    // Second resume emits nothing.
    agent.lens_note_resumed_at("win-a", 1, 260);
    // Flush the first writer before retiring it so row order across writers is deterministic here;
    // concurrent overlap ordering and sequence handoff are covered by a dedicated test below.
    agent.flush_lens_for_test("win-a");

    // Non-fresh reset retires the writer but preserves monotonic sequence IDs.
    {
        let mut slots = lock(&agent.shared.slots);
        reset_lens(slots.get_mut("win-a").unwrap(), false);
    }
    agent.lens_note_paused_at("win-a", 1, 300);
    agent.flush_lens_for_test("win-a");

    let rows = read_rows(&run_dir);
    assert_eq!(rows.len(), 3);
    let pid = std::process::id();
    assert_v1_envelope(&rows[0], &format!("h{pid}-1"), "win-a", "vm.pause");
    assert_eq!(rows[0]["data"], serde_json::json!({"state": "paused"}));
    assert_v1_envelope(&rows[1], &format!("h{pid}-2"), "win-a", "vm.pause");
    assert_eq!(rows[1]["data"], serde_json::json!({"state": "resumed", "paused_ms": 145}));
    assert_v1_envelope(&rows[2], &format!("h{pid}-3"), "win-a", "vm.pause");

    // Fresh reset + rotation moves to a new file inode and restarts sequence IDs at 1.
    {
        let mut slots = lock(&agent.shared.slots);
        let slot = slots.get_mut("win-a").unwrap();
        reset_lens(slot, true);
        slot.run = 2;
    }
    agent.prepare_fresh_lens_log("win-a", &run_dir, true).unwrap();
    agent.lens_note_paused_at("win-a", 2, 400);
    agent.flush_lens_for_test("win-a");

    let fresh_rows = read_rows(&run_dir);
    assert_eq!(fresh_rows.len(), 1);
    assert_v1_envelope(&fresh_rows[0], &format!("h{pid}-1"), "win-a", "vm.pause");
}

#[test]
fn stale_run_events_are_dropped_after_fresh_start() {
    let (_dir, agent, run_dir) = agent_with_slot("win-stale", 1);
    agent.set_lens_enabled_for_test("win-stale", true);
    agent.lens_note_paused_at("win-stale", 1, 100);
    agent.flush_lens_for_test("win-stale");

    // Fresh start increments slot.run to 2 and rotates the log.
    {
        let mut slots = lock(&agent.shared.slots);
        let slot = slots.get_mut("win-stale").unwrap();
        reset_lens(slot, true);
        slot.run = 2;
    }
    agent.prepare_fresh_lens_log("win-stale", &run_dir, true).unwrap();

    // Delayed watcher / callbacks from run 1 must write zero rows into run 2's log.
    agent.lens_note_host_exited_at("win-stale", 1, 999, true);
    agent.lens_note_paused_at("win-stale", 1, 200);
    agent.lens_note_resumed_at("win-stale", 1, 300);
    agent.flush_lens_for_test("win-stale");
    assert!(fs::read_to_string(run_dir.join(LENS_EVENTS_FILE)).unwrap_or_default().is_empty());

    // Events for run 2 still land cleanly with id h<pid>-1 and the exact provided ts_ns.
    agent.lens_note_host_exited_at("win-stale", 2, 777_000, false);
    agent.flush_lens_for_test("win-stale");
    let rows = read_rows(&run_dir);
    assert_eq!(rows.len(), 1);
    assert_v1_envelope(&rows[0], &format!("h{}-1", std::process::id()), "win-stale", "gpu.fault");
    assert_eq!(rows[0]["ts_ns"], 777_000);
    assert_eq!(
        rows[0]["data"],
        serde_json::json!({"space": null, "stopped": false, "reason": "pvg_host_exited"})
    );
}

#[test]
fn suspended_worker_between_dequeue_and_open_cannot_contaminate_fresh_run() {
    let (_dir, agent, run_dir) = agent_with_slot("win-race-fresh", 1);
    agent.set_lens_enabled_for_test("win-race-fresh", true);

    let (hook, entered_rx, release_tx) = pause_on_seq_hook(1);
    agent.set_before_io_hook_for_test("win-race-fresh", Some(hook));

    // Writer 1 dequeues its event and pauses right before acquiring `io_gate.io` and opening.
    agent.lens_note_paused_at("win-race-fresh", 1, 100);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Fresh start bumps `active_gen`, cancels Writer 1, and rotates without waiting on Writer 1.
    agent.set_before_io_hook_for_test("win-race-fresh", None);
    {
        let mut slots = lock(&agent.shared.slots);
        let slot = slots.get_mut("win-race-fresh").unwrap();
        reset_lens(slot, true);
        slot.run = 2;
    }
    agent.prepare_fresh_lens_log("win-race-fresh", &run_dir, true).unwrap();

    // Writer 2 logs the first row of run 2 while Writer 1 is still suspended.
    agent.lens_note_host_exited_at("win-race-fresh", 2, 777_000, false);
    let writer2 = lock(&agent.shared.slots)["win-race-fresh"].lens.writer.clone().unwrap();
    assert!(writer2.flush(Duration::from_secs(5)));

    // Release Writer 1 and wait for it to finish; it must write zero rows into run 2's log.
    release_tx.send(()).unwrap();
    agent.flush_lens_for_test("win-race-fresh");

    let rows = read_rows(&run_dir);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_v1_envelope(&rows[0], &format!("h{}-1", std::process::id()), "win-race-fresh", "gpu.fault");
    assert_eq!(rows[0]["ts_ns"], 777_000);
}

#[test]
fn cross_agent_fresh_rotation_blocks_suspended_worker_from_separate_agent() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let run_dir = store::run_folder(&machines, "win-cross");
    fs::create_dir_all(&run_dir).unwrap();

    let make_agent = || {
        let agent = Agent::new(crate::agent::Config {
            machines: machines.clone(),
            qemu: None,
            native_vmm: None,
            rmhost: None,
            pvg_host: None,
            share: None,
            vdec: None,
            install: Default::default(),
            signed: false,
            shutdown_timeout: Duration::from_secs(1),
            second_press_after: Duration::from_secs(1),
            start_timeout: Duration::from_secs(1),
        });
        {
            let mut slots = lock(&agent.shared.slots);
            let slot = slots.entry("win-cross".to_owned()).or_default();
            slot.run = 1;
        }
        agent.set_lens_enabled_for_test("win-cross", true);
        agent
    };

    let agent1 = make_agent();
    let agent2 = make_agent();

    // Agent 1 prepares run 1 (creating its inode-bound log), enqueues a pause, and suspends
    // right between dequeue and opening the file.
    agent1.prepare_fresh_lens_log("win-cross", &run_dir, true).unwrap();
    let (hook, entered_rx, release_tx) = pause_on_seq_hook(1);
    agent1.set_before_io_hook_for_test("win-cross", Some(hook));
    agent1.lens_note_paused_at("win-cross", 1, 100);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Independent Agent 2 (e.g. a detached launcher) rotates the shared run_dir for a fresh run
    // and writes its own first event.
    agent2.prepare_fresh_lens_log("win-cross", &run_dir, true).unwrap();
    agent2.lens_note_host_exited_at("win-cross", 1, 888_000, false);
    agent2.flush_lens_for_test("win-cross");

    // Release Agent 1's suspended worker: it must detect the replaced file identity and write
    // zero rows into Agent 2's log.
    release_tx.send(()).unwrap();
    agent1.flush_lens_for_test("win-cross");

    let rows = read_rows(&run_dir);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_v1_envelope(&rows[0], &format!("h{}-1", std::process::id()), "win-cross", "gpu.fault");
    assert_eq!(rows[0]["ts_ns"], 888_000);
}

#[test]
fn disabled_slot_lens_allocates_no_io_gate() {
    let slot = Slot::default();
    assert!(slot.lens.io_gate.is_none());
}

#[test]
fn adopted_run_without_prior_log_binds_inode_and_blocks_contamination_after_replacement() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let run_dir = store::run_folder(&machines, "win-adopt-cross");
    fs::create_dir_all(&run_dir).unwrap();

    let make_agent = || {
        let agent = Agent::new(crate::agent::Config {
            machines: machines.clone(),
            qemu: None,
            native_vmm: None,
            rmhost: None,
            pvg_host: None,
            share: None,
            vdec: None,
            install: Default::default(),
            signed: false,
            shutdown_timeout: Duration::from_secs(1),
            second_press_after: Duration::from_secs(1),
            start_timeout: Duration::from_secs(1),
        });
        {
            let mut slots = lock(&agent.shared.slots);
            let slot = slots.entry("win-adopt-cross".to_owned()).or_default();
            slot.run = 1;
        }
        agent.set_lens_enabled_for_test("win-adopt-cross", true);
        agent
    };

    let adopter = make_agent();
    let launcher = make_agent();

    // Adopted VM has no pre-existing lens log yet; binding creates and captures its inode.
    assert!(!run_dir.join(LENS_EVENTS_FILE).exists());
    let binding = bind_adopted_file_id("win-adopt-cross", &run_dir);
    assert!(matches!(binding, FileBinding::Bound(_)));
    {
        let mut slots = lock(&adopter.shared.slots);
        set_adopted_file_binding(slots.get_mut("win-adopt-cross").unwrap(), binding);
    }
    let (hook, entered_rx, release_tx) = pause_on_seq_hook(1);
    adopter.set_before_io_hook_for_test("win-adopt-cross", Some(hook));
    adopter.lens_note_paused_at("win-adopt-cross", 1, 100);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Separate launcher rotates for a replacement run.
    launcher.prepare_fresh_lens_log("win-adopt-cross", &run_dir, true).unwrap();
    launcher.lens_note_host_exited_at("win-adopt-cross", 1, 999_000, false);
    launcher.flush_lens_for_test("win-adopt-cross");

    // Releasing the suspended adopted writer writes zero rows into the replacement log.
    release_tx.send(()).unwrap();
    adopter.flush_lens_for_test("win-adopt-cross");

    let rows = read_rows(&run_dir);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_v1_envelope(&rows[0], &format!("h{}-1", std::process::id()), "win-adopt-cross", "gpu.fault");
    assert_eq!(rows[0]["ts_ns"], 999_000);
}

#[test]
fn concurrent_guest_restart_writers_emit_unique_gap_free_sequence_ids() {
    let (_dir, agent, run_dir) = agent_with_slot("win-race-seq", 1);
    agent.set_lens_enabled_for_test("win-race-seq", true);

    // Let event 1 open and write `h<pid>-1`, then suspend Writer 1 right before its 2nd write
    // (after `log` is already open, exercising `LensLog::set_next_id` on resume).
    let (hook, entered_rx, release_tx) = pause_on_seq_hook(2);
    agent.set_before_io_hook_for_test("win-race-seq", Some(hook));

    agent.lens_note_paused_at("win-race-seq", 1, 100);
    let writer1 = lock(&agent.shared.slots)["win-race-seq"].lens.writer.clone().unwrap();
    assert!(writer1.flush(Duration::from_secs(5)));

    agent.lens_note_resumed_at("win-race-seq", 1, 150);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Queue a 3rd event on Writer 1 before retiring it so it also drains after Writer 2 writes.
    agent.lens_note_paused_at("win-race-seq", 1, 200);

    // Guest restart keeps the same `file_gen` and `io_gate`, spawning Writer 2 while Writer 1 lives.
    agent.set_before_io_hook_for_test("win-race-seq", None);
    {
        let mut slots = lock(&agent.shared.slots);
        reset_lens(slots.get_mut("win-race-seq").unwrap(), false);
    }
    agent.lens_note_paused_at("win-race-seq", 1, 250);
    agent.lens_note_resumed_at("win-race-seq", 1, 300);
    let writer2 = lock(&agent.shared.slots)["win-race-seq"].lens.writer.clone().unwrap();
    assert!(writer2.flush(Duration::from_secs(5)));

    // Release Writer 1 so both writers share `io_gate.io` across the overlap.
    release_tx.send(()).unwrap();
    agent.flush_lens_for_test("win-race-seq");

    let rows = read_rows(&run_dir);
    assert_eq!(rows.len(), 5, "{rows:?}");
    let pid = std::process::id();
    for (idx, row) in rows.iter().enumerate() {
        assert_v1_envelope(row, &format!("h{pid}-{}", idx + 1), "win-race-seq", "vm.pause");
    }
}

#[test]
fn adopted_pause_emits_null_without_stamp_and_duration_with_stamp() {
    let (_dir, agent, run_dir) = agent_with_slot("win-adopt", 1);
    agent.set_lens_enabled_for_test("win-adopt", true);

    // Without stamp: emits paused_ms: null.
    {
        let mut slots = lock(&agent.shared.slots);
        let slot = slots.get_mut("win-adopt").unwrap();
        mark_adopted_paused_with(slot, false, None);
        assert_eq!(slot.lens.pause_mark, PauseMark::NotPaused);
        mark_adopted_paused_with(slot, true, None);
        assert_eq!(slot.lens.pause_mark, PauseMark::AdoptedPaused);
    }
    assert!(!run_dir.join(LENS_EVENTS_FILE).exists());
    agent.lens_note_resumed_at("win-adopt", 1, 500);
    agent.flush_lens_for_test("win-adopt");

    // With stamp: uses stamp timestamp and removes lens-pause.ts on resume.
    write_pause_stamp(&run_dir, 1_000).unwrap();
    let mode = fs::metadata(run_dir.join(LENS_PAUSE_STAMP_FILE)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, OWNER_ONLY);
    let stamp = agent.read_pause_stamp_if_enabled("win-adopt", &run_dir);
    assert_eq!(stamp, Some(1_000));
    {
        let mut slots = lock(&agent.shared.slots);
        mark_adopted_paused(slots.get_mut("win-adopt").unwrap(), stamp);
    }
    agent.lens_note_resumed_at("win-adopt", 1, 1_325);
    agent.flush_lens_for_test("win-adopt");
    assert!(!run_dir.join(LENS_PAUSE_STAMP_FILE).exists());

    let rows = read_rows(&run_dir);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["data"], serde_json::json!({"state": "resumed", "paused_ms": null}));
    assert_eq!(rows[1]["data"], serde_json::json!({"state": "resumed", "paused_ms": 325}));
}

#[test]
fn reset_lens_returns_immediately_even_while_flock_is_held() {
    let (_dir, agent, run_dir) = agent_with_slot("win-lock", 1);
    agent.set_lens_enabled_for_test("win-lock", true);
    let log_path = run_dir.join(LENS_EVENTS_FILE);
    let holder = OpenOptions::new().create(true).append(true).open(&log_path).unwrap();
    // SAFETY: `holder` stays open until unlocked below.
    assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

    agent.lens_note_paused_at("win-lock", 1, 100);
    // Let the background writer thread enter the bounded flock wait.
    thread::sleep(Duration::from_millis(10));

    let start = Instant::now();
    {
        let mut slots = lock(&agent.shared.slots);
        reset_lens(slots.get_mut("win-lock").unwrap(), true);
    }
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(50), "reset_lens blocked for {elapsed:?}");

    // SAFETY: release flock so the retiring worker exits immediately.
    assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_UN) }, 0);
    drop(holder);
    agent.prepare_fresh_lens_log("win-lock", &run_dir, true).unwrap();
    agent.flush_lens_for_test("win-lock");
}

#[test]
fn symlink_log_and_pause_stamp_are_refused_without_touching_targets() {
    let (dir, agent, run_dir) = agent_with_slot("win-sym", 1);
    agent.set_lens_enabled_for_test("win-sym", true);
    let target = dir.path().join("target.jsonl");
    fs::write(&target, "keep\n").unwrap();
    symlink(&target, run_dir.join(LENS_EVENTS_FILE)).unwrap();
    symlink(&target, run_dir.join(LENS_PAUSE_STAMP_FILE)).unwrap();

    assert!(write_pause_stamp(&run_dir, 42).is_err());
    assert_eq!(read_pause_stamp(&run_dir), None);
    rotate_lens_log("win-sym", &run_dir, true).unwrap();
    assert!(run_dir.join(LENS_EVENTS_FILE).symlink_metadata().unwrap().file_type().is_symlink());
    assert!(run_dir.join(LENS_PAUSE_STAMP_FILE).symlink_metadata().unwrap().file_type().is_symlink());

    agent.lens_note_paused_at("win-sym", 1, 100);
    agent.flush_lens_for_test("win-sym");
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep\n");
}

#[test]
fn rotate_lens_log_fails_closed_when_enabled_and_removal_fails() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let log_path = run_dir.join(LENS_EVENTS_FILE);
    fs::write(&log_path, "old\n").unwrap();
    // Make the run directory read-only so unlinking `lens-events.jsonl` fails.
    fs::set_permissions(&run_dir, Permissions::from_mode(0o555)).unwrap();

    let err = rotate_lens_log("win-rot", &run_dir, true);
    let off = rotate_lens_log("win-rot", &run_dir, false);
    fs::set_permissions(&run_dir, Permissions::from_mode(0o755)).unwrap();

    // When running as root (unlikely on macOS dev box), unlink succeeds.
    if log_path.exists() {
        assert!(err.is_err(), "expected fail-closed rotation error when enabled");
        assert!(off.is_ok(), "rotation error should only abort start when lens is enabled");
    }
}

#[test]
fn rotate_lens_log_preserves_non_empty_previous_run_in_slot1_and_replaces_symlink() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let log_path = run_dir.join(LENS_EVENTS_FILE);
    let prev_path = run_dir.join(LENS_EVENTS_PREVIOUS_FILE);
    let target = dir.path().join("untouched.jsonl");
    fs::write(&target, "keep\n").unwrap();
    symlink(&target, &prev_path).unwrap();
    fs::write(&log_path, "{\"id\":\"h1-1\",\"kind\":\"vm.pause\"}\n").unwrap();
    fs::set_permissions(&log_path, Permissions::from_mode(0o644)).unwrap();

    rotate_lens_log("win-rot1", &run_dir, true).unwrap();
    assert!(!log_path.exists());
    let prev_meta = fs::symlink_metadata(&prev_path).unwrap();
    assert!(prev_meta.file_type().is_file());
    assert_eq!(prev_meta.permissions().mode() & 0o777, OWNER_ONLY);
    assert_eq!(fs::read_to_string(&prev_path).unwrap(), "{\"id\":\"h1-1\",\"kind\":\"vm.pause\"}\n");
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep\n");

    // Empty lens-events.jsonl is removed without clobbering .1.jsonl.
    fs::write(&log_path, "").unwrap();
    rotate_lens_log("win-rot1", &run_dir, true).unwrap();
    assert!(!log_path.exists());
    assert_eq!(fs::read_to_string(&prev_path).unwrap(), "{\"id\":\"h1-1\",\"kind\":\"vm.pause\"}\n");
}

#[test]
fn apply_lens_env_sets_variables_only_when_enabled() {
    let mut off = Command::new("/usr/bin/true");
    apply_lens_env_for(&mut off, false, "win-id");
    assert!(!off.get_envs().any(|(key, _)| key == environment::LENS_EVENTS));
    assert!(!off.get_envs().any(|(key, _)| key == environment::LENS_VM_NAME));

    let mut on = Command::new("/usr/bin/true");
    apply_lens_env_for(&mut on, true, "win-id");
    assert!(on.get_envs().any(|(key, val)| key == environment::LENS_EVENTS && val == Some(OsStr::new("1"))));
    assert!(
        on.get_envs().any(|(key, val)| key == environment::LENS_VM_NAME && val == Some(OsStr::new("win-id")))
    );
}

#[test]
fn writes_lens_events_distinguishes_quiet_newer_helper_active_lease_always_on_and_older_helper() {
    use guesthouse_helper_mac::lens_ask::{AskDepth, LensAskHost, LensAskLease};
    if environment::lens_events_enabled() {
        return;
    }
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    fs::create_dir_all(&run_dir).unwrap();

    // Older helper: no `lens-ask`, log existence means on.
    assert!(!writes_lens_events(&run_dir));
    assert!(!has_always_on_lens_events(&run_dir));
    fs::write(run_dir.join(LENS_EVENTS_FILE), "").unwrap();
    assert!(writes_lens_events(&run_dir));
    assert!(has_always_on_lens_events(&run_dir));

    // Newer quiet helper: both `lens-events.jsonl` and `lens-ask` (always_on=false) exist -> off.
    let _host = LensAskHost::open(&run_dir, false).unwrap();
    assert!(!writes_lens_events(&run_dir));
    assert!(!has_always_on_lens_events(&run_dir));

    // Active transient `exec --lens` lease: writes_lens_events is true, always_on stays false.
    let lease = LensAskLease::acquire(&run_dir, AskDepth::Light, 0).unwrap().unwrap();
    assert!(writes_lens_events(&run_dir));
    assert!(!has_always_on_lens_events(&run_dir));
    drop(lease);
    assert!(!writes_lens_events(&run_dir));

    // Always-on newer helper (`lens-events on`): both are true.
    let _host_on = LensAskHost::open(&run_dir, true).unwrap();
    assert!(writes_lens_events(&run_dir));
    assert!(has_always_on_lens_events(&run_dir));

    // Fresh-start rotation resets `lens-ask` and `lens-gpu.bin` while leaving symlinks untouched.
    fs::write(run_dir.join(LENS_GPU_FILE), b"stale").unwrap();
    rotate_lens_log("win-rot", &run_dir, false).unwrap();
    assert!(!run_dir.join(LENS_ASK_FILE).exists());
    assert!(!run_dir.join(LENS_GPU_FILE).exists());

    let outside = dir.path().join("outside");
    fs::write(&outside, b"keep").unwrap();
    symlink(&outside, run_dir.join(LENS_ASK_FILE)).unwrap();
    symlink(&outside, run_dir.join(LENS_GPU_FILE)).unwrap();
    rotate_lens_log("win-rot", &run_dir, false).unwrap();
    assert!(run_dir.join(LENS_ASK_FILE).symlink_metadata().unwrap().file_type().is_symlink());
    assert!(run_dir.join(LENS_GPU_FILE).symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
}
