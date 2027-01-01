use super::*;

/// One tick is one nanosecond here.
const MS: u64 = 1_000_000;
const BVH: u64 = 1;
const MAP: u64 = 2;
const POLL: u64 = 3;
const NTDLL: u64 = 4;

fn name_of(addr: u64) -> FrameName {
    match addr {
        BVH => "game.exe!BuildBVH",
        MAP => "game.exe!ReadbackStaging",
        POLL => "game.exe!BackgroundPoll",
        NTDLL => "ntdll.dll+0x160E44",
        _ => "?",
    }
    .into()
}

/// Every stack here has one address at most.
fn innermost(addrs: &[u64]) -> u64 {
    addrs.first().copied().unwrap_or(UNKNOWN_ADDR)
}

fn leaves(tid: u32, why: Leaves) -> FoldEvent {
    FoldEvent::Switch { old: Some((tid, why)), new: None }
}

fn comes(tid: u32) -> FoldEvent {
    FoldEvent::Switch { old: None, new: Some(tid) }
}

fn stack(tid: u32, of: u64, addr: u64) -> FoldEvent {
    FoldEvent::Stack { tid, of, addrs: vec![addr] }
}

fn folded(events: impl IntoIterator<Item = (u64, FoldEvent)>) -> FrameFolder {
    let mut folder = FrameFolder::default();
    for (at, event) in events {
        folder.push(at, event, &mut innermost);
    }
    folder.finish(&mut innermost);
    folder
}

fn report(events: impl IntoIterator<Item = (u64, FoldEvent)>) -> FrameProfileReport {
    folded(events).report(name_of)
}

fn hotspot<'a>(report: &'a FrameProfileReport, frame: &str) -> &'a CorrelatedHotspot {
    report.hotspots.iter().find(|hotspot| hotspot.frame == frame).unwrap()
}

#[test]
fn a_thread_that_was_made_to_stop_ran_until_then_and_its_stack_says_where() {
    let report = report([
        (0, FoldEvent::Present),
        (10 * MS, comes(1)),
        (30 * MS, leaves(1, Leaves::Ready)),
        (35 * MS, comes(1)),
        (35 * MS + 9, stack(1, 35 * MS, BVH)),
        (45 * MS, leaves(1, Leaves::Ready)),
        (46 * MS, comes(1)),
        (46 * MS + 9, stack(1, 46 * MS, BVH)),
        (50 * MS, FoldEvent::Present),
    ]);
    assert_eq!(report.slow_frame_count, 1);
    let bvh = hotspot(&report, "game.exe!BuildBVH");
    assert_eq!((bvh.on_ms, bvh.off_ms, bvh.ready_ms), (30.0, 6.0, 6.0));
    // It was not seen to stop again, so nothing is made up for that.
    assert_eq!(report.hotspots.len(), 1);
}

#[test]
fn a_wait_is_named_by_the_stack_of_either_switch() {
    let events = |stack: (u64, FoldEvent)| {
        report([
            (0, FoldEvent::Present),
            (2 * MS, comes(1)),
            (5 * MS, leaves(1, Leaves::Waits)),
            stack,
            (49 * MS, comes(1)),
            (50 * MS, leaves(1, Leaves::Ends)),
            (55 * MS, FoldEvent::Present),
        ])
    };
    let of_the_switch_out = (5 * MS + 10, stack(1, 5 * MS, MAP));
    let of_the_switch_in = (49 * MS + 10, stack(1, 49 * MS, MAP));
    // Windows walks the program's own part of a stack only when the thread gets there again.
    let walked_late = (49 * MS + 10, stack(1, 5 * MS, MAP));
    for stack in [of_the_switch_out, of_the_switch_in, walked_late] {
        let report = events(stack);
        let map = hotspot(&report, "game.exe!ReadbackStaging");
        assert_eq!((map.on_ms, map.off_ms, map.ready_ms), (3.0, 44.0, 0.0));
        // What it ran last, after which it never came back.
        assert_eq!(hotspot(&report, UNKNOWN_FRAME).on_ms, 1.0);
    }
}

