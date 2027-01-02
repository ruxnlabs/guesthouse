use super::*;
use crate::guest_exec::{ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode};
use crate::headless::mcp_agent::serve;
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_STDIN, FEATURE_EXEC_UNPRIVILEGED,
    FEATURE_LENS_CAPTURE, HelloV2, V2FrameDecoder, decode_open_v2, encode_exec_result_v2,
};
use guesthouse_guest_exec::{
    ClockSync, DigestFrames, ExecResultPayload, Frame, FrameType, LensDigest, LensMode, LensResult,
    LensSignal, OpenKind, encode_frame,
};
use serde_json::{Value, json};
use std::io::{BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Clone)]
struct LensPeerConnector {
    features: Vec<String>,
    result: ExecResultPayload,
    seen: Arc<Mutex<Vec<OpenKind>>>,
}

impl GuestConnector for LensPeerConnector {
    fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        let (ours, mut theirs) = UnixStream::pair()?;
        let features = self.features.clone();
        let result = self.result.clone();
        let seen = Arc::clone(&self.seen);
        thread::spawn(move || {
            let mut decoder = V2FrameDecoder::new();
            let mut buf = Vec::new();
            let mut read_next = |s: &mut UnixStream| -> Option<Frame> {
                loop {
                    let mut left = &buf[..];
                    if let Some(f) = decoder.next_frame(&mut left).unwrap() {
                        buf = left.to_vec();
                        return Some(f);
                    }
                    let mut chunk = [0u8; 4096];
                    match s.read(&mut chunk) {
                        Ok(n @ 1..) => buf.extend_from_slice(&chunk[..n]),
                        _ => return None,
                    }
                }
            };
            let first = read_next(&mut theirs).unwrap();
            let open_frame = if first.kind == FrameType::Hello {
                let reply = HelloV2 { features, ..HelloV2::new(32, DEFAULT_INITIAL_WINDOW) };
                let wire = encode_frame(FrameType::Hello, 0, &reply.encode().unwrap()).unwrap();
                theirs.write_all(&wire).unwrap();
                let Some(next) = read_next(&mut theirs) else { return };
                next
            } else {
                first
            };
            assert_eq!(open_frame.kind, FrameType::Open);
            let open = decode_open_v2(&open_frame.payload).unwrap();
            seen.lock().unwrap().push(open);
            let res_wire =
                encode_frame(FrameType::Result, CLIENT_STREAM_ID, &encode_exec_result_v2(&result).unwrap())
                    .unwrap();
            theirs.write_all(&res_wire).unwrap();
        });
        Ok(Box::new(ours))
    }

    fn connect_unprivileged(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        self.connect()
    }

    fn path_style(&self) -> GuestPathStyle {
        GuestPathStyle::Windows
    }

    fn wire_mode(&self) -> WireMode {
        WireMode::V2Broker
    }
}

fn call_mcp(context: &Context, req: &Value, connector: LensPeerConnector) -> Value {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let line = format!("{req}\n");
    let writer = thread::spawn(move || {
        let _ = ours.write_all(line.as_bytes());
        ours
    });
    let mut out = Vec::new();
    let connect = move |_, _| -> Box<dyn GuestConnector> { Box::new(connector.clone()) };
    serve(context, "work", BufReader::new(theirs), &mut out, &Arc::default(), &connect).unwrap();
    drop(writer.join().unwrap());
    serde_json::from_slice(&out).unwrap()
}

