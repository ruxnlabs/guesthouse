use super::*;
use crate::frame::{Frame, FrameType};
use crate::messages::{ExecOpen, ExecResultPayload, OpenKind};
use crate::v2::{
    DEFAULT_INITIAL_WINDOW, FEATURE_LENS_CAPTURE, HelloV2, V2GuestEvent, V2GuestSession,
    decode_exec_result_v2, decode_open_v2, encode_exec_result_v2, encode_open_v2,
};
use serde_json::{Value, json};

fn base_exec() -> ExecOpen {
    ExecOpen {
        command: "game.exe".into(),
        args: vec![],
        cwd: None,
        env: vec![],
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(30_000),
        lens: None,
    }
}

#[test]
fn finite_ms_rejects_nan_infinity_and_non_positive() {
    assert!(FiniteMs::new(f64::NAN).is_none());
    assert!(FiniteMs::new(f64::INFINITY).is_none());
    assert!(FiniteMs::new(f64::NEG_INFINITY).is_none());
    assert!(FiniteMs::new(0.0).is_none());
    assert!(FiniteMs::new(-0.0).is_none());
    assert!(FiniteMs::new(-16.6).is_none());
    let ms = FiniteMs::new(33.3).unwrap();
    assert_eq!(ms, FiniteMs::new(33.3).unwrap());
    assert_eq!(ms.get(), 33.3);
    assert!(serde_json::from_str::<FiniteMs>("0").is_err());
    assert!(serde_json::from_str::<FiniteMs>("-1.5").is_err());
    assert_eq!(serde_json::from_str::<FiniteMs>("33.3").unwrap(), ms);
}

#[test]
fn lens_none_and_off_are_byte_identical_to_v1_wire() {
    let none_bytes = encode_open_v2(&OpenKind::Exec(base_exec())).unwrap();
    let off_bytes = encode_open_v2(&OpenKind::Exec(ExecOpen {
        lens: Some(LensOpen {
            mode: LensMode::Off,
            pdb_paths: vec![r"C:\game\pdb".into()],
            ..LensOpen::default()
        }),
        ..base_exec()
    }))
    .unwrap();
    assert_eq!(none_bytes, off_bytes);
    let json = String::from_utf8(none_bytes).unwrap();
    assert!(!json.contains("lens"), "{json}");
}

#[test]
fn lens_open_round_trips_exact_schema_and_redacts_pdb_paths_in_debug() {
    let lens = LensOpen {
        mode: LensMode::Auto,
        pdb_paths: vec![r"C:\game\pdb".into(), r"C:\secret\symbols".into()],
        slow_frame_ms: FiniteMs::new(33.3),
        track_vram: Some(true),
        hang_lead_ms: Some(1500),
        host_t0_ns: Some(1_735_340_000_100_000_000),
        depth: Some(LensDepth::Deep),
    };
    let debug = format!("{lens:?}");
    assert!(debug.contains("<2 redacted>"), "{debug}");
    assert!(!debug.contains("secret"), "{debug}");
    assert!(!debug.contains(r"C:\game\pdb"), "{debug}");

    let open = OpenKind::Exec(ExecOpen { lens: Some(lens.clone()), ..base_exec() });
    let encoded = encode_open_v2(&open).unwrap();
    let parsed: Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(
        parsed["lens"],
        json!({
            "mode": "auto",
            "pdb_paths": [r"C:\game\pdb", r"C:\secret\symbols"],
            "slow_frame_ms": 33.3,
            "track_vram": true,
            "hang_lead_ms": 1500,
            "host_t0_ns": 1_735_340_000_100_000_000u64,
            "depth": "deep",
        })
    );
    let decoded = decode_open_v2(&encoded).unwrap();
    assert_eq!(decoded, open);
}

