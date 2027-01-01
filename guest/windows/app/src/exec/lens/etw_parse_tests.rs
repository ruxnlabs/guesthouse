use super::*;
use crate::exec::lens::correlate::RawCapture;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_capture::representative_frame;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

#[test]
fn etw_binary_payload_parsers_decode_cswitch_image_alloc_and_stackwalk() {
    let mut cs = Vec::new();
    cs.extend_from_slice(&42u32.to_le_bytes());
    cs.extend_from_slice(&99u32.to_le_bytes());
    let parsed_cs = parse_cswitch_payload(&cs).unwrap();
    assert_eq!((parsed_cs.new_tid, parsed_cs.old_tid), (42, 99));
    assert_eq!(parsed_cs.old_leaves, Leaves::Waits, "without the state");
    // The priorities, the C-state, a spare byte, the wait's reason and its mode come before the state.
    cs.extend_from_slice(&[8, 9, 1, 0, 32, 1]);
    for (state, leaves) in
        [(1, Leaves::Ready), (7, Leaves::Ready), (4, Leaves::Ends), (5, Leaves::Waits), (0xFF, Leaves::Waits)]
    {
        let whole = [&cs[..], &[state, 3], &[0; 8]].concat();
        assert_eq!(whole.len(), 24);
        assert_eq!(parse_cswitch_payload(&whole).unwrap().old_leaves, leaves, "state {state}");
    }
    assert_eq!(parse_cswitch_payload(&cs).unwrap().old_leaves, Leaves::Waits, "cut off before the state");
    assert!(parse_cswitch_payload(&cs[..7]).is_none());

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
    assert_eq!(stackwalk_ids(&sw), Some((pid, tid)));
    assert_eq!(stackwalk_ids(&sw[..15]), None);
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
        counter_start: None,
        counter_end: None,
        counter_freq: None,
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
}

#[test]
fn kernel_profile_fallback_retries_only_on_error_not_supported() {
    const BASE: u32 =
        WIN_EVENT_TRACE_FLAG_CSWITCH | WIN_EVENT_TRACE_FLAG_IMAGE_LOAD | WIN_EVENT_TRACE_FLAG_THREAD;
    const FULL: u32 = WIN_EVENT_TRACE_FLAG_PROFILE | BASE;

    let mut seen = Vec::new();
    let res = start_kernel_with_profile_fallback(
        FULL,
        BASE,
        || false,
        |flags| {
            seen.push(flags);
            Ok(42u64)
        },
    );
    assert_eq!(res.unwrap(), (42, true));
    assert_eq!(seen, [FULL]);

    let mut seen = Vec::new();
    let res = start_kernel_with_profile_fallback(
        FULL,
        BASE,
        || false,
        |flags| {
            seen.push(flags);
            if flags == FULL {
                Err(std::io::Error::from_raw_os_error(WIN_ERROR_NOT_SUPPORTED))
            } else {
                Ok(99u64)
            }
        },
    );
    assert_eq!(res.unwrap(), (99, false));
    assert_eq!(seen, [FULL, BASE]);

    // When the fallback also fails, propagate the error rather than claiming success.
    let mut seen = Vec::new();
    let err = start_kernel_with_profile_fallback::<u64, _, _>(
        FULL,
        BASE,
        || false,
        |flags| {
            seen.push(flags);
            Err(std::io::Error::from_raw_os_error(if flags == FULL { WIN_ERROR_NOT_SUPPORTED } else { 1450 }))
        },
    )
    .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(1450));
    assert_eq!(seen, [FULL, BASE]);

    // Any error other than ERROR_NOT_SUPPORTED (e.g. ERROR_ACCESS_DENIED = 5) must not retry.
    let mut seen = Vec::new();
    let err = start_kernel_with_profile_fallback::<u64, _, _>(
        FULL,
        BASE,
        || false,
        |flags| {
            seen.push(flags);
            Err(std::io::Error::from_raw_os_error(5))
        },
    )
    .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(5));
    assert_eq!(seen, [FULL]);

    // Identical flag sets must not retry redundantly.
    let mut seen = Vec::new();
    let err = start_kernel_with_profile_fallback::<u64, _, _>(
        BASE,
        BASE,
        || false,
        |flags| {
            seen.push(flags);
            Err(std::io::Error::from_raw_os_error(WIN_ERROR_NOT_SUPPORTED))
        },
    )
    .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(WIN_ERROR_NOT_SUPPORTED));
    assert_eq!(seen, [BASE]);

    // Shutdown active before the initial call aborts immediately without calling start.
    let mut seen = Vec::new();
    let err = start_kernel_with_profile_fallback::<u64, _, _>(
        FULL,
        BASE,
        || true,
        |flags| {
            seen.push(flags);
            Ok(1)
        },
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Interrupted);
    assert!(seen.is_empty(), "must not start session once shutdown is active");

    // Shutdown starting during the first StartTraceW suppresses the PROFILE fallback retry.
    let shutting_down = AtomicBool::new(false);
    let mut seen = Vec::new();
    let err = start_kernel_with_profile_fallback::<u64, _, _>(
        FULL,
        BASE,
        || shutting_down.load(Ordering::SeqCst),
        |flags| {
            seen.push(flags);
            shutting_down.store(true, Ordering::SeqCst);
            Err(std::io::Error::from_raw_os_error(WIN_ERROR_NOT_SUPPORTED))
        },
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Interrupted);
    assert_eq!(seen, [FULL], "must not retry without PROFILE after shutdown begins");
}

