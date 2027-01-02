use crate::*;
use guesthouse_guest_exec::{DigestAlloc, DigestFrames, DigestHotspot, DigestVram, LensSignal};

#[test]
fn digest_precedence_and_600_byte_hard_cap_with_zero_possible_causes() {
    let base = DigestInput { run_id: "run-1".into(), ..DigestInput::default() };
    assert_eq!(classify_signal(&base), LensSignal::Quiet);
    assert_eq!(classify_signal(&DigestInput { frame_stall: true, ..base.clone() }), LensSignal::FrameStall);
    assert_eq!(
        classify_signal(&DigestInput { frame_stall: true, hang: true, ..base.clone() }),
        LensSignal::Hang
    );
    assert_eq!(
        classify_signal(&DigestInput { hang: true, vram_cap: true, ..base.clone() }),
        LensSignal::VramCap
    );
    assert_eq!(
        classify_signal(&DigestInput { vram_cap: true, gpu_stall: true, ..base.clone() }),
        LensSignal::GpuStall
    );
    assert_eq!(
        classify_signal(&DigestInput {
            gpu_stall: true,
            vram_cap: true,
            hang: true,
            frame_stall: true,
            crash: true,
            ..base.clone()
        }),
        LensSignal::Crash
    );

    // Adversarial oversized digest with multi-byte UTF-8 and secret strings MUST trim <= 600 bytes.
    let huge = DigestInput {
        run_id: "run-ü-".repeat(200),
        crash: true,
        primary_id: Some("g1-crash-".repeat(30)),
        exception: Some(format!("0xC0000005 Bearer supersecret {}", "X".repeat(200))),
        own_frame: Some(format!("game.exe!{}::Tick", "Ä".repeat(120))),
        threads: Some(64),
        frames: Some(DigestFrames {
            count: 10_000,
            p50_ms: Some(16.7),
            p95_ms: Some(18.4),
            max_ms: Some(210.5),
            spikes: 42,
        }),
        hotspots: (0..8)
            .map(|i| DigestHotspot {
                frame: format!("module{i}.dll!LongSymbolName_{}", "Ö".repeat(80)),
                on_ms: Some(120.5),
                off_ms: Some(45.2),
            })
            .collect(),
        vram: Some(DigestVram { live_mb: Some(7800), peak_mb: Some(8192), cap_mb: Some(8192), source: None }),
        alloc_hotspots: (0..8)
            .map(|i| DigestAlloc { frame: format!("alloc{i}!{}", "ß".repeat(80)), mb: 512, count: 12 })
            .collect(),
        next: Some("inspect crash.dump and frame.profile ".repeat(20)),
        ..DigestInput::default()
    };
    let digest = build_digest(huge);
    let bytes = serde_json::to_vec(&digest).unwrap();
    assert!(bytes.len() <= MAX_DIGEST_BYTES, "digest {} bytes > {MAX_DIGEST_BYTES}", bytes.len());
    let text = String::from_utf8(bytes).unwrap();
    assert!(!text.contains("possible_causes"), "{text}");
    assert!(!text.contains("supersecret"), "{text}");
    assert_eq!(digest.signal, LensSignal::Crash);
}

#[test]
fn numbers_that_are_none_are_left_out() {
    // Non-finite and negative floats in DigestInput are cleared before serialized_len & round-trip cleanly.
    let bad_floats = DigestInput {
        run_id: "r-nan".into(),
        frame_stall: true,
        frames: Some(DigestFrames {
            count: 10,
            p50_ms: Some(f64::INFINITY),
            p95_ms: Some(f64::NAN),
            max_ms: Some(f64::INFINITY),
            spikes: 1,
        }),
        hotspots: vec![DigestHotspot {
            frame: "game.exe!Tick".into(),
            on_ms: Some(f64::NEG_INFINITY),
            off_ms: Some(-2.5),
        }],
        ..DigestInput::default()
    };
    let digest = build_digest(bad_floats);
    assert_eq!(digest.frames.unwrap().p50_ms, None);
    assert_eq!(digest.frames.unwrap().p95_ms, None);
    assert_eq!(digest.frames.unwrap().max_ms, None);
    assert_eq!(digest.hotspots[0].on_ms, None);
    assert_eq!(digest.hotspots[0].off_ms, None);
    let raw = serde_json::to_vec(&digest).unwrap();
    assert!(raw.len() <= MAX_DIGEST_BYTES);
    let round_trip: guesthouse_guest_exec::LensDigest = serde_json::from_slice(&raw).unwrap();
    assert_eq!(round_trip, digest);
}

