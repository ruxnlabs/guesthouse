use super::*;

const RUN_START: SystemTime = SystemTime::UNIX_EPOCH;

fn at(seconds: u64) -> SystemTime {
    RUN_START + Duration::from_secs(10_000 + seconds)
}

fn dump(name: &str, written: SystemTime) -> DumpFile {
    DumpFile { path: format!(r"C:\Users\u\AppData\Local\CrashDumps\{name}"), written }
}

fn chosen(files: &[DumpFile], pids: &[u32]) -> Option<u32> {
    choose_dump(files, pids, at(0), at(5)).map(|(_, pid, _)| pid)
}

#[test]
fn a_dump_says_its_program_and_its_process() {
    assert_eq!(parse_wer_dump_filename("lua_cli.exe.4120.dmp"), Some(("lua_cli.exe", 4120)));
    for other in ["game.exe.0.dmp", "not_a_dump.txt", ".dmp", "game.exe.dmp"] {
        assert_eq!(parse_wer_dump_filename(other), None, "{other}");
    }
}

#[test]
fn only_a_dump_of_a_process_of_the_run_is_taken() {
    let files = [dump("lua_cli.exe.222.dmp", at(1)), dump("lua_cli.exe.333.dmp", at(2))];
    assert_eq!(chosen(&files, &[222, 999]), Some(222));
    // Another run of the same program is not this one.
    assert_eq!(chosen(&files, &[999]), None);
    assert_eq!(chosen(&files, &[]), None);
}

#[test]
fn only_a_dump_written_during_the_run_is_taken_and_the_newest_of_them() {
    let old = dump("game.exe.42.dmp", at(0) - Duration::from_secs(60));
    let future = dump("game.exe.42.dmp", at(5) + Duration::from_secs(60));
    assert_eq!(chosen(&[old, future], &[42]), None);
    let both = [dump("game.exe.42.dmp", at(1)), dump("helper.exe.43.dmp", at(3))];
    assert_eq!(chosen(&both, &[42, 43]), Some(43));
}

#[test]
fn a_crash_without_a_dump_is_said_by_its_exit_code() {
    let crash = crash_report(0xC000_0005, None, 7);
    assert_eq!(crash.exception, "0xC0000005 (ACCESS_VIOLATION)");
    assert_eq!((crash.pid, crash.own_frame), (None, None));
    assert!(crash.event_data["dump_path"].is_null());
}

#[test]
fn a_dump_says_where_it_crashed_and_of_what() {
    let told = DumpTold {
        path: dump("game.exe.42.dmp", at(1)).path,
        pid: 42,
        proc_name: "game.exe".into(),
        exception_code: Some(0xC000_0094),
        frames: vec!["ntdll.dll+0x10".into(), "game.exe!Divide (math.cpp:7)".into()],
    };
    let crash = crash_report(0xC000_0005, Some(told), 7);
    assert_eq!(crash.exception, "0xC0000094 (INTEGER_DIVIDE_BY_ZERO)");
    assert_eq!(crash.own_frame.as_deref(), Some("game.exe!Divide (math.cpp:7)"));
    assert_eq!(crash.pid, Some(42));
    assert_eq!(crash.event_data["symbol_resolution"], "local_pdb");
}

#[test]
fn an_exit_code_of_a_crash_is_told_from_any_other() {
    assert!(is_windows_crash_exit_code(0xC000_0005));
    assert!(!is_windows_crash_exit_code(0));
    assert!(!is_windows_crash_exit_code(1));
    assert!(format_exception_code(0xC000_0005).contains("ACCESS_VIOLATION"));
}

#[test]
fn a_crash_has_no_more_frames_than_its_event_has_room_for() {
    // crash.dump.data bounds top_frames <= 16, emits canonical keys, and never emits "frames".
    let deep_frames: Vec<String> =
        (0..24).map(|i| format!("lua_cli.exe!fn_{i} (ldebug.c:{})", 10 + i)).collect();
    let crash_data = build_crash_event_data(
        0xC000_0005,
        &format_exception_code(0xC000_0005),
        &format_exception_hex(0xC000_0005),
        Some(r"C:\Users\u\AppData\Local\CrashDumps\lua_cli.exe.9.dmp"),
        Some("lua_cli.exe!collectvalidlines (ldebug.c:89)"),
        &deep_frames,
    );
    assert!(crash_data.get("frames").is_none(), "crash.dump.data must never emit 'frames'");
    assert_eq!(crash_data["exception_code"], "0xC0000005");
    assert_eq!(crash_data["exception"], "0xC0000005 (ACCESS_VIOLATION)");
    assert_eq!(crash_data["symbol_resolution"], "local_pdb");
    assert_eq!(crash_data["first_own_frame"], "lua_cli.exe!collectvalidlines (ldebug.c:89)");
    assert_eq!(crash_data["top_frames"].as_array().unwrap().len(), MAX_CRASH_TOP_FRAMES);
    assert_eq!(classify_symbol_resolution(&["lua_cli.exe+0x1234".into()]), "module_offset_fallback");
}

#[test]
fn a_name_that_is_no_dump_s_breaks_nothing() {
    assert_eq!(parse_wer_dump_filename("a\u{4e2d}\u{4e2d}"), None);
}

#[test]
fn the_program_of_a_command_is_its_file() {
    let named = [r"C:\game\Game.exe", "game", r"..\bin/game", "C:/game/game.EXE"].map(program_of);
    assert_eq!(
        named.each_ref().map(Option::as_deref),
        [Some("Game.exe"), Some("game.exe"), Some("game.exe"), Some("game.EXE")]
    );
    // What a script starts is seen once it runs.
    assert_eq!(
        [r"C:\ci\run.bat", "run.cmd", "", ".exe", r"C:\game\", "\0.exe"].map(program_of),
        [const { None }; 6]
    );
}