#[test]
fn a_stack_without_any_of_the_programs_own_part_does_not_count() {
    let report = report([
        (0, FoldEvent::Present),
        (5 * MS, leaves(1, Leaves::Waits)),
        (5 * MS, FoldEvent::Stack { tid: 1, of: 5 * MS, addrs: vec![] }),
        (45 * MS, comes(1)),
        (45 * MS, stack(1, 45 * MS, MAP)),
        (50 * MS, FoldEvent::Present),
    ]);
    assert_eq!(hotspot(&report, "game.exe!ReadbackStaging").off_ms, 40.0);
}

#[test]
fn a_wait_over_many_frames_is_split_among_them() {
    // 16, 50 and 16 ms.
    let report = report([
        (0, FoldEvent::Present),
        (10 * MS, leaves(1, Leaves::Waits)),
        (10 * MS, stack(1, 10 * MS, MAP)),
        (16 * MS, FoldEvent::Present),
        (66 * MS, FoldEvent::Present),
        (76 * MS, comes(1)),
        (82 * MS, FoldEvent::Present),
    ]);
    let map = hotspot(&report, "game.exe!ReadbackStaging");
    assert_eq!((report.slow_frame_count, report.normal_frame_count), (1, 2));
    assert_eq!(map.off_ms, 50.0);
    // The other 16 ms of it are all there is in the normal frames.
    assert!(map.normal_share > 0.7);
}

#[test]
fn what_is_outside_of_all_frames_counts_for_none() {
    let report = report([
        (0, leaves(1, Leaves::Waits)),
        (100 * MS, comes(1)),
        (100 * MS, FoldEvent::Present),
        (110 * MS, FoldEvent::Present),
        (120 * MS, leaves(1, Leaves::Waits)),
        (900 * MS, comes(1)),
    ]);
    assert_eq!(report.frames.unwrap().count, 1);
    assert!(report.hotspots.is_empty());
}

#[test]
fn percentiles_are_of_all_frames_whatever_their_order() {
    let report_of = |lengths: &[u64]| {
        let mut at = 0;
        let ends = lengths.iter().map(|ms| {
            at += ms * MS;
            (at, FoldEvent::Present)
        });
        report(std::iter::once((0, FoldEvent::Present)).chain(ends))
    };
    let frames_of = |lengths: &[u64]| report_of(lengths).frames.unwrap();
    let one = frames_of(&[7]);
    assert_eq!((one.p50_ms, one.p95_ms, one.max_ms), (Some(7.0), Some(7.0), Some(7.0)));
    assert_eq!(frames_of(&[9, 1]).p50_ms, Some(1.0));
    assert_eq!(frames_of(&[9, 1, 5]).p50_ms, Some(5.0));
    let hundred: Vec<u64> = (1..=100).rev().collect();
    let all = frames_of(&hundred);
    assert_eq!((all.p50_ms, all.p95_ms, all.max_ms), (Some(50.0), Some(95.0), Some(100.0)));
    assert_eq!(report_of(&[16]).to_event_data(33.3)["frames"]["p50_ms"], 16.0);
}

