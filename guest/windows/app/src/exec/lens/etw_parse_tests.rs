use super::*;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_capture::representative_frame;
use std::collections::{HashMap, HashSet};

#[test]
fn etw_binary_payload_parsers_decode_cswitch_image_alloc_and_stackwalk() {
    let mut cs = Vec::new();
    cs.extend_from_slice(&42u32.to_le_bytes());
    cs.extend_from_slice(&99u32.to_le_bytes());
    let parsed_cs = parse_cswitch_payload(&cs).unwrap();
    assert_eq!((parsed_cs.new_tid, parsed_cs.old_tid), (42, 99));

    let mut img = vec![0u8; 56];
    img[0..8].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
    img[8..16].copy_from_slice(&0x50000u64.to_le_bytes());
    img[16..20].copy_from_slice(&777u32.to_le_bytes());
    for ch in "game.exe\0".encode_utf16() {
        img.extend_from_slice(&ch.to_le_bytes());
    }
    let parsed_img = parse_image_load_64(&img).unwrap();
    assert_eq!((parsed_img.image_base, parsed_img.image_size, parsed_img.pid), (0x1_4000_0000, 0x50000, 777));
    assert_eq!(parsed_img.file_name, "game.exe");

    let mut alloc = Vec::new();
    alloc.extend_from_slice(&1u64.to_le_bytes()); // adapter
    alloc.extend_from_slice(&0xABCDu64.to_le_bytes()); // handle
    alloc.extend_from_slice(&(64u64 << 20).to_le_bytes()); // 64 MiB
    // Win11 26100 real DxgKrnl IDs: 33/34 Adapter, 36/37 Device, 39/40 Terminate, 225/226 Process; v0..=v4.
    let created = parse_dxgkrnl_alloc(33, 3, &alloc).unwrap();
    assert_eq!(
        (created.kind, created.handle, created.bytes, created.is_create),
        (DxgAllocKind::Adapter, 0xABCD, 64 << 20, true)
    );
    let dev_created = parse_dxgkrnl_alloc(36, 4, &alloc).unwrap();
    assert_eq!((dev_created.kind, dev_created.is_create), (DxgAllocKind::Device, true));
    let proc_created = parse_dxgkrnl_alloc(225, 0, &alloc).unwrap();
    assert_eq!((proc_created.kind, proc_created.is_create), (DxgAllocKind::Process, true));
    assert!(parse_dxgkrnl_alloc(33, 5, &alloc).is_none(), "must reject version > 4");
    assert!(parse_dxgkrnl_alloc(33, 3, &alloc[..20]).is_none(), "must reject truncated create");
    for bogus in [16u16, 17, 18] {
        assert!(parse_dxgkrnl_alloc(bogus, 0, &alloc).is_none(), "must reject bogus id {bogus}");
    }
    for (free_id, expected_kind) in [
        (34u16, DxgAllocKind::Adapter),
        (37, DxgAllocKind::Device),
        (39, DxgAllocKind::Adapter),
        (40, DxgAllocKind::Adapter),
        (226, DxgAllocKind::Process),
    ] {
        let freed = parse_dxgkrnl_alloc(free_id, 3, &alloc[..16]).unwrap();
        assert_eq!((freed.kind, freed.handle, freed.is_create), (expected_kind, 0xABCD, false));
    }

    // TDH field priority & AdapterAllocation primary vs Device/Process fallback deduplication.
    assert!(alloc_handle_field_priority("hDxgGlobalAlloc") < alloc_handle_field_priority("hGlobalAlloc"));
    assert!(alloc_handle_field_priority("hGlobalAlloc") < alloc_handle_field_priority("hAllocation"));
    assert!(alloc_handle_field_priority("hAllocation") < alloc_handle_field_priority("pDxgAllocation"));
    assert!(alloc_handle_field_priority("pDxgAllocation") < alloc_handle_field_priority("hVidMmAlloc"));
    assert!(alloc_size_field_priority("allocSize") < alloc_size_field_priority("AllocationSize"));
    assert!(alloc_size_field_priority("AllocationSize") < alloc_size_field_priority("Size"));
    assert!(alloc_size_field_priority("Size") < alloc_size_field_priority("ulSize"));
    assert_eq!(select_vram_alloc_tier(true, true), DxgAllocKind::Adapter);
    assert_eq!(select_vram_alloc_tier(false, true), DxgAllocKind::Device);
    assert_eq!(select_vram_alloc_tier(false, false), DxgAllocKind::Process);
    assert!(should_replay_vram_event(DxgAllocKind::Adapter, DxgAllocKind::Adapter, 33, true));
    assert!(!should_replay_vram_event(DxgAllocKind::Adapter, DxgAllocKind::Device, 36, true));
    assert!(should_replay_vram_event(DxgAllocKind::Device, DxgAllocKind::Adapter, 39, false));

    let mut th = Vec::new();
    th.extend_from_slice(&420u32.to_le_bytes());
    th.extend_from_slice(&9001u32.to_le_bytes());
    let parsed_th = parse_thread_lifecycle(&th).unwrap();
    assert_eq!((parsed_th.pid, parsed_th.tid), (420, 9001));
    assert!(parse_thread_lifecycle(&[0u8; 8]).is_none());

    // Kernel PCs (>= 0x0000_8000_0000_0000) are stripped before frame capping so app frames survive.
    let mut sw = Vec::new();
    sw.extend_from_slice(&12345u64.to_le_bytes());
    sw.extend_from_slice(&10u32.to_le_bytes());
    sw.extend_from_slice(&20u32.to_le_bytes());
    for i in 0..40u64 {
        sw.extend_from_slice(&(0xFFFF_F800_0000_0000u64 + i * 0x10).to_le_bytes());
    }
    sw.extend_from_slice(&0x7FF7_1000u64.to_le_bytes());
    sw.extend_from_slice(&0x7FF7_2000u64.to_le_bytes());
    let (qpc, pid, tid, addrs) = parse_stackwalk_64(&sw).unwrap();
    assert_eq!((qpc, pid, tid, addrs), (12345, 10, 20, vec![0x7FF7_1000, 0x7FF7_2000]));

    // Unaligned extended stack64 payload with leading kernel frames strips kernel PCs cleanly.
    let mut unaligned = vec![0xFFu8];
    unaligned.extend_from_slice(&99u64.to_le_bytes()); // MatchId
    for i in 0..36u64 {
        unaligned.extend_from_slice(&(0xFFFF_F801_0000_0000u64 + i * 8).to_le_bytes());
    }
    unaligned.extend_from_slice(&0x7FF7_3000u64.to_le_bytes());
    unaligned.extend_from_slice(&0u64.to_le_bytes());
    unaligned.extend_from_slice(&0x0000_8000_0000_0000u64.to_le_bytes());
    unaligned.extend_from_slice(&0x7FF7_4000u64.to_le_bytes());
    assert_eq!(parse_extended_stack64_bytes(&unaligned[1..]), vec![0x7FF7_3000, 0x7FF7_4000]);

    // Binary-search nearest stack correlation.
    let sorted = vec![(1_000_000, vec![1]), (5_000_000, vec![2]), (10_000_000, vec![3])];
    assert_eq!(find_nearest_stack(&sorted, 5_500_000, 2_000_000), Some(&[2][..]));
    assert_eq!(find_nearest_stack(&sorted, 9_000_000, 2_000_000), Some(&[3][..]));
    assert_eq!(find_nearest_stack(&sorted, 50_000_000, 2_000_000), None);
}