#[test]
fn etw_runtime_failures_are_never_swallowed_and_gpu_filter_retries_after_error() {
    // 1. TraceSetInformation return evaluation.
    assert_eq!(trace_stack_tracing_note(WIN_ERROR_SUCCESS), None);
    let stack_note = trace_stack_tracing_note(5).expect("non-zero TraceSetInformation must emit note");
    assert!(stack_note.contains("error 5"), "{stack_note}");

    // 2. EnableTraceEx2 failure must NOT persist `gpu_pids` so the next call retries.
    let mut applied: Option<Vec<u32>> = None;
    let mut calls = 0u32;
    let err = apply_gpu_filter_update(&mut applied, &[100, 200], |pids| {
        calls += 1;
        assert_eq!(pids, &[100, 200]);
        Err("DXGI: access denied")
    })
    .unwrap_err();
    assert_eq!(err, "DXGI: access denied");
    assert!(applied.is_none(), "failed filter must not be cached");
    assert_eq!(calls, 1);

    // Retrying with the same PIDs invokes EnableTraceEx2 again and caches on success.
    assert_eq!(
        apply_gpu_filter_update(&mut applied, &[100, 200], |_| {
            calls += 1;
            Ok::<(), &str>(())
        }),
        Ok(true)
    );
    assert_eq!(applied.as_deref(), Some(&[100, 200][..]));
    assert_eq!(calls, 2);

    // Identical PIDs after success are a no-op; empty PIDs are a no-op.
    assert_eq!(
        apply_gpu_filter_update(&mut applied, &[100, 200], |_| {
            calls += 1;
            Ok::<(), &str>(())
        }),
        Ok(false)
    );
    assert_eq!(
        apply_gpu_filter_update(&mut applied, &[], |_| {
            calls += 1;
            Ok::<(), &str>(())
        }),
        Ok(false)
    );
    assert_eq!(calls, 2);

    // 3. ProcessTrace exit classification.
    assert_eq!(classify_process_trace_exit("GuesthouseLensGpu", WIN_ERROR_SUCCESS, true), None);
    assert_eq!(classify_process_trace_exit("GuesthouseLensGpu", WIN_ERROR_CANCELLED, true), None);
    let stop_err = classify_process_trace_exit("GuesthouseLensGpu", 6, true).unwrap();
    assert!(stop_err.contains("GuesthouseLensGpu") && stop_err.contains("6"), "{stop_err}");

    let unexpected_zero = classify_process_trace_exit("GuesthouseLensKernel", WIN_ERROR_SUCCESS, false)
        .expect("unexpected early ProcessTrace(0) must be flagged");
    assert!(unexpected_zero.contains("stopped unexpectedly"), "{unexpected_zero}");

    let unexpected_cancel =
        classify_process_trace_exit("GuesthouseLensGpu", WIN_ERROR_CANCELLED, false).unwrap();
    assert!(unexpected_cancel.contains("1223"), "{unexpected_cancel}");

    let runtime_err = classify_process_trace_exit("GuesthouseLensGpu", 4201, false).unwrap();
    assert!(runtime_err.contains("4201"), "{runtime_err}");
}

