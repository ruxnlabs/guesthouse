use super::*;
use guesthouse_guest_exec::ClockSync;

#[test]
fn clock_conversion_and_qpc_interpolation_are_exact() {
    assert_eq!(filetime_ticks_to_unix_ns(FILETIME_UNIX_EPOCH_TICKS + 123_456), 12_345_600);
    let sync = ClockSync {
        guest_start_ns: 1_000_000_000,
        guest_end_ns: 2_000_000_000,
        qpc_freq: 10_000_000,
        qpc_start: 50_000_000,
        qpc_end: 60_000_000,
        counter_start: None,
        counter_end: None,
        counter_freq: None,
    };
    assert_eq!(qpc_to_unix_ns(55_000_000, &sync), 1_500_000_000);
    assert_eq!(qpc_to_unix_ns(49_000_000, &sync), 900_000_000);
}

#[test]
fn narrowest_bracket_wins_and_each_end_has_its_own_error_bound() {
    let mut widths = [9, 6, 8, 3, 10, 4, 20, 7].into_iter();
    let start = best_of_eight(|| {
        let w = widths.next().unwrap();
        Sample::between(100, 1_000 + w, Some((500 + w, 24_000_000)), 100 + w)
    });
    let clock = ClockBracket { start, freq: 10_000_000 };
    let end = Sample::between(200, 2_000, Some((743, 24_000_000)), 202);
    let (sync, errors) = clock.finish_at(end);
    assert_eq!((sync.qpc_start, sync.qpc_end, sync.guest_start_ns), (101, 201, 1003));
    assert_eq!(
        (sync.counter_start, sync.counter_end, sync.counter_freq),
        (Some(503), Some(743), Some(24_000_000))
    );
    assert_eq!(errors, Some([342, 242]));
    for counter in [None, Some((743, 17)), Some((2, 24_000_000))] {
        let (sync, errors) = clock.finish_at(Sample { counter, ..end });
        assert_eq!(
            (sync.counter_start, sync.counter_end, sync.counter_freq, errors),
            (None, None, None, None)
        );
    }
}

#[test]
fn inverted_samples_and_counter_jumps_are_rejected() {
    let bad = Sample::between(300, 12, Some((8, 24_000_000)), 299);
    let ok = Sample::between(100, 10, Some((5, 24_000_000)), 102);
    let mut samples = [bad, ok].into_iter();
    let start = best_of_eight(|| samples.next().unwrap_or(bad));
    assert_eq!(start.wall, 10);
    let clock = ClockBracket { start, freq: 10_000_000 };
    for delta in [0, 23_900_000, 24_100_000, 2_400_000_000] {
        let end = Sample::between(10_000_100, 11, Some((5 + delta, 24_000_000)), 10_000_102);
        assert!(clock.finish_at(end).0.counter_freq.is_none());
    }
    let end = Sample::between(10_000_100, 11, Some((24_000_006, 24_000_000)), 10_000_102);
    assert_eq!(clock.finish_at(end).1, Some([242, 242]));
    assert!(clock.finish_at(bad).1.is_none());
    assert_eq!(
        guesthouse_lens_capture::event_priority(&serde_json::json!({"kind":"clock.counter"})),
        guesthouse_lens_capture::EventPriority::Medium
    );
}

#[test]
fn the_creation_boundary_rounds_towards_the_later_tick() {
    assert_eq!(creation_qpc(300, 1499, 400, 10_000_000), Some(389));
    assert_eq!(creation_qpc(300, 1500, 400, 10_000_000), Some(388));
    assert_eq!(creation_qpc(300, 299, 400, 10_000_000), None);
}