#[test]
fn a_program_that_draws_no_frames_still_says_what_took_its_time() {
    assert!(report([]).hotspots.is_empty(), "nothing was captured");

    let runs = |tid, from: u64, to: u64, addr| {
        let to = to * MS;
        [(from * MS, comes(tid)), (to, leaves(tid, Leaves::Ready)), (to, stack(tid, to, addr))]
    };
    let waits = |tid, from: u64, to: u64, addr| {
        let from = from * MS;
        [(from, leaves(tid, Leaves::Waits)), (from, stack(tid, from, addr)), (to * MS, comes(tid))]
    };
    // A single present makes no frame yet.
    for presents in [vec![], vec![(40 * MS, FoldEvent::Present)]] {
        let mut events = presents;
        events.extend(runs(1, 0, 30, BVH));
        events.extend(waits(2, 0, 50, MAP));
        events.extend(waits(3, 0, 110, NTDLL));
        events.push((110 * MS, leaves(1, Leaves::Ends)));
        let report = report(events);
        assert_eq!((report.frames, report.slow_frame_count, report.normal_frame_count), (None, 0, 0));
        // What ran comes before what only waited, however long that was.
        let (trace, wait) = (&report.hotspots[0], &report.hotspots[1]);
        assert_eq!((&*wait.frame, wait.on_ms, wait.off_ms), ("game.exe!ReadbackStaging", 0.0, 50.0));
        assert_eq!((&*trace.frame, trace.on_ms, trace.off_ms), ("game.exe!BuildBVH", 30.0, 0.0));
        // 50 of 30 + 50 + 110 ms.
        assert_eq!((wait.slow_share, wait.normal_share), (0.0, 0.263));
        assert!(report.to_event_data(33.3)["frames"].is_null());
    }
}

#[test]
fn the_slow_frame_at_the_end_of_a_long_run_still_names_its_cause() {
    // 32 threads that go on and off every 2 ms for 50 s, which is 1.6 million events, and a slow frame
    // after that.
    let mut folder = FrameFolder::default();
    let mut most_held = 0;
    let mut at = 0;
    while at < 50_000 * MS {
        if at % (16 * MS) == 0 {
            folder.push(at, FoldEvent::Present, &mut innermost);
        }
        for tid in 1..=32 {
            let at = at + u64::from(tid) * 1_000;
            folder.push(at, comes(tid), &mut innermost);
            let out = at + MS;
            folder.push(out, leaves(tid, Leaves::Waits), &mut innermost);
            folder.push(out, stack(tid, out, NTDLL), &mut innermost);
        }
        most_held = most_held.max(folder.held.len());
        at += 2 * MS;
    }
    folder.push(at, FoldEvent::Present, &mut innermost);
    folder.push(at + MS, comes(1), &mut innermost);
    folder.push(at + 41 * MS, leaves(1, Leaves::Ready), &mut innermost);
    folder.push(at + 42 * MS, comes(1), &mut innermost);
    folder.push(at + 42 * MS, stack(1, at + 42 * MS, BVH), &mut innermost);
    folder.push(at + 45 * MS, FoldEvent::Present, &mut innermost);
    folder.finish(&mut innermost);
    let report = folder.report(name_of);
    assert_eq!(report.frames.unwrap().spikes, 1);
    assert_eq!(report.hotspots[0].frame, "game.exe!BuildBVH");
    assert_eq!(report.hotspots[0].on_ms, 40.0);
    assert_eq!(folder.dropped(), 0);
    assert!(most_held < 200_000, "{most_held}");
}

#[test]
fn a_processors_events_may_come_a_second_late() {
    // Thread 1 goes from one processor to another, whose events come in one piece each second.
    let one = |second: u64| {
        let start = second * 1_000 * MS;
        (0..20u64).flat_map(move |at| {
            let at = start + at * 50 * MS;
            [(at, FoldEvent::Present), (at + 10 * MS, leaves(1, Leaves::Waits)), (at + 40 * MS, comes(1))]
        })
    };
    let other = |second: u64| {
        let start = second * 1_000 * MS;
        (0..20u64).map(move |at| {
            let out = start + at * 50 * MS + 10 * MS;
            (out + 30 * MS + 10, stack(1, out + 30 * MS, MAP))
        })
    };
    let in_order: Vec<_> = (0..4).flat_map(|second| one(second).chain(other(second))).collect();
    let late = (0..5u64).flat_map(|second| {
        let before = second.checked_sub(1).into_iter().flat_map(other);
        before.chain((second < 4).then(|| one(second)).into_iter().flatten())
    });
    let (late, in_order) = (folded(late), folded(in_order));
    assert_eq!(late.dropped(), 0);
    let (late, in_order) = (late.report(name_of), in_order.report(name_of));
    assert_eq!(late.hotspots, in_order.hotspots);
    assert_eq!(hotspot(&late, "game.exe!ReadbackStaging").off_ms, 30.0 * 79.0);
}