#[test]
fn gpu_filter_partial_failure_invalidates_cache_for_revert_sequence_a_b_a() {
    let mut cached: Option<Vec<u32>> = None;
    let mut dxgi_pids: Vec<u32> = Vec::new();
    let mut dxgkrnl_pids: Vec<u32> = Vec::new();
    let mut provider_calls: Vec<(&'static str, Vec<u32>)> = Vec::new();

    // Step 1: A -> both providers accept A.
    let res_a1 = apply_gpu_filter_update(&mut cached, &[100], |pids| -> Result<(), &'static str> {
        dxgi_pids = pids.to_vec();
        provider_calls.push(("DXGI", pids.to_vec()));
        dxgkrnl_pids = pids.to_vec();
        provider_calls.push(("DxgKrnl", pids.to_vec()));
        Ok(())
    });
    assert_eq!(res_a1, Ok(true));
    assert_eq!(cached.as_deref(), Some(&[100][..]));
    assert_eq!((dxgi_pids.as_slice(), dxgkrnl_pids.as_slice()), (&[100][..], &[100][..]));

    // Step 2: B -> DXGI applies B, DxgKrnl fails! Cache MUST be invalidated to None.
    let res_b = apply_gpu_filter_update(&mut cached, &[200], |pids| -> Result<(), &'static str> {
        dxgi_pids = pids.to_vec();
        provider_calls.push(("DXGI", pids.to_vec()));
        provider_calls.push(("DxgKrnl", pids.to_vec()));
        Err("DxgKrnl: failed")
    });
    assert_eq!(res_b, Err("DxgKrnl: failed"));
    assert_eq!(cached, None, "partial failure must invalidate cached PIDs");
    assert_eq!(dxgi_pids, [200], "DXGI diverged to B before DxgKrnl failed");
    assert_eq!(dxgkrnl_pids, [100], "DxgKrnl still held A");

    // Step 3: revert to A -> must return Ok(true) and re-apply BOTH DXGI and DxgKrnl.
    provider_calls.clear();
    let res_a2 = apply_gpu_filter_update(&mut cached, &[100], |pids| -> Result<(), &'static str> {
        dxgi_pids = pids.to_vec();
        provider_calls.push(("DXGI", pids.to_vec()));
        dxgkrnl_pids = pids.to_vec();
        provider_calls.push(("DxgKrnl", pids.to_vec()));
        Ok(())
    });
    assert_eq!(res_a2, Ok(true), "reverting to A after partial failure must re-apply both providers");
    assert_eq!(cached.as_deref(), Some(&[100][..]));
    assert_eq!(provider_calls, vec![("DXGI", vec![100]), ("DxgKrnl", vec![100])]);
    assert_eq!((dxgi_pids.as_slice(), dxgkrnl_pids.as_slice()), (&[100][..], &[100][..]));
}

#[test]
fn stack_tracing_failure_and_control_trace_errors_surface_faults_for_all_captures() {
    // 1. CPU profiling fallback alone does not blind captures.
    let mut notes = Vec::new();
    let mut is_blind = false;
    apply_kernel_startup_status(false, None, &mut notes, &mut is_blind);
    assert!(!is_blind);
    assert_eq!(notes, vec![NO_CPU_PROFILING]);

    // 2. TraceSetInformation failure blinds both initial and later-joining captures.
    let stack_note = trace_stack_tracing_note(5).unwrap();
    for _capture in 0..2 {
        let mut cap_notes = Vec::new();
        let mut cap_blind = false;
        apply_kernel_startup_status(true, Some(&stack_note), &mut cap_notes, &mut cap_blind);
        assert!(cap_blind, "stack_tracing_note must set is_blind = true");
        assert_eq!(cap_notes, vec![stack_note.clone()]);
    }

    // 3. ControlTraceW success sums both sessions with zero errors.
    let ok =
        combine_session_lost("GuesthouseLensKernel", Ok((3, 1)), "GuesthouseLensGpu", Ok((4, 2)), "query");
    assert_eq!(ok, SessionLostQuery { events_lost: 7, buffers_lost: 3, ..Default::default() });

    // 4. ControlTraceW error on either or both sessions is never swallowed as (0, 0).
    let partial =
        combine_session_lost("GuesthouseLensKernel", Err(4201), "GuesthouseLensGpu", Ok((2, 1)), "query");
    assert_eq!((partial.events_lost, partial.buffers_lost), (2, 1));
    assert_eq!(partial.errors.len(), 1);
    assert!(
        partial.errors[0].contains("GuesthouseLensKernel")
            && partial.errors[0].contains("query")
            && partial.errors[0].contains("4201"),
        "{:?}",
        partial.errors
    );

    let both_err = combine_session_lost("GuesthouseLensKernel", Err(6), "GuesthouseLensGpu", Err(5), "stop");
    assert_eq!((both_err.events_lost, both_err.buffers_lost), (0, 0));
    assert_eq!(both_err.errors.len(), 2);
    assert!(both_err.errors[0].contains("stop") && both_err.errors[0].contains('6'));
    assert!(both_err.errors[1].contains("stop") && both_err.errors[1].contains('5'));
}