#[test]
fn mcp_agent_accepts_lens_fields_validates_pdb_paths_and_preserves_or_strips_result_fields() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut m = make(&context, "work", "Win11", Kind::Windows);
    m.allow_mcp = true;
    m.allow_mcp_exec = true;
    m.save(&context).unwrap();

    // 1. Plain exec strips all empty/null lens fields from `result`.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let plain_conn = LensPeerConnector {
        features: vec![FEATURE_EXEC_UNPRIVILEGED.into(), FEATURE_EXEC_STDIN.into()],
        result: ExecResultPayload { exit_code: Some(0), duration_ms: 5, ..Default::default() },
        seen: Arc::clone(&seen),
    };
    let ans = call_mcp(&context, &json!({"op": "exec", "command": "whoami"}), plain_conn);
    assert_eq!(ans["ok"], true, "{ans}");
    for key in ["clock_sync", "lens_digest", "lens_events", "lens_events_dropped"] {
        assert!(ans["result"].get(key).is_none(), "expected {key} stripped: {ans}");
    }

    // 2. Lens exec preserves non-empty `clock_sync`, `lens_digest`, `lens_events`, `lens_events_dropped`.
    let rich_result = ExecResultPayload {
        exit_code: Some(0),
        duration_ms: 2500,
        lens: Some(Box::new(LensResult {
            clock_sync: Some(ClockSync {
                guest_start_ns: 10,
                guest_end_ns: 20,
                qpc_freq: 10_000_000,
                qpc_start: 100,
                qpc_end: 200,
                counter_start: None,
                counter_end: None,
                counter_freq: None,
            }),
            lens_digest: Some(LensDigest {
                signal: LensSignal::FrameStall,
                run_id: "r42".into(),
                primary_id: Some("g1-1".into()),
                exception: None,
                own_frame: Some("game.exe!Tick".into()),
                threads: None,
                gpu: None,
                faults: None,
                frames: Some(DigestFrames {
                    count: 60,
                    p50_ms: Some(16.6),
                    p95_ms: Some(16.8),
                    max_ms: Some(42.1),
                    spikes: 1,
                }),
                hotspots: vec![],
                vram: None,
                alloc_hotspots: vec![],
                next: None,
            }),
            lens_events: vec![
                json!({"id":"g1-1","vm":"windows-guest","kind":"frame.profile","data":{}}),
                json!({"id":"h42-7","vm":"other","source":"host","kind":"gpu.fault","data":{}}),
            ],
            lens_events_dropped: Some(3),
        })),
        ..Default::default()
    };
    let lens_seen = Arc::new(Mutex::new(Vec::new()));
    let lens_conn = LensPeerConnector {
        features: vec![FEATURE_EXEC_UNPRIVILEGED.into(), FEATURE_LENS_CAPTURE.into()],
        result: rich_result,
        seen: Arc::clone(&lens_seen),
    };
    let req = json!({
        "op": "exec",
        "command": "game.exe",
        "lens": "on",
        "lens_pdb_paths": [r"C:\game\pdb"]
    });
    let ans2 = call_mcp(&context, &req, lens_conn);
    assert_eq!(ans2["ok"], true, "{ans2}");
    assert_eq!(ans2["result"]["clock_sync"]["qpc_freq"], 10_000_000);
    assert_eq!(ans2["result"]["lens_digest"]["signal"], "frame_stall");
    let events = ans2["result"]["lens_events"].as_array().unwrap();
    let said = |field: &str| events.iter().map(|event| event[field].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(said("vm"), ["Win11", "Win11"]);
    assert_eq!(said("source"), ["guest", "guest"], "a guest's event can't be one of the host's");
    assert_eq!(said("id"), ["g1-1", "g-h42-7"]);
    assert_eq!(ans2["result"]["lens_events_dropped"], 3);
    let captured = lens_seen.lock().unwrap();
    let OpenKind::Exec(open) = &captured[0] else { panic!() };
    assert_eq!(open.lens.as_ref().unwrap().mode, LensMode::On);
    assert_eq!(open.lens.as_ref().unwrap().pdb_paths, vec![r"C:\game\pdb"]);

    // 3. Invalid `lens` or unsafe `lens_pdb_paths` returns `invalid_argument` before touching guest.
    let bad_conn = LensPeerConnector {
        features: vec![],
        result: ExecResultPayload::default(),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let bad_mode =
        call_mcp(&context, &json!({"op": "exec", "command": "x", "lens": "yes"}), bad_conn.clone());
    assert_eq!(
        (bad_mode["ok"].as_bool(), bad_mode["code"].as_str()),
        (Some(false), Some("invalid_argument"))
    );
    let bad_pdb = call_mcp(
        &context,
        &json!({"op": "exec", "command": "x", "lens": "on", "lens_pdb_paths": [r"srv*C:\sym*https://evil"]}),
        bad_conn.clone(),
    );
    assert_eq!((bad_pdb["ok"].as_bool(), bad_pdb["code"].as_str()), (Some(false), Some("invalid_argument")));
    let conflict = call_mcp(
        &context,
        &json!({"op": "exec", "command": "x", "lens": "off", "lens_pdb_paths": [r"C:\game\pdb"]}),
        bad_conn,
    );
    assert_eq!(
        (conflict["ok"].as_bool(), conflict["code"].as_str()),
        (Some(false), Some("invalid_argument"))
    );
}