#[test]
fn an_event_that_comes_far_too_late_is_said_to_be_missing() {
    let folder = folded([
        (0, FoldEvent::Present),
        (5_000 * MS, FoldEvent::Present),
        (10_000 * MS, FoldEvent::Present),
        (MS, comes(1)),
    ]);
    assert_eq!(folder.dropped(), 1);
}

#[test]
fn a_flood_of_events_is_counted_early_and_not_dropped() {
    let mut folder = FrameFolder::default();
    folder.push(0, FoldEvent::Present, &mut innermost);
    for at in 0..MAX_HELD as u64 {
        folder.push(1 + at * 1_000, comes(1), &mut innermost);
        folder.push(501 + at * 1_000, leaves(1, Leaves::Ready), &mut innermost);
        assert!(folder.held.len() < MAX_HELD);
    }
    folder.push(1_000 * MAX_HELD as u64, FoldEvent::Present, &mut innermost);
    folder.finish(&mut innermost);
    assert_eq!(folder.dropped(), 0);
    let spent = folder.report(name_of).hotspots[0].clone();
    assert_eq!((spent.on_ms, spent.ready_ms), (262.1, 262.1));
}

#[test]
fn samples_say_what_ran_if_there_are_any() {
    let mut folder = FrameFolder::new(1_000_000_000, 33.3, false);
    let sample = |addr: u64, is_whole| FoldEvent::Sample { tid: 1, addrs: vec![addr], is_whole };
    let events = [
        (0, FoldEvent::Present),
        (MS, comes(1)),
        (10 * MS, sample(BVH, true)),
        // The second one's stack comes by itself, and the third one's not at all.
        (11 * MS, sample(NTDLL, false)),
        (11 * MS + 5, stack(1, 11 * MS, BVH)),
        (12 * MS, sample(NTDLL, false)),
        (40 * MS, leaves(1, Leaves::Waits)),
        (40 * MS, stack(1, 40 * MS, MAP)),
        (45 * MS, comes(1)),
        (50 * MS, FoldEvent::Present),
    ];
    for (at, event) in events {
        folder.push(at, event, &mut innermost);
    }
    folder.finish(&mut innermost);
    let report = folder.report(name_of);
    assert_eq!(hotspot(&report, "game.exe!BuildBVH").on_ms, 2.0);
    assert_eq!(hotspot(&report, "ntdll.dll+0x160E44").on_ms, 1.0);
    let map = hotspot(&report, "game.exe!ReadbackStaging");
    assert_eq!((map.on_ms, map.off_ms), (0.0, 5.0));
}

#[test]
fn own_code_that_is_mostly_in_slow_frames_comes_before_waits_that_are_always_there() {
    let mut events = Vec::new();
    let mut at = 0;
    let waits = |tid, from: u64, to: u64, addr| {
        [(from, leaves(tid, Leaves::Waits)), (from, stack(tid, from, addr)), (to, comes(tid))]
    };
    for frame in 0..110 {
        let is_slow = frame >= 100;
        let end = at + if is_slow { 155 * MS } else { 16 * MS };
        events.push((at, FoldEvent::Present));
        for tid in [1, 2] {
            events.extend(waits(tid, at, end - 1, NTDLL));
        }
        events.extend(waits(3, at, at + if is_slow { 40 * MS } else { 12 * MS }, POLL));
        if is_slow {
            events.push((at, comes(4)));
            events.push((at + 24 * MS, leaves(4, Leaves::Ready)));
            events.push((at + 24 * MS, stack(4, at + 24 * MS, BVH)));
        }
        at = end;
    }
    events.push((at, FoldEvent::Present));
    let report = report(events);
    let order: Vec<&str> = report.hotspots.iter().map(|hotspot| &*hotspot.frame).collect();
    assert_eq!(order[..2], ["game.exe!BuildBVH", "game.exe!BackgroundPoll"]);
    assert_eq!(report.hotspots[0].on_ms, 240.0);
    let ntdll = hotspot(&report, "ntdll.dll+0x160E44");
    assert!(ntdll.off_ms > report.hotspots[1].off_ms * 5.0);
}

