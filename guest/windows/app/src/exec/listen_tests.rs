use super::*;
use crate::agent::stop_serial_serving;
use crate::exec::lens;
use crate::exec::test_host::exec_open;
use crate::exec::test_host_v2::{HostV2, PretendPort};
use guesthouse_guest_exec::v2::{
    DEFAULT_INITIAL_WINDOW, DEFAULT_MAX_STREAMS, HelloV2, NO_SESSION, V2FrameDecoder, decode_cp_result_v2,
    decode_exec_result_v2, encode_open_v2,
};
use guesthouse_guest_exec::{
    CpOpen, ExecError, ExecOpen, ExecResultPayload, Frame, FrameType, ResultPayload,
};
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::channel;

struct ResetLensDisabled;

impl Drop for ResetLensDisabled {
    fn drop(&mut self) {
        lens::set_disabled(false);
    }
}

/// Creates a connected V2 link with one active exec stream so `end_if_idle` reports busy.
fn busy_v2_link() -> (Arc<Link>, Ticket) {
    let link = Link::new(Protocol::V2, 4);
    let hello = HelloV2::new(4, DEFAULT_INITIAL_WINDOW).encode().unwrap();
    assert!(link.receive(Frame { kind: FrameType::Hello, stream_id: 0, payload: hello }).unwrap().is_none());
    let open = OpenKind::Exec(ExecOpen { stdin: false, ..exec_open("x", &[]) });
    let payload = encode_open_v2(&open).unwrap();
    let (ticket, _) = link
        .receive(Frame { kind: FrameType::Open, stream_id: 1, payload })
        .unwrap()
        .expect("busy link must open stream 1");
    (link, ticket)
}

fn ok_result() -> ResultPayload {
    ResultPayload::Exec(ExecResultPayload { exit_code: Some(0), ..Default::default() })
}