#[test]
fn ensure_hub_aborts_and_stops_sessions_when_shutdown_begins_during_start_hub() {
    #[derive(Debug, PartialEq, Eq)]
    struct FakeHub {
        id: u32,
        consumers: Vec<&'static str>,
    }

    // 1. Shutdown flips while `start_hub` is running: hub is NOT published, `stop_hub` tears
    //    down both sessions immediately, and consumers are returned for bounded join outside lock.
    let hub_slot: Mutex<Option<FakeHub>> = Mutex::new(None);
    let shutting_down = AtomicBool::new(false);
    let stopped_ids: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    let ready_calls = AtomicUsize::new(0);
    let start_calls = AtomicUsize::new(0);

    let (err, consumers, aborted_for_shutdown) = ensure_hub_unless_shutting_down(
        &hub_slot,
        || shutting_down.load(Ordering::SeqCst),
        || {
            start_calls.fetch_add(1, Ordering::SeqCst);
            shutting_down.store(true, Ordering::SeqCst);
            Ok(FakeHub { id: 7, consumers: vec!["kernel", "gpu"] })
        },
        |started| {
            stopped_ids.lock().unwrap().push(started.id);
            started.consumers
        },
        |_| {
            ready_calls.fetch_add(1, Ordering::SeqCst);
        },
    )
    .expect_err("hub started while shutdown began must be aborted instead of published");

    assert_eq!(err.kind(), ErrorKind::Interrupted);
    assert!(aborted_for_shutdown);
    assert_eq!(consumers, vec!["kernel", "gpu"]);
    assert_eq!(stopped_ids.lock().unwrap().as_slice(), &[7]);
    assert!(hub_slot.lock().unwrap().is_none(), "aborted hub must never be stored in HUB");
    assert_eq!(ready_calls.load(Ordering::SeqCst), 0, "on_ready must not run after shutdown");
    assert_eq!(start_calls.load(Ordering::SeqCst), 1);

    // 2. Subsequent acquire while `shutting_down` is true never calls `start_hub` again.
    let (err2, consumers2, aborted2) = ensure_hub_unless_shutting_down(
        &hub_slot,
        || shutting_down.load(Ordering::SeqCst),
        || {
            start_calls.fetch_add(1, Ordering::SeqCst);
            Ok(FakeHub { id: 8, consumers: vec!["kernel", "gpu"] })
        },
        |started| started.consumers,
        |_| {
            ready_calls.fetch_add(1, Ordering::SeqCst);
        },
    )
    .expect_err("acquire after shutdown must fail immediately");
    assert_eq!(err2.kind(), ErrorKind::Interrupted);
    assert!(aborted2);
    assert!(consumers2.is_empty());
    assert_eq!(start_calls.load(Ordering::SeqCst), 1, "nothing may reopen sessions after shutdown");
    assert!(hub_slot.lock().unwrap().is_none());

    // 3. Concurrent race: starter is inside `start_hub` under `lifecycle`, shutdown flips to true,
    //    and a second acquirer waits on `lifecycle`; starter stops its hub without publishing and
    //    the waiter is rejected immediately without starting a new hub.
    let lifecycle = Arc::new(Mutex::new(()));
    let conc_hub: Arc<Mutex<Option<FakeHub>>> = Arc::new(Mutex::new(None));
    let conc_shutdown = Arc::new(AtomicBool::new(false));
    let conc_starts = Arc::new(AtomicUsize::new(0));
    let conc_stops = Arc::new(AtomicUsize::new(0));
    let entered_start = Arc::new(Barrier::new(2));
    let release_start = Arc::new(Barrier::new(2));

    let t1 = {
        let lifecycle = Arc::clone(&lifecycle);
        let conc_hub = Arc::clone(&conc_hub);
        let conc_shutdown = Arc::clone(&conc_shutdown);
        let conc_starts = Arc::clone(&conc_starts);
        let conc_stops = Arc::clone(&conc_stops);
        let entered_start = Arc::clone(&entered_start);
        let release_start = Arc::clone(&release_start);
        thread::spawn(move || {
            let _guard = lifecycle.lock().unwrap();
            ensure_hub_unless_shutting_down(
                &conc_hub,
                || conc_shutdown.load(Ordering::SeqCst),
                || {
                    conc_starts.fetch_add(1, Ordering::SeqCst);
                    entered_start.wait();
                    release_start.wait();
                    Ok(FakeHub { id: 11, consumers: vec!["kernel", "gpu"] })
                },
                |started| {
                    conc_stops.fetch_add(1, Ordering::SeqCst);
                    started.consumers
                },
                |_| panic!("on_ready must not execute when shutdown raced with start_hub"),
            )
        })
    };

    entered_start.wait();
    conc_shutdown.store(true, Ordering::SeqCst);
    let t2 = {
        let lifecycle = Arc::clone(&lifecycle);
        let conc_hub = Arc::clone(&conc_hub);
        let conc_shutdown = Arc::clone(&conc_shutdown);
        let conc_starts = Arc::clone(&conc_starts);
        thread::spawn(move || {
            let _guard = lifecycle.lock().unwrap();
            ensure_hub_unless_shutting_down(
                &conc_hub,
                || conc_shutdown.load(Ordering::SeqCst),
                || {
                    conc_starts.fetch_add(1, Ordering::SeqCst);
                    Ok(FakeHub { id: 12, consumers: vec!["kernel", "gpu"] })
                },
                |started| started.consumers,
                |_| panic!("waiter must not acquire hub after shutdown"),
            )
        })
    };
    release_start.wait();

    let (e1, c1, sd1) = t1.join().unwrap().unwrap_err();
    let (e2, c2, sd2) = t2.join().unwrap().unwrap_err();
    assert_eq!((e1.kind(), c1, sd1), (ErrorKind::Interrupted, vec!["kernel", "gpu"], true));
    assert_eq!((e2.kind(), c2, sd2), (ErrorKind::Interrupted, Vec::<&str>::new(), true));
    assert_eq!(conc_starts.load(Ordering::SeqCst), 1);
    assert_eq!(conc_stops.load(Ordering::SeqCst), 1);
    assert!(conc_hub.lock().unwrap().is_none());

    // 4. Normal path publishes once, reuses on second call, and rejects once shutdown begins.
    let live_hub: Mutex<Option<FakeHub>> = Mutex::new(None);
    let live_shutdown = AtomicBool::new(false);
    let live_starts = AtomicUsize::new(0);
    let id1 = ensure_hub_unless_shutting_down(
        &live_hub,
        || live_shutdown.load(Ordering::SeqCst),
        || {
            live_starts.fetch_add(1, Ordering::SeqCst);
            Ok(FakeHub { id: 21, consumers: vec!["kernel", "gpu"] })
        },
        |started| started.consumers,
        |hub| hub.id,
    )
    .expect("startup before shutdown must succeed");
    let id2 = ensure_hub_unless_shutting_down(
        &live_hub,
        || live_shutdown.load(Ordering::SeqCst),
        || {
            live_starts.fetch_add(1, Ordering::SeqCst);
            Ok(FakeHub { id: 22, consumers: vec![] })
        },
        |started| started.consumers,
        |hub| hub.id,
    )
    .expect("second acquire reuses published hub");
    assert_eq!((id1, id2, live_starts.load(Ordering::SeqCst)), (21, 21, 1));
    live_shutdown.store(true, Ordering::SeqCst);
    let (e3, c3, sd3) = ensure_hub_unless_shutting_down(
        &live_hub,
        || live_shutdown.load(Ordering::SeqCst),
        || Ok(FakeHub { id: 23, consumers: vec![] }),
        |started| started.consumers,
        |_| panic!("must not hand out lease on existing hub after shutdown"),
    )
    .unwrap_err();
    assert_eq!((e3.kind(), c3.is_empty(), sd3), (ErrorKind::Interrupted, true, true));
}

