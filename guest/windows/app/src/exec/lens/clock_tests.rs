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
    let end = Sample::between(200, 2_000, Some((720, 24_000_000)), 202);
    let (sync, errors) = clock.finish_at(end);
    assert_eq!((sync.qpc_start, sync.qpc_end, sync.guest_start_ns), (101, 201, 1003));
    assert_eq!(
        (sync.counter_start, sync.counter_end, sync.counter_freq),
        (Some(503), Some(720), Some(24_000_000))
    );
    assert_eq!(errors, Some([300, 200]));
    for counter in [None, Some((720, 17)), Some((2, 24_000_000))] {
        let (sync, errors) = clock.finish_at(Sample { counter, ..end });
        assert_eq!(
            (sync.counter_start, sync.counter_end, sync.counter_freq, errors),
            (None, None, None, None)
        );
    }
}