#[test]
fn names_are_asked_for_what_matters_most_in_slow_frames_first() {
    let folder = folded([
        (0, FoldEvent::Present),
        (0, leaves(1, Leaves::Waits)),
        (0, stack(1, 0, NTDLL)),
        (15 * MS, comes(1)),
        (16 * MS, FoldEvent::Present),
        (17 * MS, leaves(1, Leaves::Waits)),
        (17 * MS, stack(1, 17 * MS, MAP)),
        (20 * MS, comes(1)),
        (21 * MS, leaves(1, Leaves::Waits)),
        (21 * MS, stack(1, 21 * MS, POLL)),
        (60 * MS, comes(1)),
        (66 * MS, FoldEvent::Present),
    ]);
    assert_eq!(folder.addrs(9), vec![POLL, MAP, NTDLL]);
    assert_eq!(folder.addrs(1), vec![POLL]);
}

#[test]
fn a_stop_that_was_missed_makes_up_no_running_time() {
    // Thread 9 goes at 102 ms, and nobody hears of it. Each slow frame has 80 ms of work.
    let mut events = vec![(0, comes(9))];
    for frame in 0..600u64 {
        let at = frame * 100 * MS;
        events.push((at, FoldEvent::Present));
        if frame % 60 == 0 {
            events.push((at + 5 * MS, comes(1)));
            events.push((at + 85 * MS, leaves(1, Leaves::Ready)));
            events.push((at + 86 * MS, comes(1)));
            events.push((at + 86 * MS, stack(1, at + 86 * MS, BVH)));
            events.push((at + 87 * MS, leaves(1, Leaves::Waits)));
        }
    }
    let bvh = report(events);
    assert_eq!(hotspot(&bvh, "game.exe!BuildBVH").on_ms, 800.0);
    assert!(hotspot(&bvh, UNKNOWN_FRAME).on_ms < 20.0);
}

#[test]
fn a_thread_that_stops_again_before_it_gets_back_to_its_program_keeps_both_stacks() {
    let report = report([
        (0, FoldEvent::Present),
        (5 * MS, comes(1)),
        (25 * MS, leaves(1, Leaves::Waits)),
        // It wakes up in the kernel and waits on there.
        (45 * MS, comes(1)),
        (45 * MS + 100, leaves(1, Leaves::Ready)),
        (46 * MS, comes(1)),
        (46 * MS + 50, stack(1, 45 * MS, MAP)),
        (46 * MS + 60, stack(1, 46 * MS, MAP)),
        (50 * MS, FoldEvent::Present),
    ]);
    let map = hotspot(&report, "game.exe!ReadbackStaging");
    assert_eq!((report.hotspots.len(), map.on_ms, map.off_ms), (1, 20.0, 21.0));
}

#[test]
fn a_thread_that_changes_its_processor_runs_on_whatever_comes_first() {
    let out = (20 * MS, leaves(1, Leaves::Ready));
    let back = (20 * MS, comes(1));
    for [first, second] in [[out.clone(), back.clone()], [back, out]] {
        let report = report([
            (0, FoldEvent::Present),
            (MS, comes(1)),
            first,
            second,
            (20 * MS + 9, stack(1, 20 * MS, BVH)),
            (45 * MS, leaves(1, Leaves::Ready)),
            (46 * MS, comes(1)),
            (46 * MS + 9, stack(1, 46 * MS, BVH)),
            (50 * MS, FoldEvent::Present),
        ]);
        assert_eq!(hotspot(&report, "game.exe!BuildBVH").on_ms, 44.0);
    }
}