type TestSubscribers = Mutex<HashMap<&'static str, (Vec<u32>, Arc<Mutex<RawCapture>>)>>;

#[test]
fn gpu_filter_fault_marks_exact_snapshotted_captures_including_departed_and_never_late_joiner() {
    let gpu_filter = Mutex::new(());
    let subscribers: TestSubscribers = Mutex::new(HashMap::new());
    let hub_gpu_pids: Mutex<Option<Vec<u32>>> = Mutex::new(None);

    let raw_a = Arc::new(Mutex::new(RawCapture::default()));
    let raw_b = Arc::new(Mutex::new(RawCapture::default()));
    let raw_idle = Arc::new(Mutex::new(RawCapture::default()));
    let raw_c = Arc::new(Mutex::new(RawCapture::default()));
    {
        let mut map = subscribers.lock().unwrap();
        map.insert("A", (vec![100], Arc::clone(&raw_a)));
        map.insert("B", (vec![200], Arc::clone(&raw_b)));
        map.insert("idle", (Vec::new(), Arc::clone(&raw_idle)));
    }

    // Snapshot captures A and B; while `EnableTraceEx2` is in flight, A departs and C joins.
    let mut removed_a = None;
    refresh_gpu_filter_serialized(
        &gpu_filter,
        || {
            let map = subscribers.lock().unwrap();
            snapshot_gpu_filter_targets(map.values().map(|(pids, raw)| (pids.as_slice(), raw)), 8)
        },
        |chosen| {
            assert_eq!(chosen, &[100, 200]);
            {
                let mut map = subscribers.lock().unwrap();
                removed_a = map.remove("A").map(|(_, raw)| raw);
                map.insert("C", (vec![300], Arc::clone(&raw_c)));
            }
            let mut cached = hub_gpu_pids.lock().unwrap();
            apply_gpu_filter_update(&mut cached, chosen, |_| Err("DXGI: access denied".to_owned()))
                .map(|_| ())
        },
    );

    // Departed capture A and still-active capture B both received the exact GPU filter fault.
    let departed_a = removed_a.expect("capture A departed before EnableTraceEx2 returned");
    for (name, raw) in [("A", &departed_a), ("B", &raw_b)] {
        let cap = raw.lock().unwrap();
        assert!(cap.etw_blind, "snapshotted capture {name} must be marked blind");
        assert_eq!(cap.etw_errors, vec!["Windows' graphics events can't be enabled: DXGI: access denied"]);
    }
    // Idle capture (no PIDs in `chosen`) and late-joining capture C were NOT falsely poisoned.
    for (name, raw) in [("idle", &raw_idle), ("C", &raw_c)] {
        let cap = raw.lock().unwrap();
        assert!(!cap.etw_blind, "capture {name} must not be falsely marked blind");
        assert!(cap.etw_errors.is_empty(), "capture {name} must not inherit prior failure");
    }
    assert!(hub_gpu_pids.lock().unwrap().is_none(), "failed filter must leave cache invalidated");

    // Capture C's own refresh retries `EnableTraceEx2` because cache is `None`, and succeeds cleanly.
    let mut retried_pids = Vec::new();
    refresh_gpu_filter_serialized(
        &gpu_filter,
        || {
            let map = subscribers.lock().unwrap();
            snapshot_gpu_filter_targets(map.values().map(|(pids, raw)| (pids.as_slice(), raw)), 8)
        },
        |chosen| {
            let mut cached = hub_gpu_pids.lock().unwrap();
            apply_gpu_filter_update(&mut cached, chosen, |pids| {
                retried_pids = pids.to_vec();
                Ok(())
            })
            .map(|_| ())
        },
    );
    assert_eq!(retried_pids, vec![200, 300]);
    assert_eq!(hub_gpu_pids.lock().unwrap().as_deref(), Some(&[200, 300][..]));
    assert!(!raw_c.lock().unwrap().etw_blind);
    assert!(raw_c.lock().unwrap().etw_errors.is_empty());
}

