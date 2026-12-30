use super::*;

/// One tick is one nanosecond here.
const SYNC: ClockSync = ClockSync {
    guest_start_ns: 0,
    guest_end_ns: 1_000_000_000,
    qpc_freq: 1_000_000_000,
    qpc_start: 0,
    qpc_end: 1_000_000_000,
};
const MS: u64 = 1_000_000;
const GAME: u32 = 42;
const TICK: u64 = 0x1010;

/// One slow frame of the game's, all of it spent at one address.
fn slow_frame() -> RawCapture {
    let sample = |at| RawSample { qpc: at * MS, pid: GAME, tid: 1, ip: TICK, addrs: vec![] };
    RawCapture {
        pids: HashSet::from([GAME]),
        modules: vec![RawModule { pid: GAME, base: 0x1000, size: 0x100, path: "game.exe".into() }],
        image_paths: HashMap::from([(GAME, r"C:\game\game.exe".to_owned())]),
        present_qpc: vec![0, 100 * MS],
        samples: (1..90).map(sample).collect(),
        ..RawCapture::default()
    }
}

#[test]
fn a_slow_frame_names_what_took_the_time() {
    let raw = slow_frame();
    let mut names = Names::of(raw.module_map());
    names.add(&[TICK], vec![Some("game.exe!Tick".to_owned())]);
    let (frames, vram) = raw.reports(&names, &SYNC, 33.3, false);
    assert_eq!(frames.frames.unwrap().spikes, 1);
    assert_eq!(frames.hotspots[0].frame, "game.exe!Tick");
    assert!(vram.is_none());
}

#[test]
fn without_names_the_same_frame_is_said_as_module_and_offset() {
    let raw = slow_frame();
    let names = Names::of(raw.module_map());
    let (frames, _) = raw.reports(&names, &SYNC, 33.3, false);
    assert_eq!(frames.hotspots[0].frame, "game.exe+0x10");
}

#[test]
fn a_module_that_is_only_named_gets_the_path_of_its_process() {
    let modules = slow_frame().module_map();
    assert_eq!(modules.range_of(TICK).unwrap().image_path, r"C:\game\game.exe");
}

#[test]
fn the_most_frequent_addresses_are_asked_for_first() {
    let mut raw = slow_frame();
    raw.stacks.push(RawStack { qpc: 0, tid: 1, addrs: vec![0x1050, 0, 0x1020] });
    assert_eq!(raw.addrs(2), vec![TICK, 0x1020]);
    assert_eq!(raw.addrs(9), vec![TICK, 0x1020, 0x1050]);
}
