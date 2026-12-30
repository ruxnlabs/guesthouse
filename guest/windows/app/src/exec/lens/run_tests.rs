use super::*;
use guesthouse_guest_exec::{LensResult, LensSignal};

/// Longer than any limit in these tests, and short enough for a test that fails.
const SLOW: Duration = Duration::from_secs(3);
/// What a busy PC may add to a limit.
const SLACK: Duration = Duration::from_millis(700);

fn soon() -> Instant {
    Instant::now() + Duration::from_millis(100)
}

fn exited(code: i64) -> ExecResultPayload {
    ExecResultPayload { exit_code: Some(code), ..Default::default() }
}

fn notes(result: &ExecResultPayload) -> Vec<String> {
    let events = result.lens.iter().flat_map(|lens| &lens.lens_events);
    let status = events.into_iter().find(|event| event["kind"] == "lens.status");
    let notes = status.and_then(|event| event["data"]["notes"].as_array().cloned()).unwrap_or_default();
    notes.iter().filter_map(|note| note.as_str().map(str::to_owned)).collect()
}

/// Waits for the command's end, and says this data.
fn answers(ears: &Ears) {
    ears.is_ready();
    while let Ok(word) = ears.words.recv() {
        if let Word::Over { exit_code, error, .. } = word {
            let mut data = Box::new(ExecResultPayload { exit_code, error, ..Default::default() });
            data.lens = Some(Box::new(LensResult { lens_events_dropped: Some(7), ..Default::default() }));
            return ears.say(data);
        }
    }
}

#[test]
fn the_data_of_a_capture_that_is_in_time_is_in_the_result() {
    let mut lens = LensRun::start(None, answers);
    while !lens.lets_start() {
        thread::yield_now();
    }
    lens.command_starts(None);
    lens.over(Some(3), None);
    let mut result = exited(3);
    lens.finish(&mut result, || None);
    assert_eq!((result.exit_code, result.lens.unwrap().lens_events_dropped), (Some(3), Some(7)));
}

#[test]
fn a_capture_that_is_slow_to_start_holds_the_command_up_only_for_a_moment() {
    let started = Instant::now();
    let lens = LensRun::start(None, |_| thread::sleep(SLOW));
    assert!(!lens.lets_start());
    while !lens.lets_start() {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(started.elapsed() < START_FOR + SLACK);
}

#[test]
fn a_result_is_never_later_than_the_command_s_limit_allows() {
    let mut lens = LensRun::start(Some(soon()), |ears| {
        ears.is_ready();
        thread::sleep(SLOW);
    });
    let started = Instant::now();
    lens.over(Some(0), None);
    let mut result = exited(0);
    lens.finish(&mut result, || None);
    assert!(started.elapsed() < SLACK);
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(notes(&result), [TOO_LATE]);
    let lens = result.lens.unwrap();
    assert_eq!(lens.lens_digest.unwrap().signal, LensSignal::Unknown);
    assert!(lens.clock_sync.is_none());
}

#[test]
fn a_cancel_that_comes_while_the_data_is_waited_for_shortens_the_wait() {
    let mut lens = LensRun::start(None, |_| thread::sleep(SLOW));
    lens.over(Some(0), None);
    let (started, wanted) = (Instant::now(), soon());
    let mut result = exited(0);
    lens.finish(&mut result, || Some(wanted));
    assert!(started.elapsed() < SLACK);
    assert_eq!(notes(&result), [TOO_LATE]);
}

#[test]
fn a_capture_that_broke_loses_nothing_but_its_data() {
    let mut lens = LensRun::start(None, |_| {});
    let started = Instant::now();
    lens.over(Some(0xC000_0005), None);
    let mut result = exited(0xC000_0005);
    lens.finish(&mut result, || None);
    assert!(started.elapsed() < SLACK);
    assert_eq!(notes(&result), [NOT_STARTED]);
    // The exit code says this much by itself.
    assert_eq!(result.lens.unwrap().lens_digest.unwrap().signal, LensSignal::Crash);
}

#[test]
fn the_nearest_limit_counts() {
    let now = Instant::now();
    let (near, far) = (now + Duration::from_secs(1), now + Duration::from_secs(60));
    let mut lens = LensRun::start(Some(far), |_| {});
    assert_eq!(lens.until(now), now + FINISH_FOR);
    lens.result_by(near);
    assert_eq!(lens.until(now), near);
}