/// Blockade probe 1: a paused thread holds `Served`'s mutex indefinitely.
/// `stop_serial_serving` disables Lens immediately (before `Served::leave` finishes), returns
/// within `quiet_within + last_word`, sets `stop = true`, and lets the rest of shutdown (Lens
/// drain / forced cleanup fallback) run immediately while the mutex is still held.
#[test]
fn leave_bounds_wait_when_served_mutex_is_held_and_reaches_rest_of_shutdown() {
    let _lens_lock = lens::lock_test_state();
    let _reset = ResetLensDisabled;
    lens::set_disabled(false);

    let served = Arc::new(Served::default());
    let stop = Arc::new(AtomicBool::new(false));
    let (locked_tx, locked_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let disabled_while_blocked = Arc::new(AtomicBool::new(false));

    let holder_served = Arc::clone(&served);
    let holder_disabled = Arc::clone(&disabled_while_blocked);
    let holder = thread::spawn(move || {
        let _guard = lock(&holder_served.state);
        let _ = locked_tx.send(());
        // Observe that `lens::set_disabled(true)` happens before `Served::leave` times out.
        let check_until = Instant::now() + Duration::from_secs(2);
        while !lens::is_disabled() && Instant::now() < check_until {
            thread::sleep(Duration::from_millis(2));
        }
        holder_disabled.store(lens::is_disabled(), Ordering::SeqCst);
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
    });
    locked_rx.recv_timeout(Duration::from_secs(2)).expect("holder must acquire Served mutex");

    // `is_over()` itself must never block while `Served`'s mutex is held.
    let probe_start = Instant::now();
    assert!(!served.is_over());
    assert!(probe_start.elapsed() < Duration::from_millis(100), "is_over() must be wait-free");

    let quiet_within = Duration::from_millis(50);
    let last_word = Duration::from_millis(70);
    let budget = quiet_within + last_word;

    let started = Instant::now();
    stop_serial_serving(&served, &stop, true, quiet_within, last_word);
    let elapsed = started.elapsed();

    // Shutdown progressed past `Served::leave` while `Served`'s mutex is still held.
    assert!(
        disabled_while_blocked.load(Ordering::SeqCst),
        "lens::set_disabled(true) must run before Served::leave waits on locks"
    );
    assert!(lens::is_disabled(), "Lens must stay disabled after shutdown begins");
    assert!(stop.load(Ordering::SeqCst), "stop flag must be raised once bounded leave returns");
    assert!(served.is_over(), "Served must be marked over even when its mutex timed out");
    assert!(lens::drain(Duration::ZERO), "Lens drain step must be reached immediately after leave");
    assert!(elapsed >= budget.saturating_sub(Duration::from_millis(25)), "returned too early: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(1), "exceeded bounded leave budget: {elapsed:?}");

    let _ = release_tx.send(());
    holder.join().unwrap();
}

/// Blockade probe 2: a paused thread holds `Link::state` indefinitely.
/// `stop_serial_serving` disables Lens immediately, returns within `quiet_within + last_word`,
/// sets `stop = true`, and progresses to the rest of shutdown while `Link::state` stays held.
#[test]
fn leave_bounds_wait_when_link_state_mutex_is_held_and_reaches_rest_of_shutdown() {
    let _lens_lock = lens::lock_test_state();
    let _reset = ResetLensDisabled;
    lens::set_disabled(false);

    let served = Arc::new(Served::default());
    let link = Link::new(Protocol::V2, 4);
    assert!(served.begin(&link));

    let stop = Arc::new(AtomicBool::new(false));
    let (locked_tx, locked_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let disabled_while_blocked = Arc::new(AtomicBool::new(false));

    let holder_link = Arc::clone(&link);
    let holder_disabled = Arc::clone(&disabled_while_blocked);
    let holder = thread::spawn(move || {
        let _guard = holder_link.lock_state_for_test();
        let _ = locked_tx.send(());
        let check_until = Instant::now() + Duration::from_secs(2);
        while !lens::is_disabled() && Instant::now() < check_until {
            thread::sleep(Duration::from_millis(2));
        }
        holder_disabled.store(lens::is_disabled(), Ordering::SeqCst);
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
    });
    locked_rx.recv_timeout(Duration::from_secs(2)).expect("holder must acquire Link::state");

    let quiet_within = Duration::from_millis(50);
    let last_word = Duration::from_millis(70);
    let budget = quiet_within + last_word;

    let started = Instant::now();
    stop_serial_serving(&served, &stop, true, quiet_within, last_word);
    let elapsed = started.elapsed();

    assert!(
        disabled_while_blocked.load(Ordering::SeqCst),
        "lens::set_disabled(true) must run before Link::state wait"
    );
    assert!(lens::is_disabled(), "Lens must stay disabled");
    assert!(stop.load(Ordering::SeqCst), "stop flag must be raised once bounded leave returns");
    assert!(served.is_over(), "Served must be marked over once quiet phase ends");
    assert!(lens::drain(Duration::ZERO), "Lens drain step must be reached immediately");
    assert!(elapsed >= budget.saturating_sub(Duration::from_millis(25)), "returned too early: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(1), "exceeded bounded leave budget: {elapsed:?}");

    let _ = release_tx.send(());
    holder.join().unwrap();
}

/// Multiple consecutively blocked links during a single `Served::leave` call must all share one
/// `total_deadline = started + quiet_within + last_word` and never multiply the wait budget.
#[test]
fn multiple_blocked_links_share_one_total_deadline_without_multiplying_budget() {
    let served = Arc::new(Served::default());
    let link1 = Link::new(Protocol::V2, 4);
    let (link2, ticket2) = busy_v2_link();
    let link3 = Link::new(Protocol::V2, 4);
    assert!(served.begin(&link1));

    let (l1_locked_tx, l1_locked_rx) = channel::<()>();
    let (l1_release_tx, l1_release_rx) = channel::<()>();
    let (l2_locked_tx, l2_locked_rx) = channel::<()>();
    let (l2_release_tx, l2_release_rx) = channel::<()>();
    let (l3_locked_tx, l3_locked_rx) = channel::<()>();
    let (l3_release_tx, l3_release_rx) = channel::<()>();

    // Hold `link3.state` across the entire `leave()` call.
    let l3_for_holder = Arc::clone(&link3);
    let holder3 = thread::spawn(move || {
        let _guard = l3_for_holder.lock_state_for_test();
        let _ = l3_locked_tx.send(());
        let _ = l3_release_rx.recv_timeout(Duration::from_secs(5));
    });
    l3_locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // Hold `link2.state`, then swap `Served`'s active link from `link2` -> `link3` before dropping
    // `link2`'s guard so `leave()` moves straight to `link3` (already locked by `holder3`).
    let l2_for_holder = Arc::clone(&link2);
    let l3_for_swap = Arc::clone(&link3);
    let served_for_swap2 = Arc::clone(&served);
    let holder2 = thread::spawn(move || {
        let guard = l2_for_holder.lock_state_for_test();
        let _ = l2_locked_tx.send(());
        let _ = l2_release_rx.recv_timeout(Duration::from_secs(5));
        let swapped = {
            let mut now = lock(&served_for_swap2.state);
            if !now.is_over {
                now.link = Some(l3_for_swap);
                true
            } else {
                false
            }
        };
        drop(guard);
        swapped
    });
    l2_locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // Hold `link1.state`, then swap `Served`'s active link from `link1` -> `link2` before dropping
    // `link1`'s guard so `leave()` moves straight to `link2` (already locked by `holder2`).
    let l1_for_holder = Arc::clone(&link1);
    let l2_for_swap = Arc::clone(&link2);
    let served_for_swap1 = Arc::clone(&served);
    let holder1 = thread::spawn(move || {
        let guard = l1_for_holder.lock_state_for_test();
        let _ = l1_locked_tx.send(());
        let _ = l1_release_rx.recv_timeout(Duration::from_secs(5));
        let swapped = {
            let mut now = lock(&served_for_swap1.state);
            if !now.is_over {
                now.link = Some(l2_for_swap);
                true
            } else {
                false
            }
        };
        drop(guard);
        swapped
    });
    l1_locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let quiet_within = Duration::from_millis(300);
    let last_word = Duration::from_millis(150);
    let total_budget = quiet_within + last_word; // 450 ms

    let started = Instant::now();
    let leave_served = Arc::clone(&served);
    let leaving = thread::spawn(move || leave_served.leave(quiet_within, last_word));

    // Swap `link1 -> link2` at ~90 ms, then `link2 -> link3` at ~180 ms (both before `quiet_within`).
    thread::sleep(Duration::from_millis(90));
    let _ = l1_release_tx.send(());
    thread::sleep(Duration::from_millis(90));
    let _ = l2_release_tx.send(());

    leaving.join().unwrap();
    let elapsed = started.elapsed();

    // All three blocked links shared one 450 ms deadline rather than resetting per link (which
    // would take >= 180 + 450 = 630 ms, or 3 * 450 = 1350 ms).
    assert!(
        elapsed >= total_budget.saturating_sub(Duration::from_millis(30)),
        "returned before shared total_deadline: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(610),
        "blocked links multiplied total_deadline instead of sharing one budget: {elapsed:?}"
    );
    assert!(served.is_over());

    let _ = l3_release_tx.send(());
    assert!(holder1.join().unwrap(), "link2 should be swapped in before quiet_deadline");
    assert!(holder2.join().unwrap(), "link3 should be swapped in before quiet_deadline");
    holder3.join().unwrap();
    assert!(link1.is_refusing_for_test(), "link1 must have observed refuse_new once released");
    ticket2.finish(&ok_result());
}

/// Brief contention on both `Served` and `Link` that resolves before the deadline still completes
/// the normal handover and returns promptly once `is_done` is signaled.
#[test]
fn leave_succeeds_when_locks_release_before_deadline() {
    let served = Arc::new(Served::default());
    let (link, ticket) = busy_v2_link();
    assert!(served.begin(&link));

    let (locked_tx, locked_rx) = channel::<()>();
    let holder_served = Arc::clone(&served);
    let holder_link = Arc::clone(&link);
    let holder = thread::spawn(move || {
        let served_guard = lock(&holder_served.state);
        let link_guard = holder_link.lock_state_for_test();
        let _ = locked_tx.send(());
        thread::sleep(Duration::from_millis(30));
        drop(served_guard);
        thread::sleep(Duration::from_millis(30));
        drop(link_guard);
        // Once `leave` ends the link, simulate the listener thread finishing its parting word.
        let until = Instant::now() + Duration::from_secs(2);
        while !holder_link.is_ended_for_test() && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        holder_served.is_done.store(true, Ordering::SeqCst);
    });
    locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let started = Instant::now();
    served.leave(Duration::from_millis(120), Duration::from_secs(2));
    let elapsed = started.elapsed();

    holder.join().unwrap();
    assert!(served.is_over());
    assert!(link.is_refusing_for_test());
    assert!(link.is_ended_for_test());
    assert!(
        elapsed < Duration::from_secs(1),
        "leave should return promptly once is_done is set rather than sleeping full last_word: {elapsed:?}"
    );
    ticket.finish(&ok_result());
}

fn connected_idle_v2_link() -> Arc<Link> {
    let link = Link::new(Protocol::V2, 4);
    let hello = HelloV2::new(4, DEFAULT_INITIAL_WINDOW).encode().unwrap();
    assert!(link.receive(Frame { kind: FrameType::Hello, stream_id: 0, payload: hello }).unwrap().is_none());
    // Drain the HELLO response so the link is idle and only subsequent responses appear in the queue.
    let _ = link.take_queued_frames_for_test();
    link
}

fn open_exec_frame(stream_id: u32) -> Frame {
    let open = OpenKind::Exec(ExecOpen { stdin: false, ..exec_open("x", &[]) });
    Frame { kind: FrameType::Open, stream_id, payload: encode_open_v2(&open).unwrap() }
}

fn open_cp_get_frame(stream_id: u32) -> Frame {
    let open = OpenKind::CpGet(CpOpen { path: r"C:\x".to_owned(), recursive: false });
    Frame { kind: FrameType::Open, stream_id, payload: encode_open_v2(&open).unwrap() }
}

fn decode_single_frame(bytes: &[u8]) -> Frame {
    let mut decoder = V2FrameDecoder::new();
    let mut left = bytes;
    let frame = decoder.next_frame(&mut left).unwrap().expect("must decode a frame");
    assert!(left.is_empty(), "unexpected trailing bytes");
    frame
}

/// Regression test 1a: when `Served.state` is held across `Served::leave`, the atomic `leaves`
/// signal immediately blocks new `OPEN`s on the live listener before `refuse_new_until` can run,
/// returning `AgentUnreachable` refusals and starting zero new commands.
#[test]
fn open_is_refused_over_listener_while_served_mutex_is_held_during_leave() {
    let port = PretendPort::default();
    let stop = Arc::clone(&port.stop);
    let served = Arc::new(Served::default());
    let started = Arc::new(AtomicUsize::new(0));

    let listen_port = port.clone();
    let listen_stop = Arc::clone(&stop);
    let listen_served = Arc::clone(&served);
    let listen_started = Arc::clone(&started);
    let listener = thread::spawn(move || {
        listen(
            &listen_stop,
            &listen_served,
            move || listen_port.again(),
            4,
            move |ticket, _| {
                listen_started.fetch_add(1, Ordering::SeqCst);
                ticket.finish(&ok_result());
            },
        );
    });

    let mut host = HostV2::on(port.clone());
    host.connect(4, DEFAULT_INITIAL_WINDOW);
    host.open(1, &OpenKind::Exec(ExecOpen { stdin: false, ..exec_open("ok", &[]) }));
    assert_eq!(host.finish(1).exec_result().exit_code, Some(0));
    assert_eq!(started.load(Ordering::SeqCst), 1);

    // Block `Served.state` so `Served::leave` cannot lock it or reach `link.refuse_new_until`.
    let (locked_tx, locked_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let holder_served = Arc::clone(&served);
    let holder = thread::spawn(move || {
        let _guard = lock(&holder_served.state);
        let _ = locked_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
    });
    locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let leave_served = Arc::clone(&served);
    let leaving =
        thread::spawn(move || leave_served.leave(Duration::from_millis(120), Duration::from_millis(120)));

    let wait_until = Instant::now() + Duration::from_secs(2);
    while !served.leaves.load(Ordering::SeqCst) {
        assert!(Instant::now() < wait_until, "Served::leave must raise leaves atomically");
        thread::sleep(Duration::from_millis(1));
    }

    // Even with `Served.state` blocked and `stop == false`, new OPENs must be refused cleanly.
    host.open(2, &OpenKind::Exec(ExecOpen { stdin: false, ..exec_open("late-exec", &[]) }));
    host.open(3, &OpenKind::CpGet(CpOpen { path: r"C:\late".to_owned(), recursive: false }));
    assert_eq!(host.finish(2).exec_result().error, Some(ExecError::AgentUnreachable));
    assert_eq!(host.finish(3).cp_result().error, Some(ExecError::AgentUnreachable));
    assert_eq!(started.load(Ordering::SeqCst), 1, "no new command may start after leave begins");

    leaving.join().unwrap();
    assert!(served.is_over());
    stop.store(true, Ordering::SeqCst);
    let _ = release_tx.send(());
    holder.join().unwrap();
    listener.join().unwrap();
    assert_eq!(started.load(Ordering::SeqCst), 1);
}

/// Regression test 1b: new `OPEN`s are refused with `AgentUnreachable` (and start no work) when
/// (a) `Link.state` stayed blocked past `refuse_new_until`/`end_now_until` during `Served::leave`,
/// (b) `Served.state` stayed blocked across `stop_serial_serving` (raising `leaves`, `is_over`,
/// and `stop`), or (c) `stop` is raised on its own without `Served::leave`.
#[test]
fn open_is_refused_when_link_or_served_blocked_or_stop_is_set() {
    // (a) `Link.state` blocked across the entire `Served::leave` call so both `refuse_new_until`
    // and `end_now_until` time out and return `false`.
    let served = Arc::new(Served::default());
    let link = connected_idle_v2_link();
    assert!(served.begin(&link));
    {
        let (locked_tx, locked_rx) = channel::<()>();
        let (release_tx, release_rx) = channel::<()>();
        let holder_link = Arc::clone(&link);
        let holder = thread::spawn(move || {
            let _guard = holder_link.lock_state_for_test();
            let _ = locked_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        served.leave(Duration::from_millis(30), Duration::from_millis(30));
        assert!(served.is_over());

        let _ = release_tx.send(());
        holder.join().unwrap();
    }
    assert!(!link.is_ended_for_test(), "end_now_until timed out while Link.state was held");
    assert!(link.receive(open_exec_frame(1)).unwrap().is_none(), "exec OPEN must be refused");
    assert!(link.receive(open_cp_get_frame(2)).unwrap().is_none(), "cp OPEN must be refused");
    let queued = link.take_queued_frames_for_test();
    assert_eq!(queued.len(), 2);
    let f1 = decode_single_frame(&queued[0]);
    let f2 = decode_single_frame(&queued[1]);
    assert_eq!((f1.kind, f1.stream_id), (FrameType::Result, 1));
    assert_eq!(decode_exec_result_v2(&f1.payload).unwrap().payload.error, Some(ExecError::AgentUnreachable));
    assert_eq!((f2.kind, f2.stream_id), (FrameType::Result, 2));
    assert_eq!(decode_cp_result_v2(&f2.payload).unwrap().error, Some(ExecError::AgentUnreachable));

    // (b) `Served.state` blocked across `stop_serial_serving` (both `leaves`/`is_over` and `stop`).
    let _lens_lock = lens::lock_test_state();
    let _reset = ResetLensDisabled;
    let served_b = Arc::new(Served::default());
    let stop_b = Arc::new(AtomicBool::new(false));
    let link_b = connected_idle_v2_link();
    link_b.attach_stop(Arc::clone(&stop_b));
    assert!(served_b.begin(&link_b));
    {
        let (locked_tx, locked_rx) = channel::<()>();
        let (release_tx, release_rx) = channel::<()>();
        let holder_served = Arc::clone(&served_b);
        let holder = thread::spawn(move || {
            let _guard = lock(&holder_served.state);
            let _ = locked_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        stop_serial_serving(&served_b, &stop_b, true, Duration::from_millis(30), Duration::from_millis(30));
        assert!(stop_b.load(Ordering::SeqCst));
        assert!(served_b.is_over());
        assert!(link_b.receive(open_exec_frame(1)).unwrap().is_none(), "OPEN must be refused after stop");
        let queued = link_b.take_queued_frames_for_test();
        assert_eq!(queued.len(), 1);
        let f1 = decode_single_frame(&queued[0]);
        assert_eq!((f1.kind, f1.stream_id), (FrameType::Result, 1));
        assert_eq!(
            decode_exec_result_v2(&f1.payload).unwrap().payload.error,
            Some(ExecError::AgentUnreachable)
        );
        // Registering a new link once `is_over` is set must fail immediately without blocking on `state`.
        let late_link = connected_idle_v2_link();
        let begin_start = Instant::now();
        assert!(!served_b.begin(&late_link));
        assert!(begin_start.elapsed() < Duration::from_millis(100));

        let _ = release_tx.send(());
        holder.join().unwrap();
    }

    // (c) `stop` raised alone without calling `Served::leave`.
    let stop_c = Arc::new(AtomicBool::new(false));
    let link_c = connected_idle_v2_link();
    link_c.attach_stop(Arc::clone(&stop_c));
    stop_c.store(true, Ordering::SeqCst);
    assert!(link_c.receive(open_exec_frame(1)).unwrap().is_none(), "stop alone must refuse OPEN");
    let queued = link_c.take_queued_frames_for_test();
    assert_eq!(queued.len(), 1);
    let f1 = decode_single_frame(&queued[0]);
    assert_eq!((f1.kind, f1.stream_id), (FrameType::Result, 1));
    assert_eq!(decode_exec_result_v2(&f1.payload).unwrap().payload.error, Some(ExecError::AgentUnreachable));
}

/// Regression test 2: `is_over` is published strictly before `end_if_idle_until` ends the link
/// (never falsely when a link is still busy), so even with a 100 ms thread pause right after the
/// link ends, `listen` never skips parting refusals or `NO_SESSION`.
#[test]
fn is_over_published_before_link_end_and_parting_word_never_skipped_with_100ms_delay() {
    // 1. Busy link must never publish `is_over` prematurely.
    let busy_served = Arc::new(Served::default());
    let (busy_link, busy_ticket) = busy_v2_link();
    assert!(busy_served.begin(&busy_link));
    assert!(!busy_served.end_if_idle_until(Some(Instant::now())));
    assert!(!busy_served.is_over(), "busy link must not set is_over");
    assert!(!busy_served.end_if_idle());
    assert!(!busy_served.is_over(), "busy link must not set is_over via end_if_idle");
    busy_ticket.finish(&ok_result());

    // 2. Deterministic ordering probe: the instant `link.wait_for_end()` wakes up, `is_over()` is
    // already `true`—even when `end_if_idle_until` pauses for 100 ms before returning.
    let probe_served = Arc::new(Served::default());
    probe_served.delay_after_idle_end_ms.store(100, Ordering::SeqCst);
    let probe_link = connected_idle_v2_link();
    assert!(probe_served.begin(&probe_link));
    let (ready_tx, ready_rx) = channel::<()>();
    let watcher_link = Arc::clone(&probe_link);
    let watcher_served = Arc::clone(&probe_served);
    let watcher = thread::spawn(move || {
        let _ = ready_tx.send(());
        watcher_link.wait_for_end();
        let saw_over = watcher_served.is_over();
        watcher_served.is_done.store(true, Ordering::SeqCst);
        saw_over
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    probe_served.leave(Duration::from_secs(1), Duration::from_secs(1));
    assert!(watcher.join().unwrap(), "is_over must already be visible when wait_for_end wakes");

    // 3. Full end-to-end `listen()` test with 100 ms simulated pause right after `end_if_idle_until`
    // ends the link, repeated 3 times to verify parting refusals and `NO_SESSION` are never lost.
    for attempt in 0..3 {
        let port = PretendPort::default();
        let stop = Arc::clone(&port.stop);
        let served = Arc::new(Served::default());
        served.delay_after_idle_end_ms.store(100, Ordering::SeqCst);

        let listen_port = port.clone();
        let listen_stop = Arc::clone(&stop);
        let listen_served = Arc::clone(&served);
        let listener = thread::spawn(move || {
            listen(
                &listen_stop,
                &listen_served,
                move || listen_port.again(),
                4,
                move |ticket, _| {
                    ticket.finish(&ok_result());
                },
            );
        });

        let mut host = HostV2::on(port.clone());
        host.connect(4, DEFAULT_INITIAL_WINDOW);
        for stream_id in [1, 2] {
            host.open(stream_id, &OpenKind::Exec(ExecOpen { stdin: false, ..exec_open("ok", &[]) }));
            assert_eq!(host.finish(stream_id).exec_result().exit_code, Some(0));
        }

        let leave_served = Arc::clone(&served);
        let leaving = thread::spawn(move || {
            leave_served.leave(Duration::from_secs(1), Duration::from_secs(2));
        });

        let mut next_stream = 3u32;
        loop {
            let frame = host.next();
            if frame.kind == FrameType::Hello {
                assert_eq!(frame.stream_id, 0);
                assert_eq!(
                    HelloV2::decode(&frame.payload).unwrap().session,
                    Some(NO_SESSION),
                    "attempt {attempt}: final HELLO must signal NO_SESSION"
                );
                break;
            }
            assert_eq!(
                (frame.kind, frame.stream_id),
                (FrameType::Result, next_stream),
                "attempt {attempt}: missing parting refusal for stream {next_stream}"
            );
            assert_eq!(
                decode_exec_result_v2(&frame.payload).unwrap().payload.error,
                Some(ExecError::AgentUnreachable),
                "attempt {attempt}: parting refusal for stream {next_stream} must be AgentUnreachable"
            );
            next_stream += 1;
        }
        assert!(
            next_stream > DEFAULT_MAX_STREAMS,
            "attempt {attempt}: expected parting refusals past DEFAULT_MAX_STREAMS, got {next_stream}"
        );

        leaving.join().unwrap();
        listener.join().unwrap();
        assert!(served.is_over());
    }
}
