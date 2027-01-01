use super::*;

#[test]
fn vectors_and_malformed_streams() {
    for (deltas, wire) in [
        (vec![], ""),
        (vec![0, 1, 127, 128, 16_384, 624_485], "AAF/gAGAgAHljiY="),
        (vec![16_667, 16_666, 16_667], "m4IBmoIBm4IB"),
        (vec![u64::MAX], "////////////AQ=="),
    ] {
        assert_eq!(pack_deltas(&deltas), wire);
        assert_eq!(unpack_deltas(wire), Some(deltas));
    }
    for bad in ["=", "====", "?", "AA= ", "AAA", "AB==", "AA==AA==", "gA==", "gAA=", "////////////Ag=="] {
        assert_eq!(unpack_deltas(bad), None, "{bad}");
    }
}

#[test]
fn windows_are_bounded_and_do_not_accumulate_rounding_errors() {
    let ticks: Vec<_> = (0..60_000).map(|i| i * 166_667 + if i > 3875 { 10_000_000 } else { 0 }).collect();
    let chunks = windows(10_000_000, [(4, ticks.as_slice())].into_iter());
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].first, 1);
    assert_eq!(chunks[2].first + chunks[2].count, 60_001);
    for chunk in &chunks {
        assert!(chunk.deltas.len() <= 3600);
        let offsets = chunk.offsets_ns().unwrap();
        for (i, &ns) in offsets.iter().enumerate() {
            assert!(ns.abs_diff((ticks[chunk.first as usize - 1 + i] - chunk.from_qpc) * 100) <= 500);
        }
    }
    assert!(chunks[1].offsets_ns().unwrap().windows(2).any(|p| p[1] - p[0] > 1_000_000_000));
    let mut bad = chunks[0].clone();
    bad.count = u64::MAX;
    assert_eq!(bad.offsets_ns(), None);
}

#[test]
fn contiguous_windows_share_the_boundary_and_leave_room_for_other_processes() {
    let ticks: Vec<_> = (0..2000).map(|i| i * 10_000).collect();
    let chunks = windows(1_000_000, [(42, ticks.as_slice()), (43, &[32, 99])].into_iter());
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].count, chunks[1].first);
    assert_eq!(chunks[1].first + chunks[1].count, 2001);
    assert_eq!((chunks[2].pid, chunks[2].from_qpc), (43, 32));
}

#[test]
fn reject_oversized_input_and_zero_based_windows() {
    assert!(unpack_deltas(&"AAAA".repeat(1025)).is_none());
    let window = FrameTimes { pid: 2, from_qpc: 1, first: 0, count: 2, unit_ns: 1, deltas: "AA==".into() };
    assert_eq!(window.offsets_ns(), None);
}

#[test]
fn wider_late_deltas_preserve_the_tail_and_the_slowest_intervals_lead_in() {
    for slow in [0, 7, 1500, 7500, 8650, 9220, 9325, 9326, 9900, 9999] {
        let mut ticks = vec![0u64];
        for i in 0..10_000 {
            let dt = if i == slow {
                5_000_000
            } else if i > 6800 {
                3_000_000
            } else {
                10_000
            };
            ticks.push(ticks[i] + dt);
        }
        for slots in [2, 3] {
            let chunks = Series { pid: 3, done: &ticks, slots }.windows(1_000_000);
            assert!(chunks.len() <= slots);
            if slots == 3 {
                assert_eq!(chunks[0].first, 1);
            }
            let tail = chunks.last().unwrap();
            assert_eq!(tail.first + tail.count, 10_002, "slow {slow} slots {slots}");
            assert!(chunks.iter().all(|w| w.count > 1 && w.deltas.len() <= 3600 && w.offsets_ns().is_some()));
            assert!(chunks.windows(2).all(|p| p[0].first + p[0].count - 1 <= p[1].first));
            assert!(
                chunks.iter().any(|w| {
                    let first = w.first as usize - 1;
                    first <= slow.saturating_sub(16) && first + w.count as usize > slow + 1
                }),
                "missing lead-in at {slow} with {slots} slots"
            );
        }
    }
}

#[test]
fn oversized_intervals_do_not_make_singletons_or_undecodable_offsets() {
    let ticks = [0, 1, u64::MAX / 1_000_000_000 + 1, u64::MAX, u64::MAX];
    let chunks = windows(1, [(4, ticks.as_slice())].into_iter());
    assert!(!chunks.is_empty());
    assert!(chunks.iter().all(|w| w.count > 1 && w.offsets_ns().is_some()));
}
