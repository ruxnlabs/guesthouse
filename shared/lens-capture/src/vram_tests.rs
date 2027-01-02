use crate::*;
use guesthouse_guest_exec::{DigestAlloc, DigestVram};

const MS: u64 = 1_000_000;
const MIB: u64 = 1024 * 1024;

/// The name that a callstack goes by.
fn named(stack: &[&str]) -> FrameName {
    let stack: Vec<String> = stack.iter().map(|&frame| frame.to_owned()).collect();
    representative_frame(&stack).into()
}

#[test]
fn vram_tracker_distinguishes_steady_state_churn_from_leaks() {
    let mut steady = VramTracker::new(Some(1024 * MIB));
    for handle in 1..=200u64 {
        steady.on_alloc(7, handle, 16 * MIB, handle * MS, named(&["game.exe!TransientUpload"]));
        steady.on_free(7, handle);
    }
    let s = steady.summary();
    assert_eq!(s.live_allocs, 0);
    assert_eq!(s.live_bytes, 0);
    assert_eq!(s.peak_bytes, 16 * MIB);
    assert_eq!(s.total_allocs, 200);
    assert_eq!(s.total_frees, 200);
    assert!(!s.cap_exceeded);
    assert_eq!(
        s.hotspots,
        vec![AllocHotspot { frame: "game.exe!TransientUpload".into(), live_bytes: 16 * MIB, count: 1 }]
    );

    let mut leaky = VramTracker::new(Some(512 * MIB));
    for i in 1..=10u64 {
        leaky.on_alloc(7, i, 64 * MIB, i * MS, named(&["game.exe!CreateTexture2D"]));
    }
    leaky.on_alloc(7, 99, 128 * MIB, 11 * MS, named(&["game.exe!CreateShadowMap"]));
    leaky.on_free(7, 99);
    let l = leaky.summary();
    assert_eq!(l.live_allocs, 10);
    assert_eq!(l.live_bytes, 640 * MIB);
    assert_eq!(l.peak_bytes, 768 * MIB);
    assert!(l.cap_exceeded);
    assert_eq!(
        l.to_digest_vram(),
        DigestVram { live_mb: Some(640), peak_mb: Some(768), cap_mb: Some(512), source: None }
    );
    assert_eq!(
        l.to_digest_allocs(3),
        vec![DigestAlloc { frame: "game.exe!CreateTexture2D".into(), mb: 640, count: 10 }]
    );
}

#[test]
fn vram_tracker_peak_live_snapshot_survives_process_exit_lifo_teardown() {
    let mut stack_33: Vec<String> = vec![
        "d3d11.dll+0x1000".into(),
        "dxgi.dll+0x2000".into(),
        "nvwgf2umx.dll+0x3000".into(),
        "imgui_vram_d3d11.exe!ImGui::CreateFontAtlas (imgui.cpp:108)".into(),
    ];
    for i in 4..33 {
        stack_33.push(format!("imgui_vram_d3d11.exe!caller_{i}"));
    }
    assert_eq!(stack_33.len(), 33);

    let mut tracker = VramTracker::new(None);
    for h in 1..=4u64 {
        tracker.on_alloc(42, h, 64 * MIB, h * MS, representative_frame(&stack_33).into());
    }
    // Simulate process-exit LIFO teardown of all leaked allocations.
    for h in (1..=4u64).rev() {
        tracker.on_free(42, h);
    }
    let summary = tracker.summary();
    assert_eq!(summary.live_allocs, 0);
    assert_eq!(summary.live_bytes, 0);
    assert_eq!(summary.peak_bytes, 256 * MIB);
    assert_eq!(
        summary.to_digest_vram(),
        DigestVram { live_mb: Some(0), peak_mb: Some(256), cap_mb: None, source: None }
    );
    assert_eq!(
        summary.to_digest_allocs(4),
        vec![DigestAlloc {
            frame: "imgui_vram_d3d11.exe!ImGui::CreateFontAtlas (imgui.cpp:108)".into(),
            mb: 256,
            count: 4,
        }]
    );
}

#[test]
fn what_was_live_at_the_peak_is_known_after_all_of_it_is_gone() {
    // As many as are remembered, and more than that.
    for count in [3, 5_000u64] {
        let mut vram = VramTracker::new(None);
        for handle in 1..=count {
            vram.on_alloc(7, handle, MIB, handle, named(&["game.exe!Load"]));
        }
        for handle in 1..=count {
            vram.on_free(7, handle);
        }
        // A smaller peak later on changes nothing.
        vram.on_alloc(7, 1, MIB, 1, named(&["game.exe!Later"]));
        vram.on_free(7, 1);
        let summary = vram.summary();
        assert_eq!((summary.live_bytes, summary.peak_bytes), (0, count * MIB));
        assert_eq!(summary.hotspots[0].frame, "game.exe!Load");
        assert_eq!(summary.hotspots.len(), 1);
    }
}