#[test]
fn gpu_filter_shrink_on_end_marks_only_remaining_captures_and_barrier_preserves_inflight_fault() {
    // 1. Shrink during `EtwLease::end()`: A removes itself first, then filter update for remaining B
    //    fails -> only B gets the fault, departing A stays clean.
    let gpu_filter = Mutex::new(());
    let subscribers: TestSubscribers = Mutex::new(HashMap::new());
    let hub_gpu_pids: Mutex<Option<Vec<u32>>> = Mutex::new(Some(vec![100, 200]));
    let raw_a = Arc::new(Mutex::new(RawCapture::default()));
    let raw_b = Arc::new(Mutex::new(RawCapture::default()));
    {
        let mut map = subscribers.lock().unwrap();
        map.insert("A", (vec![100], Arc::clone(&raw_a)));
        map.insert("B", (vec![200], Arc::clone(&raw_b)));
    }

    let ended_a = subscribers.lock().unwrap().remove("A").unwrap().1;
    refresh_gpu_filter_serialized(
        &gpu_filter,
        || {
            let map = subscribers.lock().unwrap();
            snapshot_gpu_filter_targets(map.values().map(|(pids, raw)| (pids.as_slice(), raw)), 8)
        },
        |chosen| {
            assert_eq!(chosen, &[200]);
            let mut cached = hub_gpu_pids.lock().unwrap();
            apply_gpu_filter_update(&mut cached, chosen, |_| Err("DxgKrnl: failed".to_owned())).map(|_| ())
        },
    );
    assert!(!ended_a.lock().unwrap().etw_blind, "already-departed capture must not be poisoned by shrink");
    assert!(ended_a.lock().unwrap().etw_errors.is_empty());
    assert!(raw_b.lock().unwrap().etw_blind, "remaining capture must receive shrink filter fault");
    assert_eq!(
        raw_b.lock().unwrap().etw_errors,
        vec!["Windows' graphics events can't be enabled: DxgKrnl: failed"]
    );

    // 2. Concurrent last-lease `end()`: Thread 1 snapshots A and fails `EnableTraceEx2`; Thread 2
    //    removes A while Thread 1 is in flight and waits on `gpu_filter` before unwrapping `raw_a`.
    let conc_filter = Arc::new(Mutex::new(()));
    let conc_subs: Arc<TestSubscribers> = Arc::new(Mutex::new(HashMap::new()));
    let conc_raw_a = Arc::new(Mutex::new(RawCapture::default()));
    conc_subs.lock().unwrap().insert("A", (vec![400], conc_raw_a));

    let in_apply = Arc::new(Barrier::new(2));
    let removed_before_fault = Arc::new(Barrier::new(2));

    let t1 = {
        let conc_filter = Arc::clone(&conc_filter);
        let conc_subs = Arc::clone(&conc_subs);
        let in_apply = Arc::clone(&in_apply);
        let removed_before_fault = Arc::clone(&removed_before_fault);
        thread::spawn(move || {
            refresh_gpu_filter_serialized(
                &conc_filter,
                || {
                    let map = conc_subs.lock().unwrap();
                    snapshot_gpu_filter_targets(map.values().map(|(pids, raw)| (pids.as_slice(), raw)), 8)
                },
                |chosen| {
                    assert_eq!(chosen, &[400]);
                    in_apply.wait();
                    removed_before_fault.wait();
                    Err("DXGI: busy".to_owned())
                },
            );
        })
    };

    in_apply.wait();
    let detached_a = conc_subs.lock().unwrap().remove("A").unwrap().1;
    removed_before_fault.wait();
    // Matches `EtwLease::end()`'s `drop(lock(&GPU_FILTER))` barrier before unwrapping `RawCapture`.
    drop(lock(&conc_filter));
    let unwrapped = Arc::try_unwrap(detached_a)
        .expect("GPU_FILTER barrier guarantees in-flight updater dropped its Arc clone")
        .into_inner()
        .unwrap();
    t1.join().unwrap();
    assert!(unwrapped.etw_blind, "departed capture must retain in-flight GPU filter fault");
    assert_eq!(unwrapped.etw_errors, vec!["Windows' graphics events can't be enabled: DXGI: busy"]);
}

