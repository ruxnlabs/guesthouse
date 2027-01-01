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
