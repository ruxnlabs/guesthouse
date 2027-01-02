// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::guest_exec::mark_guest_events;
use guesthouse_guest_exec::v2::decode_exec_result_v2;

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
    let gpu_digest = r#"{"signal":"quiet","run_id":"r2","frames":{"count":60,"p50_ms":16.6,"p95_ms":16.8,"max_ms":17.5,"spikes":0},"gpu":{"frame_ms":14.2,"busy_pct":86,"bound":"gpu"}}"#;
    assert_eq!(
        said(&format!(r#"{{"exit_code":7,"error":null,"duration_ms":1,"lens_digest":{gpu_digest}}}"#)),
        "guesthouse-vm: Lens: quiet, 60 frames, p50 16.6 ms, p95 16.8 ms, slowest 17.5 ms, GPU 14.2 ms of 16.6 ms a frame, GPU-bound\n"
    );
}

#[test]
fn a_guests_events_are_marked_as_its_own() {
    let raw = r#"{"exit_code":0,"error":null,"duration_ms":1,
        "lens_events":[{"id":"h42-7","source":"host","vm":"other","kind":"gpu.fault"}]}"#;
    let mut result = ExecResult::from_guest(decode_exec_result_v2(raw.as_bytes()).unwrap().payload);
    mark_guest_events(&mut result, "Win11");
    let mut out = Vec::new();
    finish_json(&result, &mut out).unwrap();
    let said: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let event = &said["lens_events"][0];
    assert_eq!((&event["id"], &event["source"]), (&"g-h42-7".into(), &"guest".into()));
    assert_eq!(event["vm"], "Win11");
}

#[test]
fn lens_depth_turns_lens_on_and_rejects_invalid_or_off_combinations() {
    let words = |s: &[&str]| -> Vec<String> { s.iter().map(|w| (*w).to_owned()).collect() };

    // `--lens-depth deep` turns `--lens` on by itself (auto) and sets LensOpen.depth = Deep.
    let deep = parse(&words(&["vm", "--lens-depth", "deep", "--", "game.exe"])).unwrap();
    assert_eq!(deep.lens, Some(LensMode::Auto));
    assert_eq!(deep.lens_depth, Some(LensDepth::Deep));
    let open = deep.to_open();
    assert_eq!(open.lens.as_ref().unwrap().mode, LensMode::Auto);
    assert_eq!(open.lens.as_ref().unwrap().depth, Some(LensDepth::Deep));

    // `--lens-depth light` turns `--lens` on by itself too.
    let light = parse(&words(&["vm", "--lens-depth", "light", "--", "game.exe"])).unwrap();
    assert_eq!(light.lens, Some(LensMode::Auto));
    assert_eq!(light.lens_depth, Some(LensDepth::Light));
    assert_eq!(light.to_open().lens.as_ref().unwrap().depth, Some(LensDepth::Light));

    // Plain `--lens` omits depth on the wire for older guests (defaults to light).
    let plain = parse(&words(&["vm", "--lens", "--", "game.exe"])).unwrap();
    assert_eq!(plain.lens, Some(LensMode::Auto));
    assert_eq!(plain.lens_depth, None);
    assert_eq!(plain.to_open().lens.as_ref().unwrap().depth, None);

    // Invalid combinations are rejected as usage errors.
    for bad in [
        &["vm", "--lens", "off", "--lens-depth", "deep", "--", "game.exe"][..],
        &["vm", "--lens-depth", "deep", "--lens-depth", "light", "--", "game.exe"][..],
        &["vm", "--lens-depth=deep", "--", "game.exe"][..],
        &["vm", "--lens-depth", "abyssal", "--", "game.exe"][..],
        &["vm", "--lens-depth", "--", "game.exe"][..],
    ] {
        assert!(matches!(parse(&words(bad)), Err(Problem::Usage(_))), "{bad:?}");
    }
}

#[test]
fn desktop_option_parses_and_rejects_admin_or_value() {
    let words = |s: &[&str]| -> Vec<String> { s.iter().map(|w| (*w).to_owned()).collect() };

    let req = parse(&words(&["fedora", "--desktop", "--lens", "on", "--", "vkcube"])).unwrap();
    assert!(req.desktop);
    assert!(!req.admin);
    assert_eq!(req.lens, Some(LensMode::On));
    let open = req.to_open();
    assert!(open.desktop);
    assert!(!open.admin);

    for bad in [
        &["fedora", "--desktop", "--admin", "--", "vkcube"][..],
        &["fedora", "--admin", "--desktop", "--", "vkcube"][..],
        &["fedora", "--desktop=1", "--", "vkcube"][..],
    ] {
        assert!(matches!(parse(&words(bad)), Err(Problem::Usage(_))), "{bad:?}");
    }
}