#[test]
fn a_number_that_another_thread_has_now_starts_anew() {
    let report = report([
        (0, FoldEvent::Present),
        (MS, comes(1)),
        (2 * MS, leaves(1, Leaves::Ready)),
        // Its end was missed.
        (900 * MS, leaves(1, Leaves::Gone)),
        (900 * MS, comes(1)),
        (910 * MS, leaves(1, Leaves::Waits)),
        (920 * MS, comes(1)),
        (920 * MS, stack(1, 920 * MS, MAP)),
        (950 * MS, leaves(1, Leaves::Gone)),
        (1_000 * MS, FoldEvent::Present),
    ]);
    let map = hotspot(&report, "game.exe!ReadbackStaging");
    assert_eq!((map.on_ms, map.off_ms), (10.0, 10.0));
    let unknown = hotspot(&report, UNKNOWN_FRAME);
    assert_eq!((unknown.on_ms, unknown.off_ms), (1.0, 0.0));
}

#[test]
fn a_switch_does_not_take_a_samples_stack() {
    let mut folder = FrameFolder::new(1_000_000_000, 33.3, false);
    let sample = FoldEvent::Sample { tid: 1, addrs: vec![NTDLL], is_whole: false };
    let events = [
        (0, FoldEvent::Present),
        (5 * MS, leaves(1, Leaves::Waits)),
        (10 * MS, comes(1)),
        (11 * MS, sample),
        (11 * MS + 1, stack(1, 10 * MS, MAP)),
        (11 * MS + 2, stack(1, 11 * MS, BVH)),
        (50 * MS, FoldEvent::Present),
    ];
    for (at, event) in events {
        folder.push(at, event, &mut innermost);
    }
    folder.finish(&mut innermost);
    let report = folder.report(name_of);
    assert_eq!(hotspot(&report, "game.exe!BuildBVH").on_ms, 1.0);
    assert_eq!(hotspot(&report, "game.exe!ReadbackStaging").off_ms, 5.0);
    assert_eq!(report.hotspots.len(), 2);
}

#[test]
fn a_busy_second_does_not_cost_the_frames_that_come_at_its_end() {
    // The graphics' events come once a second, and there were 300,000 others until then.
    let mut folder = FrameFolder::default();
    for at in 0..300_000u64 {
        let event = if at % 2 == 0 { comes(1) } else { leaves(1, Leaves::Waits) };
        folder.push(MS + at * 3_000, event, &mut innermost);
    }
    for frame in 0..60 {
        folder.push(frame * 16 * MS, FoldEvent::Present, &mut innermost);
    }
    folder.finish(&mut innermost);
    let frames = folder.report(name_of).frames.unwrap();
    assert_eq!((folder.dropped(), frames.count, frames.spikes, frames.max_ms), (0, 59, 0, Some(16.0)));
}

#[test]
fn interleaved_processes_keep_their_own_presents_and_thread_time() {
    let mut folder = FrameFolder::default();
    let mut push = |pid, at, event| folder.push_for(pid, at * MS, event, &mut innermost);
    for at in [0u64, 10, 20] {
        push(7, at, FoldEvent::Present);
    }
    for at in [5, 70] {
        push(9, at, FoldEvent::Present);
    }
    // Thread 1 runs twice in the first frame and on into the second.
    push(7, 0, comes(1));
    push(7, 4, leaves(1, Leaves::Waits));
    push(7, 7, comes(1));
    push(7, 16, leaves(1, Leaves::Ends));
    // Another thread is busier in the second. Its time does not add to thread 1's.
    push(7, 10, comes(2));
    push(7, 19, leaves(2, Leaves::Ready));
    push(9, 0, comes(3));
    push(9, 55, leaves(3, Leaves::Ready));
    folder.finish(&mut innermost);
    let r = folder.report(name_of);
    assert_eq!(r.frames.unwrap().count, 3);
    assert_eq!(r.frames.unwrap().spikes, 1);
    assert_eq!(r.busiest_thread_ms, Some(9.0)); // median of 7, 9 and 50
    assert_eq!(r.to_event_data(33.3)["busiest_thread_ms"], 9.0);
    assert_eq!(r.times.len(), 2);
    assert_eq!(r.times[0].pid, 7);
    assert_eq!(r.times[0].offsets_ns(), Some(vec![0, 10 * MS, 20 * MS]));
    assert_eq!(r.times[1].pid, 9);
    assert_eq!(r.times[1].offsets_ns(), Some(vec![0, 65 * MS]));
}