#[test]
fn stop_leftovers_completes_synchronously_under_guard_and_skips_active_or_shutting_down_hub() {
    let lifecycle = Mutex::new(());
    let hub_slot: Mutex<Option<u32>> = Mutex::new(None);
    let guard_held = AtomicBool::new(true);
    let shutting_down = AtomicBool::new(false);
    let events: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    // 1. Idle hub before shutdown: runs synchronously before guard release.
    let ran = stop_leftovers_if_idle(
        &lifecycle,
        &hub_slot,
        || shutting_down.load(Ordering::SeqCst),
        || {
            assert!(guard_held.load(Ordering::SeqCst), "leftover cleanup must complete while guard is held");
            events.lock().unwrap().push("cleanup");
        },
    );
    assert!(ran, "idle hub before shutdown must stop leftovers synchronously");
    // Release guard after cleanup returns and simulate successor starting its own sessions.
    guard_held.store(false, Ordering::SeqCst);
    events.lock().unwrap().push("guard_released");
    events.lock().unwrap().push("successor_started");
    assert_eq!(events.lock().unwrap().as_slice(), &["cleanup", "guard_released", "successor_started"]);

    // 2. Active hub present: must not stop sessions by name.
    *hub_slot.lock().unwrap() = Some(1);
    let mut stop_calls = 0usize;
    let ran_active = stop_leftovers_if_idle(
        &lifecycle,
        &hub_slot,
        || shutting_down.load(Ordering::SeqCst),
        || stop_calls += 1,
    );
    assert!(!ran_active, "must not stop leftovers when agent already owns a live hub");
    assert_eq!(stop_calls, 0);

    // 3. Shutdown active even with empty hub: must never stop sessions by name.
    *hub_slot.lock().unwrap() = None;
    shutting_down.store(true, Ordering::SeqCst);
    let ran_shutdown = stop_leftovers_if_idle(
        &lifecycle,
        &hub_slot,
        || shutting_down.load(Ordering::SeqCst),
        || stop_calls += 1,
    );
    assert!(!ran_shutdown, "must not run leftover cleanup once shutdown has begun");
    assert_eq!(stop_calls, 0);

    // 4. Concurrent hub startup waits for synchronous leftover cleanup on `lifecycle`.
    let conc_lifecycle = Arc::new(Mutex::new(()));
    let conc_hub: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
    let conc_order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let entered_cleanup = Arc::new(Barrier::new(2));
    let release_cleanup = Arc::new(Barrier::new(2));

    let cleanup_thread = {
        let conc_lifecycle = Arc::clone(&conc_lifecycle);
        let conc_hub = Arc::clone(&conc_hub);
        let conc_order = Arc::clone(&conc_order);
        let entered_cleanup = Arc::clone(&entered_cleanup);
        let release_cleanup = Arc::clone(&release_cleanup);
        thread::spawn(move || {
            stop_leftovers_if_idle(
                &conc_lifecycle,
                &conc_hub,
                || false,
                || {
                    conc_order.lock().unwrap().push("leftover_start");
                    entered_cleanup.wait();
                    release_cleanup.wait();
                    conc_order.lock().unwrap().push("leftover_done");
                },
            )
        })
    };

    entered_cleanup.wait();
    let acquire_thread = {
        let conc_lifecycle = Arc::clone(&conc_lifecycle);
        let conc_hub = Arc::clone(&conc_hub);
        let conc_order = Arc::clone(&conc_order);
        thread::spawn(move || {
            let _guard = conc_lifecycle.lock().unwrap();
            ensure_hub_unless_shutting_down(
                &conc_hub,
                || false,
                || {
                    conc_order.lock().unwrap().push("hub_start");
                    Ok(99u32)
                },
                |_| Vec::<()>::new(),
                |hub| *hub,
            )
        })
    };
    release_cleanup.wait();

    assert!(cleanup_thread.join().unwrap());
    assert_eq!(acquire_thread.join().unwrap().unwrap(), 99);
    assert_eq!(conc_order.lock().unwrap().as_slice(), &["leftover_start", "leftover_done", "hub_start"]);
}