#[test]
fn lens_result_round_trips_and_omits_empty_fields() {
    let plain = ExecResultPayload { exit_code: Some(0), duration_ms: 15, ..Default::default() };
    let plain_json = String::from_utf8(encode_exec_result_v2(&plain).unwrap()).unwrap();
    for key in ["clock_sync", "lens_digest", "lens_events", "lens_events_dropped"] {
        assert!(!plain_json.contains(key), "{plain_json}");
    }

    let rich = ExecResultPayload {
        exit_code: Some(0),
        duration_ms: 4200,
        lens: Some(Box::new(LensResult {
            clock_sync: Some(ClockSync {
                guest_start_ns: 100,
                guest_end_ns: 200,
                qpc_freq: 10_000_000,
                qpc_start: 1000,
                qpc_end: 2000,
                counter_start: Some(2400),
                counter_end: Some(4800),
                counter_freq: Some(24_000_000),
            }),
            lens_digest: Some(LensDigest {
                signal: LensSignal::FrameStall,
                run_id: "r1".into(),
                primary_id: Some("g1-1".into()),
                exception: None,
                own_frame: Some("game.exe!Tick".into()),
                threads: Some(4),
                frames: Some(DigestFrames {
                    count: 120,
                    p50_ms: Some(16.6),
                    p95_ms: Some(16.9),
                    max_ms: Some(48.2),
                    spikes: 3,
                }),
                gpu: Some(DigestGpu {
                    frame_ms: Some(14.2),
                    busy_pct: Some(91),
                    bound: Some(FrameBound::Gpu),
                }),
                faults: Some(2),
                hotspots: vec![DigestHotspot {
                    frame: "game.exe!Tick".into(),
                    on_ms: Some(28.1),
                    off_ms: Some(14.5),
                }],
                vram: Some(DigestVram {
                    live_mb: Some(512),
                    peak_mb: Some(768),
                    cap_mb: Some(4096),
                    source: None,
                }),
                alloc_hotspots: vec![DigestAlloc { frame: "game.exe!CreateTex".into(), mb: 256, count: 4 }],
                next: Some("inspect frame.profile".into()),
            }),
            lens_events: vec![json!({"id":"g1-1","kind":"frame.profile","data":{}})],
            lens_events_dropped: Some(2),
        })),
        ..Default::default()
    };
    let encoded = encode_exec_result_v2(&rich).unwrap();
    let decoded = decode_exec_result_v2(&encoded).unwrap();
    assert_eq!(decoded.payload, rich);
    let val: Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(val["lens_digest"]["signal"], "frame_stall");
    assert_eq!(val["lens_digest"]["frames"]["p50_ms"], 16.6);
    assert!(val["lens_digest"].get("possible_causes").is_none());
    assert_eq!(val["lens_events_dropped"], 2);
}

/// What either protocol makes of a result with these Lens fields.
fn read_with(lens: Value) -> [ExecResultPayload; 2] {
    let v1 = json!({ "exit_code": 7, "duration_ms": 15 });
    let v2 = json!({ "status": "ok", "exit_code": 7, "duration_ms": 15 });
    let [v1, v2] = [v1, v2].map(|mut result| {
        result.as_object_mut().unwrap().extend(lens.as_object().unwrap().clone());
        serde_json::to_vec(&result).unwrap()
    });
    let decoded = decode_exec_result_v2(&v2).unwrap();
    [serde_json::from_slice(&v1).unwrap(), decoded.payload]
}

#[test]
fn a_depth_or_a_bound_that_only_a_newer_end_knows_costs_nothing_else() {
    let open: LensOpen = serde_json::from_value(json!({ "mode": "on", "depth": "abyssal" })).unwrap();
    assert_eq!((open.mode, open.is_deep()), (LensMode::On, false));
    assert!(!serde_json::to_string(&LensOpen::default()).unwrap().contains("depth"));

    let digest = json!({ "signal": "quiet", "run_id": "r1", "gpu": { "frame_ms": 3.5, "bound": "fabric" } });
    let digest: LensDigest = serde_json::from_value(digest).unwrap();
    let gpu = digest.gpu.unwrap();
    assert_eq!((gpu.frame_ms, gpu.busy_pct, gpu.bound), (Some(3.5), None, Some(FrameBound::Unknown)));
}

#[test]
fn a_digest_with_a_field_or_a_signal_of_a_newer_guest_is_still_read() {
    let digest = json!({ "signal": "gpu_reset", "run_id": "r1", "threads": 3, "confidence": 0.5 });
    for result in read_with(json!({ "lens_digest": digest })) {
        assert_eq!(result.exit_code, Some(7));
        let digest = result.lens.unwrap().lens_digest.unwrap();
        assert_eq!((digest.signal, digest.threads), (LensSignal::Unknown, Some(3)));
    }
}

