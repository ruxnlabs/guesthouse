use super::exec_tests::{exec_usage, parse_exec, strings};
use crate::headless::exec::finish_live;
use guesthouse_guest_exec::v2::decode_exec_result_v2;
use guesthouse_guest_exec::{ExecResult, LensMode};

#[test]
fn lens_flag_without_value_does_not_eat_machine_name() {
    let args = strings(&["exec", "--lens", "win11", "--", "game.exe", "--bench"]);
    let req = parse_exec(&args);
    assert_eq!(req.machine, "win11");
    assert_eq!(req.lens, Some(LensMode::Auto));
    assert_eq!(req.command, "game.exe");
    assert_eq!(req.args, vec!["--bench"]);

    let after = strings(&["exec", "win11", "--lens", "--", "game.exe"]);
    let req2 = parse_exec(&after);
    assert_eq!(req2.machine, "win11");
    assert_eq!(req2.lens, Some(LensMode::Auto));

    let with_json = strings(&["exec", "win11", "--lens", "--json", "--", "game.exe"]);
    let req3 = parse_exec(&with_json);
    assert_eq!(req3.machine, "win11");
    assert_eq!(req3.lens, Some(LensMode::Auto));
    assert!(req3.json);
}

#[test]
fn lens_explicit_modes_and_repeatable_pdb_paths_parse_and_validate() {
    for (word, mode) in [("auto", LensMode::Auto), ("on", LensMode::On), ("off", LensMode::Off)] {
        let args = strings(&["exec", "--lens", word, "win11", "--", "app.exe"]);
        let req = parse_exec(&args);
        assert_eq!((req.machine, req.lens), ("win11", Some(mode)));
        let open = req.to_open().unwrap();
        if mode == LensMode::Off {
            assert!(open.lens.is_none());
        } else {
            assert_eq!(open.lens.unwrap().mode, mode);
        }
    }

    let args = strings(&[
        "exec",
        "win11",
        "--lens",
        "on",
        "--lens-pdb-path",
        r"C:\game\pdb",
        "--lens-pdb-path",
        r"d:\symbols\out\",
        "--",
        "game.exe",
    ]);
    let req = parse_exec(&args);
    assert_eq!(req.lens, Some(LensMode::On));
    assert_eq!(req.lens_pdb_paths, vec![r"C:\game\pdb", r"D:\symbols\out"]);
    let debug = format!("{req:?}");
    assert!(debug.contains("<2 redacted>"), "{debug}");
    assert!(!debug.contains(r"C:\game\pdb"), "{debug}");
    assert!(!debug.contains(r"D:\symbols\out"), "{debug}");
    let open = req.to_open().unwrap();
    assert_eq!(open.lens.unwrap().pdb_paths, vec![r"C:\game\pdb", r"D:\symbols\out"]);

    // `--lens-pdb-path` alone implies `auto`.
    let implicit = strings(&["exec", "win11", "--lens-pdb-path", r"C:\game\pdb", "--", "game.exe"]);
    let req_imp = parse_exec(&implicit);
    assert_eq!(req_imp.lens, Some(LensMode::Auto));
}

#[test]
fn lens_rejects_bad_modes_duplicates_equals_syntax_and_unsafe_pdb_paths() {
    assert!(exec_usage(&["exec", "win11", "--lens", "bogus", "--", "app.exe"]).contains("auto, on, or off"));
    assert!(exec_usage(&["exec", "win11", "--lens", "--lens", "on", "--", "app.exe"]).contains("only once"));
    assert!(exec_usage(&["exec", "win11", "--lens=on", "--", "app.exe"]).contains("not --lens=..."));
    assert!(
        exec_usage(&["exec", "win11", "--lens-pdb-path=C:\\a", "--", "app.exe"])
            .contains("not --lens-pdb-path=...")
    );
    assert!(
        exec_usage(&["exec", "win11", "--lens", "off", "--lens-pdb-path", r"C:\game\pdb", "--", "app.exe"])
            .contains("--lens off")
    );
    for bad in [
        r"srv*C:\sym*https://msdl.microsoft.com/download/symbols",
        "https://example.com/pdb",
        r"\\server\share\pdb",
        r"C:\game\..\secret",
        r"C:\game\pdb;C:\other",
        r"C:\game\*.pdb",
        r"C:\%SystemRoot%\pdb",
        r"C:\game\[dir]\pdb",
    ] {
        let msg = exec_usage(&["exec", "win11", "--lens-pdb-path", bad, "--", "app.exe"]);
        assert!(msg.contains("--lens-pdb-path"), "should reject {bad}: {msg}");
    }
}

#[test]
fn what_lens_saw_is_one_line_that_a_terminal_obeys_nothing_of() {
    let said = |raw: &str| {
        let result = ExecResult::from_guest(decode_exec_result_v2(raw.as_bytes()).unwrap().payload);
        let mut diagnostics = Vec::new();
        assert_eq!(finish_live(&result, &mut diagnostics), 7);
        String::from_utf8(diagnostics).unwrap()
    };
    assert_eq!(said(r#"{"exit_code":7,"error":null,"duration_ms":1}"#), "");
    let digest = r#"{"signal":"crash","run_id":"r1","own_frame":"game.exe!\u001b[2J\nTick"}"#;
    assert_eq!(
        said(&format!(r#"{{"exit_code":7,"error":null,"duration_ms":1,"lens_digest":{digest}}}"#)),
        "guesthouse-vm: Lens: crash in game.exe!<1b>[2J<0a>Tick\n"
    );
}
