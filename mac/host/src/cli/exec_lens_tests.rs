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
