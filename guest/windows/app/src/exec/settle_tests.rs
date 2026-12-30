//! The end of copies whose workers are pretend ones, over a real connection.

use super::*;
use crate::exec::test_host::{Host, PATIENCE};
use guesthouse_guest_exec::{ClientEvent, CpPutOpen, ExecError, OpenKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const KILLED: &str = "the copy's worker ended without a word";

/// What became of a pretend copy, in order.
type Seen = Arc<Mutex<Vec<&'static str>>>;

/// The folder that the pretend agent has.
const FOLDER: u64 = 0x1A4;

/// Workers that go once `can_end` says so, and `clears` is what the second one says.
#[derive(Clone)]
struct Pretend {
    seen: Seen,
    can_end: Arc<AtomicBool>,
    /// The second worker takes this back.
    gets_stuck: bool,
    clears: Option<CpResultPayload>,
}

impl Pretend {
    fn new(clears: Option<CpResultPayload>) -> Self {
        let can_end = Arc::new(AtomicBool::new(true));
        Self { seen: Seen::default(), can_end, gets_stuck: false, clears }
    }

    fn see(&self, what: &'static str) {
        let mut seen = self.seen.lock().unwrap();
        if seen.last() != Some(&what) {
            seen.push(what);
        }
    }

    fn seen(&self) -> Vec<&'static str> {
        self.seen.lock().unwrap().clone()
    }
}

impl Processes for Pretend {
    type Folder = u64;

    fn end(&mut self) -> bool {
        let is_gone = self.can_end.load(Ordering::SeqCst);
        self.see(if is_gone { "gone" } else { "stuck" });
        thread::sleep(Duration::from_millis(1));
        is_gone
    }

    fn clear(&mut self, folder: &u64) -> Option<CpResultPayload> {
        assert_eq!(*folder, FOLDER);
        self.see("clear");
        if std::mem::take(&mut self.gets_stuck) {
            self.can_end.store(false, Ordering::SeqCst);
        }
        self.clears.clone()
    }
}

fn failure(error: ExecError, why: &str) -> CpResultPayload {
    CpResultPayload { error: Some(error), message: Some(why.to_owned()), ..Default::default() }
}

fn removed() -> Option<CpResultPayload> {
    Some(CpResultPayload { files: 1, ..Default::default() })
}

/// A host with one copy that ends so, and which is cancelled only if somebody waits for that.
fn host(pretend: &Pretend, result: CpResultPayload, folder: Option<u64>) -> Host {
    let pretend = pretend.clone();
    let mut host = Host::for_all(1, move |ticket, _| {
        settle(ticket, pretend.clone(), Talked { result: result.clone(), folder });
    });
    host.open(&OpenKind::CpPut(CpPutOpen {
        path: "any".to_owned(),
        size_hint: None,
        mode: None,
        recursive: false,
    }));
    host
}

fn result(host: &mut Host) -> CpResultPayload {
    match host.next_event() {
        ClientEvent::Result { result: ResultPayload::Cp(result), .. } => result,
        event => panic!("this is no copy's RESULT: {event:?}"),
    }
}

#[test]
fn a_worker_that_was_killed_is_cleaned_up_after_before_the_result() {
    let pretend = Pretend::new(removed());
    let killed = failure(ExecError::ConnectionLost, KILLED);
    let mut host = host(&pretend, killed.clone(), Some(FOLDER));
    assert_eq!(result(&mut host), killed);
    // The second worker only starts once the first is gone, and is gone before the RESULT itself.
    assert_eq!(pretend.seen(), ["gone", "clear", "gone"]);
}

#[test]
fn a_file_that_may_be_left_behind_is_told() {
    let refused = failure(ExecError::StartFailed, "the unfinished file can't be removed: it is open");
    // The second worker couldn't remove it, or there was none, or it said nothing in time.
    for clears in [Some(refused), None] {
        for (error, why) in [(ExecError::ConnectionLost, KILLED), (ExecError::Cancelled, "cancelled")] {
            let mut host = host(&Pretend::new(clears.clone()), failure(error, why), Some(FOLDER));
            assert_eq!(result(&mut host), failure(error, &format!("{why}, and {LEFT_BEHIND}")));
        }
    }
}

#[test]
fn a_copy_that_never_made_a_file_has_no_such_note_and_no_second_worker() {
    for (error, why) in [(ExecError::StartFailed, "it is no folder"), (ExecError::Cancelled, "cancelled")] {
        let pretend = Pretend::new(None);
        let failed = failure(error, why);
        assert_eq!(result(&mut host(&pretend, failed.clone(), None)), failed);
        assert_eq!(pretend.seen(), ["gone"]);
    }
}

