use crate::*;

const MIB: u64 = 1024 * 1024;

/// The name that a callstack goes by.
fn named(stack: &[&str]) -> FrameName {
    let stack: Vec<String> = stack.iter().map(|&frame| frame.to_owned()).collect();
    representative_frame(&stack).into()
}

#[test]
fn own_code_frame_attribution_skips_system_and_hex_frames_with_stack0_fallback() {
    let imgui_stack = vec![
        "d3d11.dll+0x123".into(),
        "dxgi.dll+0x456".into(),
        "imgui_vram_d3d11.exe!ImGui::UnregisterFontAtlas (imgui.cpp:42)".into(),
    ];
    assert!(is_system_frame("d3d11.dll+0x123"));
    assert!(is_system_frame("D3D12Core.dll+0x1EBAF0"));
    assert!(is_system_frame("dxgi.dll+0x456"));
    assert!(is_system_frame("dxgmms2.sys+0x900"));
    assert!(is_system_frame("nvwgf2umx.dll+0x200"));
    assert!(is_system_frame("amdxn64.dll+0x200"));
    assert!(is_system_frame("igd10iumd64.dll+0x200"));
    assert!(is_system_frame("vcruntime140.dll!memcpy+0x10"));
    assert!(is_system_frame("msvcp140.dll+0x88"));
    assert!(is_system_frame("mswsock.dll+0x44"));
    assert!(is_system_frame("ws2_32.dll!WSARecv+0x10"));
    assert!(is_system_frame("0x7FF612345678"));
    assert!(!is_system_frame("imgui_vram_d3d11.exe!ImGui::UnregisterFontAtlas (imgui.cpp:42)"));

    // VramTracker attributes leaked VRAM to own-code caller frame past d3d11/dxgi/hex frames.
    let mut vram = VramTracker::new(None);
    vram.on_alloc(7, 1, 64 * MIB, 100, representative_frame(&imgui_stack).into());
    vram.on_alloc(7, 2, 16 * MIB, 110, named(&["0x7FF612345678", "ntdll.dll+0x10", "dxgkrnl.sys+0x20"]));
    let summary = vram.summary();
    assert_eq!(summary.hotspots[0].frame, "imgui_vram_d3d11.exe!ImGui::UnregisterFontAtlas (imgui.cpp:42)");
    assert_eq!(summary.hotspots[0].live_bytes, 64 * MIB);
    // All-system/hex stack falls back to stack[0].
    assert_eq!(summary.hotspots[1].frame, "0x7FF612345678");

    // Cross-PID free matching handles System (PID 4) and different PID frees across tracked PIDs.
    let tracked = std::collections::HashSet::from([7u32, 8u32]);
    assert!(vram.on_free_matching_pids(4, 1, &tracked));
    assert!(vram.on_free_matching_pids(8, 2, &tracked));
    assert_eq!(vram.live_allocs(), 0);
    assert_eq!(vram.live_bytes(), 0);
}
