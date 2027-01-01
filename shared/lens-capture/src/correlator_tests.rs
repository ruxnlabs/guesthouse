use crate::*;

const MS: u64 = 1_000_000;

/// The name that a callstack goes by.
fn named(stack: &[&str]) -> FrameName {
    let stack: Vec<String> = stack.iter().map(|&frame| frame.to_owned()).collect();
    representative_frame(&stack).into()
}

#[test]
fn correlator_identifies_on_cpu_spike_vs_normal_frames() {
    let mut c = FrameCorrelator::new(DEFAULT_SLOW_FRAME_MS);
    // 10 normal 16ms frames + 1 slow 50ms frame.
    let mut t = 0u64;
    for i in 0..10u64 {
        c.add_frame(FrameWindow { frame_id: i, start_ns: t, end_ns: t + 16 * MS });
        for s in 0..16u64 {
            c.add_sample(CpuSample {
                ts_ns: t + s * MS,
                pid: 42,
                tid: 100,
                weight_ms: 1.0,
                frame: named(&["game.exe!RenderLoop"]),
            });
        }
        t += 16 * MS;
    }
    let slow_start = t;
    c.add_frame(FrameWindow { frame_id: 10, start_ns: slow_start, end_ns: slow_start + 50 * MS });
    for s in 0..45u64 {
        c.add_sample(CpuSample {
            ts_ns: slow_start + s * MS,
            pid: 42,
            tid: 100,
            weight_ms: 1.0,
            frame: named(&["game.exe!BuildBVH", "game.exe!UpdateScene"]),
        });
    }
    let report = c.analyze();
    let frames = report.frames.unwrap();
    assert_eq!(frames.count, 11);
    assert_eq!(frames.spikes, 1);
    assert_eq!(frames.max_ms, Some(50.0));
    assert_eq!(report.hotspots[0].frame, "game.exe!BuildBVH");
    assert_eq!(report.hotspots[0].on_ms, 45.0);
    assert_eq!(report.hotspots[0].off_ms, 0.0);
    assert_eq!(report.hotspots[0].slow_share, 1.0);
    assert_eq!(report.hotspots[0].normal_share, 0.0);
}

#[test]
fn correlator_identifies_off_cpu_map_read_wait_spike_via_cswitch() {
    let mut tracker = CSwitchTracker::new(1024);
    let slow_start = 100 * MS;
    let slow_end = 155 * MS;
    // Thread 200 in tracked PID 77 switches out at 105ms and resumes at 149ms (44ms off-CPU wait).
    tracker.on_cswitch(
        CSwitchRecord { ts_ns: 105 * MS, old_pid: 77, old_tid: 200, new_pid: 4, new_tid: 8 },
        |pid| pid == 77,
        None,
    );
    tracker.attach_frame(
        200,
        105 * MS + 100_000,
        named(&["d3d11.dll!ID3D11DeviceContext::Map", "game.exe!ReadbackStaging"]),
    );
    tracker.on_cswitch(
        CSwitchRecord { ts_ns: 149 * MS, old_pid: 4, old_tid: 8, new_pid: 77, new_tid: 200 },
        |pid| pid == 77,
        None,
    );
    let spans = tracker.into_spans();
    assert_eq!(spans.len(), 1);

    let mut c = FrameCorrelator::new(33.3);
    c.add_frame(FrameWindow { frame_id: 1, start_ns: 0, end_ns: 16 * MS });
    c.add_frame(FrameWindow { frame_id: 2, start_ns: slow_start, end_ns: slow_end });
    for span in spans {
        c.add_off_cpu(span);
    }
    let report = c.analyze();
    assert_eq!(report.frames.unwrap().spikes, 1);
    assert_eq!(report.hotspots.len(), 1);
    assert_eq!(report.hotspots[0].frame, "game.exe!ReadbackStaging");
    assert_eq!(report.hotspots[0].on_ms, 0.0);
    assert_eq!(report.hotspots[0].off_ms, 44.0);
}

#[test]
fn correlator_handles_mixed_on_cpu_and_off_cpu_spike() {
    let mut c = FrameCorrelator::new(33.3);
    c.add_frame(FrameWindow { frame_id: 1, start_ns: 0, end_ns: 60 * MS });
    for s in 0..20u64 {
        c.add_sample(CpuSample {
            ts_ns: s * MS,
            pid: 10,
            tid: 1,
            weight_ms: 1.0,
            frame: named(&["game.exe!PhysicsStep"]),
        });
    }
    // Off-CPU span starts inside the frame and extends past frame end: clipped accurately to 35ms.
    c.add_off_cpu(OffCpuSpan {
        start_ns: 25 * MS,
        end_ns: 80 * MS,
        pid: 10,
        tid: 1,
        frame: named(&["game.exe!PhysicsStep"]),
    });
    let report = c.analyze();
    assert_eq!(report.hotspots.len(), 1);
    assert_eq!(report.hotspots[0].frame, "game.exe!PhysicsStep");
    assert_eq!(report.hotspots[0].on_ms, 20.0);
    assert_eq!(report.hotspots[0].off_ms, 35.0);
    let data = report.to_event_data(c.slow_frame_ms());
    assert_eq!(data["slow_frames"], 1);
    assert!(data.get("possible_causes").is_none());
}