/// What the agent has of a folder after the worker gave its word on it, and was told so or not.
fn held(word: &[u8], is_told: bool) -> Option<u64> {
    let hold = Hold::new();
    let taken = hold.take(word, Ok);
    assert_eq!(hold.is_news(), taken.is_ok());
    assert!(!hold.is_news(), "the worker is told twice");
    if !is_told {
        let hold = Hold::new();
        let _ = hold.take(word, Ok);
        return hold.into_folder();
    }
    hold.into_folder()
}

#[test]
fn the_worker_is_only_told_of_a_folder_that_is_here_and_the_second_one_gets_it() {
    use crate::exec::frames::folder_payload;
    let killed = failure(ExecError::ConnectionLost, KILLED);
    // One that says nothing isn't told anything either, and so makes no file.
    let hold = Hold::<u64>::new();
    assert!(!hold.is_news());
    let pretend = Pretend::new(removed());
    assert_eq!(result(&mut host(&pretend, killed.clone(), hold.into_folder())), killed);
    assert_eq!(pretend.seen(), ["gone"]);
    for is_told in [false, true] {
        let folder = held(&folder_payload(FOLDER), is_told);
        assert_eq!(folder, Some(FOLDER));
        let pretend = Pretend::new(removed());
        assert_eq!(result(&mut host(&pretend, killed.clone(), folder)), killed);
        assert_eq!(pretend.seen(), ["gone", "clear", "gone"]);
        let result = result(&mut host(&Pretend::new(None), killed.clone(), folder));
        assert_eq!(result, failure(ExecError::ConnectionLost, &format!("{KILLED}, and {LEFT_BEHIND}")));
    }
}

#[test]
fn a_word_on_a_folder_that_isnt_one_leaves_nothing_here_and_tells_nobody() {
    use crate::exec::frames::folder_payload;
    for word in [&[][..], &[1, 2, 3], &folder_payload(u64::MAX - 1), &folder_payload(0)] {
        assert_eq!(held(word, true), None);
    }
    let hold = Hold::<u64>::new();
    assert_eq!(
        hold.take(&folder_payload(FOLDER), |_| Err("it is no folder's".to_owned())).unwrap_err(),
        "it is no folder's"
    );
    assert!(!hold.is_news());
    // There is one folder, whatever else is said.
    hold.take(&folder_payload(FOLDER), Ok).unwrap();
    assert!(hold.is_news());
    assert!(hold.take(&folder_payload(8), |_| panic!("it has a folder")).is_err());
    assert_eq!((hold.is_news(), hold.into_folder()), (false, Some(FOLDER)));
}

#[test]
fn only_a_copy_into_the_guest_that_failed_is_cleaned_up_after() {
    let copied = CpResultPayload { files: 1, bytes: 3, ..Default::default() };
    let killed = failure(ExecError::ConnectionLost, KILLED);
    for (said, folder) in [(copied.clone(), Some(FOLDER)), (copied, None), (killed, None)] {
        let pretend = Pretend::new(None);
        assert_eq!(result(&mut host(&pretend, said.clone(), folder)), said);
        assert_eq!(pretend.seen(), ["gone"]);
    }
}

/// The host hears nothing but the connection's end, and the stream has its place until the worker is gone.
fn assert_abandoned(pretend: &Pretend, mut host: Host, seen: &[&str], seen_after: &[&str]) {
    assert_eq!(host.next_event_or_end(), None);
    assert_eq!(pretend.seen(), seen);
    pretend.can_end.store(true, Ordering::SeqCst);
    let until = Instant::now() + PATIENCE;
    while pretend.seen() != seen_after {
        assert!(Instant::now() < until, "{:?}", pretend.seen());
        thread::sleep(Duration::from_millis(5));
    }
    let _ = host.agent_end();
}

#[test]
fn a_worker_that_cant_be_ended_ends_the_connection_and_gets_no_result() {
    let copied = CpResultPayload { files: 1, bytes: 3, ..Default::default() };
    let killed = failure(ExecError::ConnectionLost, KILLED);
    for (said, after) in [(copied, &["stuck", "gone"][..]), (killed, &["stuck", "gone", "clear", "gone"])] {
        let pretend = Pretend::new(removed());
        pretend.can_end.store(false, Ordering::SeqCst);
        let host = host(&pretend, said, Some(FOLDER));
        assert_abandoned(&pretend, host, &["stuck"], after);
    }
}

#[test]
fn a_cleanup_that_cant_be_ended_does_the_same() {
    let pretend = Pretend { gets_stuck: true, ..Pretend::new(removed()) };
    let host = host(&pretend, failure(ExecError::ConnectionLost, KILLED), Some(FOLDER));
    let seen = ["gone", "clear", "stuck"];
    assert_abandoned(&pretend, host, &seen, &["gone", "clear", "stuck", "gone", "clear", "gone"]);
}

