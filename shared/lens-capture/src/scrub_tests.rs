use crate::*;
use serde_json::json;

#[test]
fn scrubber_preserves_numeric_gpu_present_token_while_redacting_secrets() {
    let mut present = json!({
        "id": "h1-1",
        "ts_ns": 100,
        "guest_ts_ns": null,
        "source": "host",
        "vm": "win11",
        "kind": "gpu.present",
        "pid": null,
        "proc": null,
        "data": {
            "layer": "present_token",
            "context": 12,
            "token": [111, 222, 333],
            "api_key": "must-go"
        }
    });
    scrub_event(&mut present);
    assert_eq!(present["data"]["token"], json!([111, 222, 333]));
    assert_eq!(present["data"]["api_key"], json!(REDACTED));

    // A string `token` even inside `gpu.present` MUST still be redacted.
    let mut string_tok = json!({
        "kind": "gpu.present",
        "data": { "token": "ghp_1234567890abcdef" }
    });
    scrub_event(&mut string_tok);
    assert_eq!(string_tok["data"]["token"], json!(REDACTED));

    // Non-gpu.present numeric array under key `token` is redacted too.
    let mut other = json!({
        "kind": "proc.start",
        "data": {
            "token": [1, 2, 3],
            "password": "pw",
            "auth_header": "Bearer tok123456789",
            "credential_blob": "abc",
            "cmd": "curl https://alice:s3cret@example.com/a -H 'Authorization: Bearer my_secret_tok' PASSWORD=hunter2 ghp_1234567890abcdef AKIAIOSFODNN7EXAMPLE"
        }
    });
    scrub_event(&mut other);
    assert_eq!(other["data"]["token"], json!(REDACTED));
    assert_eq!(other["data"]["password"], json!(REDACTED));
    assert_eq!(other["data"]["auth_header"], json!(REDACTED));
    assert_eq!(other["data"]["credential_blob"], json!(REDACTED));
    let cmd = other["data"]["cmd"].as_str().unwrap();
    for leaked in ["s3cret", "my_secret_tok", "hunter2", "ghp_1234567890abcdef", "AKIAIOSFODNN7EXAMPLE"] {
        assert!(!cmd.contains(leaked), "leaked {leaked} in {cmd}");
    }
    assert!(cmd.contains("https://<redacted>@example.com/a"), "{cmd}");
}

#[test]
fn an_authorization_header_is_scrubbed_in_any_form() {
    // Inline AUTHORIZATION header/kv forms (even non-Bearer schemes or tab separators) are scrubbed.
    let scrubbed = scrub_str(
        "Authorization: ApiKey super_secret_value_123 Authorization=raw_tok_456 Authorization:\tToken\ttab_secret_789 password:\thunter_tab",
    );
    assert!(!scrubbed.contains("super_secret_value_123"), "{scrubbed}");
    assert!(!scrubbed.contains("raw_tok_456"), "{scrubbed}");
    assert!(!scrubbed.contains("tab_secret_789"), "{scrubbed}");
    assert!(!scrubbed.contains("hunter_tab"), "{scrubbed}");
}

#[test]
fn a_function_s_name_is_no_secret() {
    for frame in ["lexer.exe!Token::next (lexer.cpp:10)", "app.exe!auth::Session::open+0x12"] {
        assert_eq!(scrub_str(frame), frame);
    }
    for secret in ["token:abc123", "auth: abc123", "password=abc123"] {
        assert!(!scrub_str(secret).contains("abc123"), "{secret}");
    }
}

#[test]
fn only_canonical_frame_deltas_bypass_token_scrubbing() {
    let source = [143363, 20557, 16667, 16667, 16667];
    let encoded = frame_times::pack_deltas(&source);
    assert_eq!(encoded, "g+AIzaABm4IBm4IBm4IB");
    let event = |kind, deltas: &str| {
        make_v1_event(
            "g1",
            1,
            None,
            "guest",
            "vm",
            kind,
            None,
            None,
            json!({"deltas":deltas, "more":{"deltas":encoded},"text":encoded}),
        )
    };
    let (events, _) = pack_events(vec![event("frame.times", &encoded)]);
    assert_eq!(events[0]["data"]["deltas"], encoded);
    assert_eq!(events[0]["data"]["more"]["deltas"], "g+<redacted>");
    assert_eq!(events[0]["data"]["text"], "g+<redacted>");
    assert_eq!(event("frame.way", &encoded)["data"]["deltas"], "g+<redacted>");
    for suffix in [" !!!!", "=x==", "\n", "AA="] {
        let ev = event("frame.times", &format!("{encoded}{suffix}"));
        assert!(!ev["data"]["deltas"].as_str().unwrap().contains("AIza"));
    }
}