#[test]
fn gpupv_adapter_alloc_backfill_and_exit_teardown_yield_peak_mb_and_own_hotspots() {
    // Fallback byte parser accepts id=33 with bytes=0 and extracts bytes=64 MiB from id=34.
    let mut start_buf = Vec::new();
    start_buf.extend_from_slice(&1u64.to_le_bytes()); // adapter
    start_buf.extend_from_slice(&0xBEEF_0001u64.to_le_bytes()); // hDxgGlobalAlloc
    start_buf.extend_from_slice(&0u64.to_le_bytes()); // allocSize == 0 on GPU-PV Start
    let ev33 = parse_dxgkrnl_alloc(33, 3, &start_buf).expect("id=33 with bytes=0 must parse");
    assert_eq!(
        (ev33.kind, ev33.handle, ev33.bytes, ev33.is_create),
        (DxgAllocKind::Adapter, 0xBEEF_0001, 0, true)
    );

    let mut stop_buf = Vec::new();
    stop_buf.extend_from_slice(&1u64.to_le_bytes());
    stop_buf.extend_from_slice(&0xBEEF_0001u64.to_le_bytes());
    stop_buf.extend_from_slice(&(64u64 << 20).to_le_bytes()); // allocSize == 64 MiB on GPU-PV Stop
    let ev34 = parse_dxgkrnl_alloc(34, 3, &stop_buf).expect("id=34 with bytes=64 MiB must parse");
    assert_eq!(
        (ev34.kind, ev34.handle, ev34.bytes, ev34.is_create),
        (DxgAllocKind::Adapter, 0xBEEF_0001, 64 << 20, false)
    );

    // Build a 33-frame user-mode stack (leading system frames + own-code caller).
    let mut stack33 = Vec::with_capacity(33);
    stack33.push(0x7FFA_0001_0000); // d3d11.dll
    stack33.push(0x7FFA_0002_0000); // dxgi.dll
    stack33.push(0x7FF7_0000_1200); // imgui_vram_d3d11.exe!LeakTexture
    for i in 3..33u64 {
        stack33.push(0x7FF7_0000_2000 + i * 0x10);
    }

    let sync = ClockSync {
        guest_start_ns: 1_000_000_000,
        guest_end_ns: 2_000_000_000,
        qpc_freq: 10_000_000,
        qpc_start: 10_000_000,
        qpc_end: 20_000_000,
    };
    let pids = HashSet::from([500u32]);
    let resolve = |addrs: &[u64]| -> FrameName {
        let stack: Vec<String> = addrs
            .iter()
            .map(|&a| match a {
                0x7FFA_0001_0000 => "d3d11.dll+0x1000".into(),
                0x7FFA_0002_0000 => "dxgi.dll+0x2000".into(),
                0x7FF7_0000_1200 => "imgui_vram_d3d11.exe!LeakTexture (main.cpp:88)".into(),
                other => format!("imgui_vram_d3d11.exe+0x{:X}", other & 0xFFFF),
            })
            .collect();
        representative_frame(&stack).into()
    };

    // Single id=33 (bytes=0, 33-frame stack) + id=34 (bytes=64 MiB, 0 frames) at same/later QPC
    // (fed out-of-order to verify stable sort `(qpc, !is_create)` and backfill).
    let single_summary = replay_vram_events(
        vec![
            RawVramEvent {
                qpc: 15_000_000,
                pid: 4, // System exit teardown PID
                kind: DxgAllocKind::Adapter,
                event_id: 34,
                handle: 0xBEEF_0001,
                bytes: 64 << 20,
                is_create: false,
                addrs: vec![],
            },
            RawVramEvent {
                qpc: 15_000_000,
                pid: 500,
                kind: DxgAllocKind::Adapter,
                event_id: 33,
                handle: 0xBEEF_0001,
                bytes: 0,
                is_create: true,
                addrs: stack33.clone(),
            },
        ],
        &pids,
        &sync,
        resolve,
    );
    assert_eq!(single_summary.live_bytes, 0);
    assert_eq!(single_summary.to_digest_vram().peak_mb, Some(64));
    assert_eq!(single_summary.hotspots.len(), 1);
    assert_eq!(single_summary.hotspots[0].frame, "imgui_vram_d3d11.exe!LeakTexture (main.cpp:88)");
    assert_eq!(single_summary.hotspots[0].live_bytes, 64 << 20);

    // 5 leaked 64 MiB allocations freed LIFO at exit count in the peak.
    let mut leak_events = Vec::new();
    for idx in 0..5u64 {
        leak_events.push(RawVramEvent {
            qpc: 11_000_000 + idx * 100_000,
            pid: 500,
            kind: DxgAllocKind::Adapter,
            event_id: 33,
            handle: 0xC000 + idx,
            bytes: 0,
            is_create: true,
            addrs: stack33.clone(),
        });
    }
    for idx in (0..5u64).rev() {
        leak_events.push(RawVramEvent {
            qpc: 18_000_000 + (4 - idx) * 10_000,
            pid: 500,
            kind: DxgAllocKind::Adapter,
            event_id: 34,
            handle: 0xC000 + idx,
            bytes: 64 << 20,
            is_create: false,
            addrs: vec![],
        });
    }
    let leak_summary = replay_vram_events(leak_events, &pids, &sync, resolve);
    assert_eq!(leak_summary.to_digest_vram().peak_mb, Some(320));
}