#[test]
fn a_new_session_isnt_answered_over_a_worker_that_cant_be_ended() {
    let pretend = Pretend::new(removed());
    pretend.can_end.store(false, Ordering::SeqCst);
    let mut host = host(&pretend, failure(ExecError::ConnectionLost, KILLED), Some(FOLDER));
    // The agent may have closed already, which is as good an answer.
    let hello = guesthouse_guest_exec::frame::encode_hello(&guesthouse_guest_exec::Hello::new(99, 1));
    let _ = std::io::Write::write_all(&mut host.stream, &hello);
    assert_eq!(host.next_event_or_end(), None);
    // It is never gone, and the agent says so.
    assert!(host.agent_end().is_err());
    pretend.can_end.store(true, Ordering::SeqCst);
}

#[test]
fn a_hanging_folder_check_times_out_and_does_not_block_the_stream() {
    use crate::exec::frames::folder_payload;
    use std::io::ErrorKind;
    use std::sync::mpsc;

    let checks = Arc::new(BoundedCheck::new(2));
    let cancelled = Arc::new(AtomicBool::new(false));
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel();
    let checks_in_thread = Arc::clone(&checks);
    let cancelled_in_thread = Arc::clone(&cancelled);

    let caller = thread::spawn(move || {
        let hold = Hold::<u64>::new();
        let taken = hold.take(&folder_payload(FOLDER), |number| {
            checks_in_thread
                .run(
                    number,
                    Duration::from_millis(50),
                    move |_| {
                        let _ = release_rx.recv();
                        Ok(())
                    },
                    |_| cancelled_in_thread.store(true, Ordering::SeqCst),
                )
                .map(|(folder, ())| folder)
                .map_err(|error| {
                    assert_eq!(error.kind(), ErrorKind::TimedOut);
                    error.to_string()
                })
        });
        let _ = done_tx.send((taken, hold.is_news(), hold.into_folder()));
    });

    let outcome = done_rx.recv_timeout(Duration::from_secs(1));
    if outcome.is_err() {
        let _ = release_tx.send(());
        let _ = caller.join();
        panic!("folder handle check blocked past its time limit");
    }
    let (taken, is_news, held_folder) = outcome.unwrap();
    caller.join().unwrap();
    assert!(taken.unwrap_err().contains("timed out"));
    assert!(!is_news && held_folder.is_none());
    assert!(cancelled.load(Ordering::SeqCst));
    assert_eq!(checks.stuck(), 1);

    // Without a held folder, settle finishes the stream cleanly and never blocks the host.
    let pretend = Pretend::new(None);
    let failed = failure(ExecError::ConnectionLost, "the agent didn't get the destination's folder");
    assert_eq!(result(&mut host(&pretend, failed.clone(), held_folder)), failed);
    assert_eq!(pretend.seen(), ["gone"]);

    // Once the blocked check eventually exits, its stuck slot is freed.
    let _ = release_tx.send(());
    let until = Instant::now() + PATIENCE;
    while checks.stuck() != 0 {
        assert!(Instant::now() < until, "stuck count never recovered: {}", checks.stuck());
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn stuck_folder_checks_are_capped_and_recover_when_they_unblock() {
    use std::io::ErrorKind;
    use std::sync::mpsc;

    let checks = BoundedCheck::new(2);
    assert_eq!(
        checks.run(FOLDER, Duration::from_secs(1), |_| Ok("ok"), |_| panic!("not stuck")).unwrap(),
        (FOLDER, "ok")
    );
    assert_eq!(checks.stuck(), 0);

    let (tx1, rx1) = mpsc::channel::<()>();
    let (tx2, rx2) = mpsc::channel::<()>();
    for rx in [rx1, rx2] {
        let err = checks
            .run(
                FOLDER,
                Duration::from_millis(30),
                move |_| {
                    let _ = rx.recv();
                    Ok(())
                },
                |_| {},
            )
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
    }
    assert_eq!(checks.stuck(), 2);
    assert!(checks.is_full());

    // A third check fails immediately without waiting for the long timeout or running `check`.
    let begun = Instant::now();
    let err = checks
        .run(
            FOLDER,
            Duration::from_secs(10),
            |_| -> std::io::Result<()> { panic!("must not start a check while full") },
            |_| panic!("must not cancel a check that never started"),
        )
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TimedOut);
    assert!(begun.elapsed() < Duration::from_millis(500), "{:?}", begun.elapsed());

    // Unblocking one stuck check frees a slot for new checks.
    let _ = tx1.send(());
    let until = Instant::now() + PATIENCE;
    while checks.stuck() != 1 {
        assert!(Instant::now() < until, "stuck count stayed at {}", checks.stuck());
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!checks.is_full());
    assert_eq!(checks.run(FOLDER, Duration::from_secs(1), |_| Ok(42), |_| {}).unwrap(), (FOLDER, 42));

    let _ = tx2.send(());
    let until = Instant::now() + PATIENCE;
    while checks.stuck() != 0 {
        assert!(Instant::now() < until, "stuck count stayed at {}", checks.stuck());
        thread::sleep(Duration::from_millis(5));
    }
}