#[test]
fn lens_data_that_can_t_be_read_never_costs_the_result() {
    let unreadable = json!({
        "clock_sync": { "guest_start_ns": "soon" },
        "lens_digest": { "signal": 5 },
        "lens_events": "none",
        "lens_events_dropped": -1,
    });
    for result in read_with(unreadable) {
        assert_eq!((result.exit_code, result.duration_ms), (Some(7), 15));
        assert_eq!(result.lens, None);
    }
}

#[test]
fn lens_digest_deserializes_partial_specs_payloads_and_u64_counters() {
    let big = u64::from(u32::MAX) + 99;
    let raw = json!({
        "signal": "frame_stall",
        "run_id": "r-partial",
        "frames": { "count": big, "max_ms": 51.2, "spikes": big },
        "hotspots": [{ "frame": "game.exe!Tick", "on_ms": 30.0 }],
        "vram": { "live_mb": 1024 },
        "alloc_hotspots": [{ "frame": "game.exe!CreateTex", "mb": 256, "count": big }]
    });
    let parsed: LensDigest = serde_json::from_value(raw).unwrap();
    assert_eq!(
        parsed.frames,
        Some(DigestFrames { count: big, p50_ms: None, p95_ms: None, max_ms: Some(51.2), spikes: big })
    );
    assert_eq!(
        parsed.hotspots,
        vec![DigestHotspot { frame: "game.exe!Tick".into(), on_ms: Some(30.0), off_ms: None }]
    );
    assert_eq!(
        parsed.vram,
        Some(DigestVram { live_mb: Some(1024), peak_mb: None, cap_mb: None, source: None })
    );
    assert_eq!(
        parsed.alloc_hotspots,
        vec![DigestAlloc { frame: "game.exe!CreateTex".into(), mb: 256, count: big }]
    );
    let encoded = serde_json::to_string(&parsed).unwrap();
    assert!(!encoded.contains("p50_ms"), "{encoded}");
    assert!(!encoded.contains("p95_ms"), "{encoded}");
    assert!(!encoded.contains("off_ms"), "{encoded}");
    assert!(!encoded.contains("peak_mb"), "{encoded}");
    assert_eq!(serde_json::from_str::<LensDigest>(&encoded).unwrap(), parsed);
}

#[test]
fn v2_guest_session_only_advertises_lens_capture_when_configured_and_persists_across_disconnect() {
    let linux_hello = HelloV2::new(32, DEFAULT_INITIAL_WINDOW);
    assert!(!linux_hello.has(FEATURE_LENS_CAPTURE));

    let host_hello =
        HelloV2::new(32, DEFAULT_INITIAL_WINDOW).with_feature(FEATURE_LENS_CAPTURE).of_session(Some(7));
    let hello_frame = Frame { kind: FrameType::Hello, stream_id: 0, payload: host_hello.encode().unwrap() };

    // Default session (Linux guest) omits `lens_capture`.
    let mut linux = V2GuestSession::new(32, DEFAULT_INITIAL_WINDOW);
    let V2GuestEvent::Connected { reply, .. } = linux.receive(hello_frame.clone()).unwrap() else {
        panic!("expected Connected");
    };
    assert!(!reply.has(FEATURE_LENS_CAPTURE));

    // Windows guest session advertises `lens_capture`, including after disconnect/reconnect.
    let mut win = V2GuestSession::new(32, DEFAULT_INITIAL_WINDOW).with_feature(FEATURE_LENS_CAPTURE);
    let V2GuestEvent::Connected { reply, .. } = win.receive(hello_frame.clone()).unwrap() else {
        panic!("expected Connected");
    };
    assert!(reply.has(FEATURE_LENS_CAPTURE));
    win.disconnect();
    let V2GuestEvent::Connected { reply, .. } = win.receive(hello_frame).unwrap() else {
        panic!("expected Connected after disconnect");
    };
    assert!(reply.has(FEATURE_LENS_CAPTURE));
}
