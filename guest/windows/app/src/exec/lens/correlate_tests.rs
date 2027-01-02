use super::*;
use guesthouse_lens_capture::Leaves;

const MS: u64 = 1_000_000;
const GAME: u32 = 42;
const TICK: u64 = 0x1010;
const WAIT: u64 = 0x9010;

fn module(base: u64, path: &str) -> RawModule {
    RawModule { pid: GAME, base, size: 0x100, path: path.into() }
}

/// One slow frame of the game's, all of it spent in one function that Windows took the processor from. One
/// tick is one nanosecond.
fn slow_frame() -> RawCapture {
    let mut raw = RawCapture {
        pids: HashSet::from([GAME]),
        modules: vec![module(0x1000, "game.exe"), module(0x9000, r"C:\Windows\System32\ntdll.dll")],
        image_paths: HashMap::from([(GAME, r"C:\game\game.exe".to_owned())]),
        ..RawCapture::default()
    };
    raw.fold(42, 0, FoldEvent::Present);
    raw.fold(42, MS, FoldEvent::Switch { old: None, new: Some(1) });
    raw.fold(42, 90 * MS, FoldEvent::Switch { old: Some((1, Leaves::Ready)), new: None });
    raw.fold(42, 91 * MS, FoldEvent::Switch { old: None, new: Some(1) });
    raw.fold(42, 91 * MS, FoldEvent::Stack { tid: 1, of: 91 * MS, addrs: vec![WAIT, TICK, 0x1020] });
    raw.fold(42, 100 * MS, FoldEvent::Present);
    raw.finish();
    raw
}

fn allocation(addrs: Vec<u64>) -> RawVramEvent {
    let kind = super::super::etw_parse::DxgAllocKind::Adapter;
    RawVramEvent { qpc: 0, pid: GAME, kind, event_id: 33, handle: 1, bytes: 1, is_create: true, addrs }
}

#[test]
fn a_slow_frame_names_what_took_the_time() {
    let raw = slow_frame();
    let mut names = Names::of(raw.module_map());
    names.add(&[TICK], vec![Some("game.exe!Tick".to_owned())]);
    let (frames, vram) = raw.reports(&names, &ClockSync::default(), false);
    assert_eq!(frames.frames.unwrap().spikes, 1);
    assert_eq!((&*frames.hotspots[0].frame, frames.hotspots[0].on_ms), ("game.exe!Tick", 89.0));
    assert!(vram.is_none());
}

#[test]
fn without_names_the_same_frame_is_said_as_module_and_offset() {
    let raw = slow_frame();
    let names = Names::of(raw.module_map());
    let (frames, _) = raw.reports(&names, &ClockSync::default(), false);
    assert_eq!(frames.hotspots[0].frame, "game.exe+0x10");
}

#[test]
fn a_module_that_comes_later_changes_which_address_stands_for_a_stack() {
    let mut raw = slow_frame();
    let stack = [WAIT, 0x5010, TICK];
    assert_eq!(raw.places.place_of(&raw.modules, &stack), TICK);
    raw.modules.push(module(0x5000, r"C:\game\engine.dll"));
    assert_eq!(raw.places.place_of(&raw.modules, &stack), 0x5010);
    assert_eq!(raw.places.place_of(&raw.modules, &[WAIT, 0x7]), WAIT);
    assert_eq!(raw.places.place_of(&raw.modules, &[]), UNKNOWN_ADDR);
}

#[test]
fn a_module_that_is_only_named_gets_the_path_of_its_process() {
    let modules = slow_frame().module_map();
    assert_eq!(modules.range_of(TICK).unwrap().image_path, r"C:\game\game.exe");
}

#[test]
fn the_addresses_of_slow_frames_are_asked_for_before_those_of_allocations() {
    let mut raw = slow_frame();
    raw.vram_events = vec![allocation(vec![0x1050, 0, 0x1020]), allocation(vec![0x1020, TICK])];
    assert_eq!(raw.addrs(2), vec![TICK, 0x1020]);
    assert_eq!(raw.addrs(9), vec![TICK, 0x1020, 0x1050]);
}

