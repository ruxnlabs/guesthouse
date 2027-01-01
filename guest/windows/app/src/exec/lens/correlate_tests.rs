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