#[test]
fn the_kernels_session_has_two_buffers_for_each_processor_within_windows_limits() {
    let at_least = |processors| SessionBuffers::kernel(processors).at_least;
    assert_eq!([0, 1, 8, 12, 64, 128, 4096, usize::MAX].map(at_least), [16, 16, 16, 24, 128, 256, 256, 256]);
    for processors in [1, 12, 4096] {
        let kernel = SessionBuffers::kernel(processors);
        assert!(kernel.at_least <= kernel.at_most, "{kernel:?}");
        // Windows takes up to 1024 KB.
        assert!(kernel.size_kb <= 1024, "{kernel:?}");
        assert!(kernel.size_kb * kernel.at_most > SessionBuffers::GPU.size_kb * SessionBuffers::GPU.at_most);
    }
}

#[test]
fn the_driver_sessions_losses_and_failures_count_alongside_dxgi() {
    let mut lost = combine_session_lost("kernel", Ok((1, 2)), "gpu", Ok((3, 4)), "query");
    lost.include_optional("render", Ok((5, 6)), "query");
    assert_eq!((lost.events_lost, lost.buffers_lost), (9, 12));
    lost.include_optional("render", Err(6), "stop");
    let mut raw = RawCapture::default();
    lost.report(&mut raw);
    assert_eq!(raw.etw_errors, [control_trace_error_note("render", "stop", 6)]);
    assert!(!raw.etw_blind);
}