#[test]
fn correlator_binary_search_handles_unsorted_and_overlapping_windows() {
    let mut c = FrameCorrelator::new(33.3);
    // Insert windows in reverse/unsorted order, including an overlapping slow window.
    c.add_frame(FrameWindow { frame_id: 3, start_ns: 200 * MS, end_ns: 216 * MS });
    c.add_frame(FrameWindow { frame_id: 1, start_ns: 0, end_ns: 16 * MS });
    c.add_frame(FrameWindow { frame_id: 2, start_ns: 50 * MS, end_ns: 100 * MS });
    c.add_frame(FrameWindow { frame_id: 4, start_ns: 60 * MS, end_ns: 120 * MS });

    c.add_sample(CpuSample {
        ts_ns: 110 * MS,
        pid: 1,
        tid: 1,
        weight_ms: 2.0,
        frame: named(&["game.exe!SlowOnly"]),
    });
    c.add_sample(CpuSample {
        ts_ns: 205 * MS,
        pid: 1,
        tid: 1,
        weight_ms: 1.0,
        frame: named(&["game.exe!Normal"]),
    });
    c.add_off_cpu(OffCpuSpan {
        start_ns: 40 * MS,
        end_ns: 55 * MS,
        pid: 1,
        tid: 1,
        frame: named(&["game.exe!WaitSlow"]),
    });
    let report = c.analyze();
    assert_eq!(report.slow_frame_count, 2);
    assert_eq!(report.normal_frame_count, 2);
    assert_eq!(report.hotspots[0].frame, "game.exe!WaitSlow");
    assert_eq!(report.hotspots[0].off_ms, 5.0);
    assert_eq!(report.hotspots[1].frame, "game.exe!SlowOnly");
    assert_eq!(report.hotspots[1].on_ms, 2.0);
}

#[test]
fn correlator_ranks_enriched_own_code_ahead_of_larger_system_worker_wait() {
    let mut c = FrameCorrelator::new(DEFAULT_SLOW_FRAME_MS);

    // 100 normal 16ms frames: ntdll worker waits across every frame (~3000ms total normal wait),
    // own-code background poll waits ~1200ms in normal frames, while RenderHud spikes rarely (~6ms total).
    let mut t = 0u64;
    for i in 0..100u64 {
        let start = t;
        let end = t + 16 * MS;
        c.add_frame(FrameWindow { frame_id: i, start_ns: start, end_ns: end });
        // 2 threads parked in ntdll (32 ms/frame -> 3200 ms normal total).
        for tid in [201u32, 202] {
            c.add_off_cpu(OffCpuSpan {
                start_ns: start,
                end_ns: end,
                pid: 77,
                tid,
                frame: named(&["ntdll.dll+0x160E44"]),
            });
        }
        // Own-code steady background thread (12 ms/frame -> 1200 ms normal total, ~27.2% normal share).
        c.add_off_cpu(OffCpuSpan {
            start_ns: start,
            end_ns: start + 12 * MS,
            pid: 77,
            tid: 203,
            frame: named(&["nuklear_hud_sim.exe!BackgroundPoll"]),
        });
        if i < 6 {
            c.add_sample(CpuSample {
                ts_ns: start + MS,
                pid: 77,
                tid: 100,
                weight_ms: 1.0,
                frame: named(&["nuklear_hud_sim.exe!RenderHud (nuklear_hud.c:120)"]),
            });
        }
        t = end;
    }

    // 10 slow 155ms frames: ntdll accumulates ~3093ms off-CPU wait across worker threads,
    // BackgroundPoll accumulates 400ms (~10.7% slow share < 27.2% normal share -> excess 0),
    // while RenderHud accumulates 238ms (~6.4% slow share vs ~0.13% normal share -> ~49x enrichment!).
    for i in 0..10u64 {
        let start = t;
        let end = t + 155 * MS;
        c.add_frame(FrameWindow { frame_id: 100 + i, start_ns: start, end_ns: end });
        c.add_off_cpu(OffCpuSpan {
            start_ns: start,
            end_ns: end,
            pid: 77,
            tid: 201,
            frame: named(&["ntdll.dll+0x160E44"]),
        });
        let second_len = if i < 9 { 155 * MS } else { 148 * MS };
        c.add_off_cpu(OffCpuSpan {
            start_ns: start,
            end_ns: start + second_len,
            pid: 77,
            tid: 202,
            frame: named(&["ntdll.dll+0x160E44"]),
        });
        c.add_off_cpu(OffCpuSpan {
            start_ns: start,
            end_ns: start + 40 * MS,
            pid: 77,
            tid: 203,
            frame: named(&["nuklear_hud_sim.exe!BackgroundPoll"]),
        });
        let hud_ms = if i < 8 { 24.0 } else { 23.0 };
        c.add_sample(CpuSample {
            ts_ns: start + 10 * MS,
            pid: 77,
            tid: 100,
            weight_ms: hud_ms,
            frame: named(&["nuklear_hud_sim.exe!RenderHud (nuklear_hud.c:120)"]),
        });
        t = end;
    }

    let report = c.analyze();
    assert_eq!(report.hotspots.len(), 3);
    // 238 ms own-code with ~49x slow-frame enrichment MUST beat both 400 ms zero-excess own-code
    // and 3093 ms ntdll.dll worker wait!
    assert_eq!(report.hotspots[0].frame, "nuklear_hud_sim.exe!RenderHud (nuklear_hud.c:120)");
    assert_eq!(report.hotspots[0].on_ms, 238.0);
    assert!(report.hotspots[0].slow_share > report.hotspots[0].normal_share * 40.0);
    assert_eq!(report.hotspots[1].frame, "nuklear_hud_sim.exe!BackgroundPoll");
    assert_eq!(report.hotspots[1].off_ms, 400.0);
    assert_eq!(report.hotspots[2].frame, "ntdll.dll+0x160E44");
    assert_eq!(report.hotspots[2].off_ms, 3093.0);
}