#[test]
fn faults_can_beat_the_job_notification_but_never_belong_to_another_command() {
    let mut raw = RawCapture::default();
    let fail = [1, 1, 2, 0, 0, 0, b'A', 0];
    raw.driver_fault(GAME, 10, &fail);
    raw.driver_fault(77, 11, &fail);
    raw.driver_fault(GAME, 12, &fail);
    assert!(raw.faults.0.is_empty());
    assert!(raw.admit(GAME, 0, 60, 10));
    assert!(!raw.admit(GAME, 0, 61, 10));
    assert!(raw.admit(77, 0, 62, 10));
    let f = &raw.faults.0["left_out"];
    assert_eq!((f.pid, f.first_qpc, f.count, f.detail.as_str()), (GAME, 10, 4, "A"));
    for _ in 0..1000 {
        raw.driver_fault(80, 90, &fail);
    }
    raw.driver_fault(80, 90, &[0; 65535]);
    raw.admit(80, 0, 90, 10);
    assert_eq!(raw.faults.0["left_out"].count, 4 + 8 * 2);
}

#[test]
fn a_pid_ends_at_exit_even_if_its_last_events_reach_us_afterwards() {
    let mut raw = RawCapture::default();
    raw.admit(GAME, 0, 1, 10);
    raw.retire(GAME, 40);
    raw.retire(GAME, 51);
    assert!(raw.owns(GAME, 40));
    assert!(!raw.owns(GAME, 41));
    assert!(!raw.admit(GAME, 0, 63, 10));
    let fail = [0, 1, 1, 0, 0, 0];
    raw.driver_fault(GAME, 70, &fail);
    raw.driver_fault(GAME, 39, &fail);
    assert_eq!(raw.faults.0["left_out"].first_qpc, 39);
    assert_eq!(raw.faults.0["left_out"].count, 1);
    assert!(!raw.owns(GAME, 70));
}

#[test]
fn the_job_and_the_process_must_both_have_started_before_a_fault() {
    let mut raw = RawCapture { started: 100, ..RawCapture::default() };
    let fail = [1, 1, 1, 0, 0, 0, 0];
    for at in [99, 100, 101, 110, 111] {
        raw.driver_fault(GAME, at, &fail);
    }
    raw.admit(GAME, 110, 112, 1000);
    raw.driver_fault(GAME, 109, &fail);
    raw.driver_fault(GAME, 113, &fail);
    raw.driver_fault(77, 100, &fail);
    raw.admit(77, 90, 114, 1000);
    let f = &raw.faults.0["left_out"];
    assert_eq!((f.count, f.first_qpc), (2, 111));
}

#[test]
fn a_noisy_neighbor_cannot_evict_a_childs_only_fault() {
    let mut raw = RawCapture::default();
    let fail = [1, 1, 1, 0, 0, 0, 0];
    raw.driver_fault(GAME, 10, &fail);
    for pid in 100..=110 {
        for _ in 0..100 {
            raw.driver_fault(pid, 11, &fail);
        }
    }
    assert_eq!(raw.early.len(), 64);
    raw.admit(GAME, 9, 12, 1000);
    assert_eq!(raw.faults.0["left_out"].count, 1);
}

#[test]
fn a_second_process_with_the_same_pid_is_reported_instead_of_joining_timelines() {
    let mut raw = RawCapture::default();
    assert!(raw.admit(GAME, 4, 6, 1000));
    raw.retire(GAME, 10);
    assert!(!raw.admit(GAME, 4, 12, 1000));
    raw.admit_snapshot(GAME, None, 12, 1000);
    assert!(raw.etw_errors.is_empty());
    assert!(!raw.admit(GAME, 11, 14, 1000));
    assert!(!raw.owns(GAME, 14));
    assert!(raw.etw_errors.iter().any(|e| e.contains("reused")));
}