#[test]
fn digest_trim_drops_lower_entries_before_truncating_top_hotspot_names() {
    // 1. FrameStall with 4 hotspots + 4 alloc_hotspots: keeps top hotspots readable (> 24 chars,
    // preserving full symbol + file:line) by dropping lower-ranked entries first.
    let stall_top = "nuklear_hud_sim.exe!viewport_sync_readback (viewport_win32_d3d11.c:214)";
    let stall_2nd = "nuklear_hud_sim.exe!frame_capture_present_step (frame_capture.c:142)";
    let stall_digest = build_digest(DigestInput {
        run_id: "r-4272-2".into(),
        frame_stall: true,
        primary_id: Some("g4272-2".into()),
        own_frame: Some(stall_top.into()),
        frames: Some(DigestFrames {
            count: 179,
            p50_ms: Some(16.7),
            p95_ms: Some(18.0),
            max_ms: Some(38.9),
            spikes: 6,
        }),
        hotspots: vec![
            DigestHotspot { frame: stall_top.into(), on_ms: Some(3.0), off_ms: Some(88.1) },
            DigestHotspot { frame: stall_2nd.into(), on_ms: Some(9.0), off_ms: Some(74.4) },
            DigestHotspot {
                frame: "nuklear_hud_sim.exe!hud_render_panel (hud_widgets.c:310)".into(),
                on_ms: Some(2.0),
                off_ms: Some(4.0),
            },
            DigestHotspot {
                frame: "nuklear_hud_sim.exe!main_loop_tick (main.c:95)".into(),
                on_ms: Some(1.0),
                off_ms: Some(1.0),
            },
        ],
        vram: Some(DigestVram { live_mb: Some(0), peak_mb: Some(61), cap_mb: None, source: None }),
        alloc_hotspots: vec![
            DigestAlloc {
                frame: "nuklear_hud_sim.exe!create_staging_tex (viewport_win32_d3d11.c:88)".into(),
                mb: 30,
                count: 3,
            },
            DigestAlloc {
                frame: "nuklear_hud_sim.exe!create_render_target (viewport_win32_d3d11.c:55)".into(),
                mb: 12,
                count: 38,
            },
            DigestAlloc {
                frame: "nuklear_hud_sim.exe!create_font_tex (hud_widgets.c:44)".into(),
                mb: 8,
                count: 1,
            },
        ],
        next: Some("inspect frame.profile".into()),
        ..DigestInput::default()
    });
    let stall_bytes = serde_json::to_vec(&stall_digest).unwrap();
    assert!(stall_bytes.len() <= MAX_DIGEST_BYTES, "len={}", stall_bytes.len());
    assert_eq!(stall_digest.hotspots.len(), 2);
    assert_eq!(stall_digest.hotspots[0].frame, stall_top);
    assert_eq!(stall_digest.hotspots[1].frame, stall_2nd);
    assert!(stall_digest.hotspots[0].frame.len() > 24);

    // 2. Quiet VRAM leak (empty hotspots) with 4 long alloc_hotspots: drops redundant 3rd/4th
    // alloc entries instead of truncating the primary leak frame to 40 or 24 bytes.
    let vram_top = "imgui_vram_d3d11.exe!ImGui_ImplDX11_UpdateTexture (imgui_impl_dx11.cpp:394)";
    let vram_digest = build_digest(DigestInput {
        run_id: "r-4332-2".into(),
        primary_id: Some("g4332-2".into()),
        own_frame: Some(vram_top.into()),
        vram: Some(DigestVram { live_mb: Some(0), peak_mb: Some(3906), cap_mb: None, source: None }),
        alloc_hotspots: vec![
            DigestAlloc { frame: vram_top.into(), mb: 3897, count: 1042 },
            DigestAlloc {
                frame: "imgui_vram_d3d11.exe!CreateDeviceD3D (main.cpp:112)".into(),
                mb: 4,
                count: 1,
            },
            DigestAlloc {
                frame: "imgui_vram_d3d11.exe!CreateRenderTarget (main.cpp:145)".into(),
                mb: 2,
                count: 7,
            },
            DigestAlloc {
                frame: "imgui_vram_d3d11.exe!ImGui_ImplDX11_RenderDrawData (imgui_impl_dx11.cpp:200)".into(),
                mb: 0,
                count: 6,
            },
        ],
        next: Some("inspect vram.alloc".into()),
        ..DigestInput::default()
    });
    let vram_bytes = serde_json::to_vec(&vram_digest).unwrap();
    assert!(vram_bytes.len() <= MAX_DIGEST_BYTES, "len={}", vram_bytes.len());
    assert!(vram_digest.alloc_hotspots.len() >= 2);
    assert_eq!(vram_digest.alloc_hotspots[0].frame, vram_top);
    assert!(vram_digest.alloc_hotspots[0].frame.len() > 24);
}

#[test]
fn a_fault_of_the_graphics_and_a_programs_own_word_are_no_quiet_run() {
    let base = DigestInput { run_id: "r-1".into(), ..Default::default() };
    let signal = |input: DigestInput| classify_signal(&input);
    assert_eq!(signal(DigestInput { faults: 1, frame_stall: true, ..base.clone() }), LensSignal::RenderFault);
    assert_eq!(signal(DigestInput { faults: 1, hang: true, ..base.clone() }), LensSignal::Hang);
    assert_eq!(
        signal(DigestInput { program_failed: true, is_blind: true, ..base.clone() }),
        LensSignal::ProgramFailed
    );
    let digest = build_digest(DigestInput { faults: 3, ..base });
    assert_eq!(digest.faults, Some(3));
}