#[test]
fn sample_profile_64_handles_sentinel_pid_tid_lookup_and_ip_fallback() {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0x0000_7FF7_1234_5678u64.to_le_bytes()); // IP
    payload.extend_from_slice(&4444u32.to_le_bytes()); // ThreadId
    payload.extend_from_slice(&1u32.to_le_bytes()); // Count
    assert_eq!(parse_sample_profile_64(&payload), Some((0x0000_7FF7_1234_5678, 4444)));
    assert_eq!(parse_sample_profile_64(&payload[..12]), Some((0x0000_7FF7_1234_5678, 4444)));
    assert_eq!(parse_sample_profile_64(&payload[..11]), None);

    let pids = HashSet::from([777u32]);
    let tid_to_pid = HashMap::from([(4444u32, 777u32), (9999u32, 888u32)]);
    // Classic PerfInfo/SampleProfile emits ProcessId == u32::MAX; must resolve via tid_to_pid.
    assert_eq!(resolve_sample_profile_pid(u32::MAX, 4444, &pids, &tid_to_pid), Some(777));
    assert_eq!(resolve_sample_profile_pid(u32::MAX, 9999, &pids, &tid_to_pid), None);
    assert_eq!(resolve_sample_profile_pid(u32::MAX, 1234, &pids, &tid_to_pid), None);
    // Valid tracked header PID still succeeds even if TID is not yet in map.
    assert_eq!(resolve_sample_profile_pid(777, 1234, &pids, &tid_to_pid), Some(777));

    // Stack selection prefers inline extended stack, then StackWalk, then user-mode [ip] fallback.
    assert_eq!(select_sample_addrs(&[0x1000], Some(&[0x2000]), 0x3000), vec![0x1000]);
    assert_eq!(select_sample_addrs(&[], Some(&[0x2000, 0x2010]), 0x3000), vec![0x2000, 0x2010]);
    assert_eq!(select_sample_addrs(&[], None, 0x0000_7FF7_1234_5678), vec![0x0000_7FF7_1234_5678]);
    assert_eq!(select_sample_addrs(&[], Some(&[]), 0x0000_7FF7_1234_5678), vec![0x0000_7FF7_1234_5678]);
    assert_eq!(select_sample_addrs(&[], None, USER_MODE_ADDR_LIMIT), Vec::<u64>::new());
    assert_eq!(select_sample_addrs(&[], None, 0), Vec::<u64>::new());
}
