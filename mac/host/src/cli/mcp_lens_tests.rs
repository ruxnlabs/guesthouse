// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Tests for `--lens-depth` on `exec` and `lens_depth` on `mcp-agent`, including `lens-ask` leasing.

use super::mcp_tests::{call_cli, make_vm, mark_running, run_agent_once};
use crate::guest_exec::AGENT_V2_SOCKET_NAME;
use crate::guest_exec::mock_v2::{MockBroker, MockExecReply, MockOutcome};
use crate::store;
use guesthouse_guest_exec::lens::LensDepth;
use guesthouse_guest_exec::{LensMode, OpenKind};
use guesthouse_helper_mac::lens_ask::{AskDepth, LensAskHost};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[test]
fn exec_and_mcp_agent_forward_lens_depth_and_ask_helper_via_lens_ask() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) = make_vm(dir.path(), "lensvm", "windows", json!({}));
    mark_running(&run_dir);
    store::set_allow_mcp(&machines, "lensvm", true).unwrap();
    store::set_allow_mcp_exec(&machines, "lensvm", true).unwrap();

    // Simulate a running helper that pre-opened `lens-ask` before Seatbelt.
    let host_ask = Arc::new(LensAskHost::open(&run_dir, false).unwrap());
    let seen_depths = Arc::new(Mutex::new(Vec::<AskDepth>::new()));

    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);
    let host_ask_bg = Arc::clone(&host_ask);
    let seen_depths_bg = Arc::clone(&seen_depths);
    let broker = MockBroker::start_with_hello(
        &v2_sock,
        3,
        guesthouse_guest_exec::v2::HelloV2::new(
            guesthouse_guest_exec::v2::DEFAULT_MAX_STREAMS,
            guesthouse_guest_exec::v2::DEFAULT_INITIAL_WINDOW,
        )
        .with_feature(guesthouse_guest_exec::v2::FEATURE_LENS_CAPTURE),
        move |_| {
            seen_depths_bg.lock().unwrap().push(host_ask_bg.poll().depth);
            MockOutcome::Exec(MockExecReply::Script {
                stdout: b"ok".to_vec(),
                stderr: b"".to_vec(),
                exit_code: Some(0),
                error: None,
                message: None,
                duration_ms: 5,
                delay: Duration::ZERO,
            })
        },
    );

    // 1. CLI `exec --lens` asks helper for Light without setting LensOpen.depth.
    let (code, _, _) = call_cli(&machines, &["exec", "lensvm", "--lens", "--json", "--", "a.exe"]);
    assert_eq!(code, 0);
    assert_eq!(host_ask.poll().depth, AskDepth::Off, "lease must clear on CLI exit");

    // 2. CLI `exec --lens-depth deep` turns Lens on and asks helper for Deep.
    let (code, _, _) =
        call_cli(&machines, &["exec", "lensvm", "--lens-depth", "deep", "--json", "--", "b.exe"]);
    assert_eq!(code, 0);
    assert_eq!(host_ask.poll().depth, AskDepth::Off);

    // 3. MCP `mcp-agent` with `lens_depth: "deep"` turns Lens on and asks helper for Deep.
    let (_, resp) = run_agent_once(
        &machines,
        "lensvm",
        r#"{"op":"exec","command":"c.exe","lens_depth":"deep"}"#,
        v2_sock.clone(),
    );
    assert_eq!(resp["ok"], true, "{resp}");
    assert_eq!(host_ask.poll().depth, AskDepth::Off);

    // Invalid MCP `lens_depth` values are rejected with `invalid_argument` before touching broker.
    for bad in [
        r#"{"op":"exec","command":"x","lens_depth":"abyssal"}"#,
        r#"{"op":"exec","command":"x","lens":"off","lens_depth":"deep"}"#,
        r#"{"op":"exec","command":"x","lens_depth":1}"#,
    ] {
        let (_, resp) = run_agent_once(&machines, "lensvm", bad, v2_sock.clone());
        assert_eq!(resp["ok"], false, "{bad}: {resp}");
        assert_eq!(resp["code"], "invalid_argument", "{bad}: {resp}");
    }

    let recorded = broker.recorded.clone();
    broker.join();

    assert_eq!(*seen_depths.lock().unwrap(), vec![AskDepth::Light, AskDepth::Deep, AskDepth::Deep]);
    let opens = recorded.lock().unwrap();
    let get_lens = |idx: usize| match &opens[idx] {
        OpenKind::Exec(req) => req.lens.clone().unwrap(),
        other => panic!("expected Exec, got {other:?}"),
    };
    assert_eq!((get_lens(0).mode, get_lens(0).depth), (LensMode::Auto, None));
    assert_eq!((get_lens(1).mode, get_lens(1).depth), (LensMode::Auto, Some(LensDepth::Deep)));
    assert_eq!((get_lens(2).mode, get_lens(2).depth), (LensMode::Auto, Some(LensDepth::Deep)));
}