#[test]
fn no_switches_or_too_few_measured_frames_give_no_cpu_estimate() {
    let r = report([(0, FoldEvent::Present), (8 * MS, FoldEvent::Present)]);
    assert!(!r.to_event_data(33.3).as_object().unwrap().contains_key("busiest_thread_ms"));
    let r = report([
        (0, FoldEvent::Present),
        (MS, comes(7)),
        (2 * MS, leaves(7, Leaves::Ends)),
        (8 * MS, FoldEvent::Present),
        (16 * MS, FoldEvent::Present),
        (24 * MS, FoldEvent::Present),
    ]);
    assert_eq!(r.busiest_thread_ms, None);
}

#[test]
fn the_last_switch_in_covers_completed_frames_through_the_last_present() {
    let r = report([
        (0, FoldEvent::Present),
        (MS, comes(7)),
        (8 * MS, FoldEvent::Present),
        (16 * MS + 123_456, FoldEvent::Present),
        (25 * MS, FoldEvent::Present),
    ]);
    assert_eq!(r.busiest_thread_ms, Some(8.12));
    let r = report([
        (0, FoldEvent::Present),
        (MS, comes(7)),
        (3 * MS, leaves(7, Leaves::Ready)),
        (8 * MS, FoldEvent::Present),
        (16 * MS, FoldEvent::Present),
        (17 * MS, comes(7)),
        (24 * MS, FoldEvent::Present),
    ]);
    assert_eq!(r.busiest_thread_ms, Some(2.0));
}

#[test]
fn a_truncated_profile_reports_how_many_presents_were_omitted() {
    let mut folder = FrameFolder::default();
    folder.frames.count = MAX_FRAMES - 2;
    for i in 0..7 {
        folder.push(MS * i, FoldEvent::Present, &mut innermost);
    }
    folder.finish(&mut innermost);
    assert_eq!(folder.report(name_of).last_present_qpc, Some(6 * MS));
    let data = folder.report(name_of).to_event_data(33.3);
    assert_eq!(data["presents_dropped"], 5);
    assert_eq!(data["frames"]["count"], 1);
    let complete = report([(MS, FoldEvent::Present), (3 * MS, FoldEvent::Present)]);
    assert!(complete.to_event_data(33.3).get("presents_dropped").is_none());
}

#[test]
fn the_busiest_presenter_can_stop_while_the_launcher_keeps_drawing() {
    let mut folder = FrameFolder::default();
    for (pid, at) in [(7, 1), (7, 2), (7, 3), (8, 4), (8, 6)] {
        folder.push_for(pid, at * MS, FoldEvent::Present, &mut innermost);
    }
    folder.finish(&mut innermost);
    assert_eq!(folder.report(name_of).last_present_qpc, Some(3 * MS));
}

#[test]
fn the_main_presenter_can_arrive_after_all_the_timelines_filled() {
    let mut folder = FrameFolder::default();
    for pid in 1..=MAX_PRESENTERS as u32 {
        folder.push_for(pid, MS, FoldEvent::Present, &mut innermost);
    }
    for i in [3, 2, 4] {
        folder.push_for(999, MS * i, FoldEvent::Present, &mut innermost);
    }
    folder.finish(&mut innermost);
    assert_eq!(folder.report(name_of).last_present_qpc, Some(4 * MS));
    assert_eq!(report([(MS, FoldEvent::Present)]).last_present_qpc, Some(MS));
}