#[test]
fn percentiles_are_of_all_frames_whatever_their_order() {
    let report_of = |lengths: &[u64]| {
        let mut c = FrameCorrelator::new(33.3);
        let mut t = 0;
        for (at, ms) in lengths.iter().enumerate() {
            c.add_frame(FrameWindow { frame_id: at as u64, start_ns: t, end_ns: t + ms * MS });
            t += ms * MS;
        }
        c.analyze().frames.unwrap()
    };
    let one = report_of(&[7]);
    assert_eq!((one.p50_ms, one.p95_ms, one.max_ms), (Some(7.0), Some(7.0), Some(7.0)));
    assert_eq!(report_of(&[9, 1]).p50_ms, Some(1.0));
    assert_eq!(report_of(&[9, 1, 5]).p50_ms, Some(5.0));
    let hundred: Vec<u64> = (1..=100).rev().collect();
    let all = report_of(&hundred);
    assert_eq!((all.p50_ms, all.p95_ms, all.max_ms), (Some(50.0), Some(95.0), Some(100.0)));

    let mut c = FrameCorrelator::new(33.3);
    c.add_frame(FrameWindow { frame_id: 1, start_ns: 0, end_ns: 16 * MS });
    assert_eq!(c.analyze().to_event_data(33.3)["frames"]["p50_ms"], 16.0);
}

#[test]
fn a_program_that_draws_no_frames_still_says_what_took_its_time() {
    assert!(FrameCorrelator::new(33.3).analyze().hotspots.is_empty(), "nothing was captured");

    let mut c = FrameCorrelator::new(33.3);
    for at in 0..30u64 {
        let frame = named(&["rt.exe!Trace"]);
        c.add_sample(CpuSample { ts_ns: at * MS, pid: 1, tid: 1, weight_ms: 1.0, frame });
    }
    let waits = |start: u64, end: u64, frame: &str| OffCpuSpan {
        start_ns: start * MS,
        end_ns: end * MS,
        pid: 1,
        tid: 2,
        frame: named(&[frame]),
    };
    c.add_off_cpu(waits(0, 50, "rt.exe!WaitForGpu"));
    c.add_off_cpu(waits(60, 70, "rt.exe!Trace"));
    c.add_off_cpu(waits(0, 110, "ntdll.dll+0x160E44"));
    for other in 0..12u64 {
        c.add_off_cpu(waits(0, 1, &format!("other{other}.dll!Wait")));
    }
    let report = c.analyze();
    assert_eq!(report.frames, None);
    assert_eq!((report.slow_frame_count, report.normal_frame_count), (0, 0));
    assert_eq!(report.hotspots.len(), 10);
    let (wait, trace) = (&report.hotspots[0], &report.hotspots[1]);
    assert_eq!((wait.frame.as_str(), wait.on_ms, wait.off_ms), ("rt.exe!WaitForGpu", 0.0, 50.0));
    assert_eq!((trace.frame.as_str(), trace.on_ms, trace.off_ms), ("rt.exe!Trace", 30.0, 10.0));
    // 50 of 30 + 50 + 10 + 110 + 12 ms, none of it in a slow frame.
    assert_eq!((wait.slow_share, wait.normal_share), (0.0, 0.236));
    assert!(report.hotspots.iter().all(|hotspot| !hotspot.frame.starts_with("ntdll")), "own code goes first");
    let data = report.to_event_data(33.3);
    assert!(data["frames"].is_null());
    assert_eq!(data["hotspots"].as_array().unwrap().len(), 10);
}
