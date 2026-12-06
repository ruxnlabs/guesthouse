//! The guest's clock calibration: the GPU's rate and value in the ticks its timestamps count.

use super::*;

fn calibrate(session: &mut TestSession) -> (u64, u64) {
    let reply = send(session, &message(Command::QueryClockCalibration, HEADER_SIZE));
    assert_eq!(status_of(&reply), SUCCESS);
    (u64_at(&reply, 4).unwrap(), u64_at(&reply, 12).unwrap())
}

#[test]
fn a_card_that_counts_nanoseconds_is_given_as_one_gigahertz() {
    let mut session = session();
    let (hertz, ticks) = calibrate(&mut session);
    assert_eq!(hertz, 1_000_000_000);
    assert_eq!(ticks, 1000, "the stand-in's clock");
}

#[test]
fn a_card_with_its_own_counter_rate_is_given_at_that_rate() {
    let mut session = session();
    session.backend_mut().timestamp_hertz = Some(100_000_000);
    let (hertz, ticks) = calibrate(&mut session);
    assert_eq!(hertz, 100_000_000, "the rate the guest's GetTimestampFrequency gives applications");
    assert_eq!(ticks, 1000, "the counter as the backend reads it, not scaled");
}
