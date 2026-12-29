use super::super::fences::wait_message;
use super::*;
use crate::pending::GATE_TIMEOUT;

/// Long past every deadline.
const LATER: Duration = Duration::from_secs(60);

/// A queue on a context of its own. Returns the queue, its progress object and its fence.
fn own_queue(session: &mut TestSession) -> (u32, u32, u64) {
    let context = create_context(session, 0);
    create_queue(session, context)
}

/// A submission the card has nothing to do for, as when a program only signals.
fn submit_empty(session: &mut TestSession, queue: u32, value: u64) {
    session.backend_mut().run_work = false;
    submit(session, queue, value);
    session.backend_mut().run_work = true;
}

fn status_of_submission(session: &mut TestSession, queue: u32, value: u64) -> u32 {
    let mut request = message(Command::SubmitToHardwareQueue, 0x50);
    set_u32(&mut request, 0x18, queue);
    set_u64(&mut request, 0x20, value);
    status_of(&send(session, &request))
}

fn value(session: &TestSession, fence: u64) -> u64 {
    session.memory().read_u64(fence).unwrap()
}

/// The card ends a run.
fn write(session: &mut TestSession, fence: u64, value: u64) {
    session.memory_mut().write_u64(fence, value).unwrap();
    session.poll(Instant::now());
}

#[test]
fn an_empty_submission_of_a_healthy_queue_is_over_at_once() {
    let mut session = running_session();
    let (queue, _, fence) = own_queue(&mut session);
    submit(&mut session, queue, 1);
    submit_empty(&mut session, queue, 2);
    assert_eq!(value(&session, fence), 2);
    submit(&mut session, queue, 3);
    session.poll(Instant::now());
    assert_eq!(session.backend().doorbells, [(queue, 1), (queue, 3)]);
    write(&mut session, fence, 3);
    assert!(session.pending.is_empty() && !session.queues[&queue].failed);
}

/// Two queues that take turns: the first waits for the second, which waits for the first's empty
/// submission. What the first has behind its own wait comes later, and nothing waits for that.
#[test]
fn work_behind_a_later_wait_does_not_hold_up_an_empty_submission() {
    let mut session = running_session();
    let (first, progress, fence) = own_queue(&mut session);
    let (second, second_progress, second_fence) = own_queue(&mut session);
    submit(&mut session, first, 1);
    write(&mut session, fence, 1);
    submit(&mut session, first, 2);
    submit_empty(&mut session, first, 3);
    gpu_wait(&mut session, first, second_progress, 1);
    submit(&mut session, first, 4);
    gpu_wait(&mut session, second, progress, 3);
    submit(&mut session, second, 1);
    session.poll(Instant::now());
    assert_eq!(session.backend().doorbells, [(first, 1), (first, 2), (second, 1)]);
    write(&mut session, second_fence, 1);
    assert_eq!(session.backend().doorbells.last(), Some(&(first, 4)));
    assert!(session.gates.is_empty() && !session.queues[&first].failed);
}

/// What a queue had on the card, or behind its gate, writes the fence when it ends.
#[test]
fn a_fence_never_goes_back_for_work_that_was_refused_behind_other_work() {
    let mut session = running_session();
    let (queue, progress, fence) = own_queue(&mut session);
    let (gate, _, gate_fence) = create_fence(&mut session, 0);
    submit(&mut session, queue, 1);
    gpu_wait(&mut session, queue, gate, 1);
    submit(&mut session, queue, 2);
    session.queues.get_mut(&queue).unwrap().failed = true;
    for value in [3, 4] {
        assert_eq!(status_of_submission(&mut session, queue, value), Status::UNSUCCESSFUL.0);
    }
    send(&mut session, &wait_message(&[progress], &[4], false, 0xE));
    session.poll(Instant::now());
    assert_eq!(value(&session, fence), 0, "the first is still on the card");
    write(&mut session, fence, 1);
    assert_eq!(value(&session, fence), 1, "the second is held back");
    write(&mut session, gate_fence, 1);
    assert_eq!(value(&session, fence), 1, "and is on the card now");
    write(&mut session, fence, 2);
    assert_eq!(value(&session, fence), 4, "nothing earlier is left");
    session.poll(Instant::now());
    let woken = Notice::WakeEvent { event: 0xE, release: 1 };
    assert!(session.take_notices().any(|notice| notice == woken), "whoever waits for the last goes on");
    assert!(session.pending.is_empty());
}

#[test]
fn a_fence_never_goes_back_for_work_whose_doorbell_failed_behind_other_work() {
    let mut session = running_session();
    let (queue, _, fence) = own_queue(&mut session);
    submit(&mut session, queue, 1);
    session.backend_mut().fail_rings = true;
    submit(&mut session, queue, 2);
    assert_eq!(status_of_submission(&mut session, queue, 3), Status::UNSUCCESSFUL.0);
    session.poll(Instant::now());
    assert_eq!(value(&session, fence), 0, "the first is still on the card");
    write(&mut session, fence, 1);
    assert_eq!(value(&session, fence), 3);
    session.poll(Instant::now());
    assert!(session.pending.is_empty());
}

/// Behind a gate the doorbells ring one after another, and one can fail with others to come.
#[test]
fn a_failed_doorbell_waits_for_what_was_before_it_and_not_for_what_comes_after() {
    let mut session = running_session();
    let (queue, _, fence) = own_queue(&mut session);
    let (gate, _, gate_fence) = create_fence(&mut session, 0);
    let (later, _, _) = create_fence(&mut session, 0);
    submit(&mut session, queue, 1);
    gpu_wait(&mut session, queue, gate, 1);
    submit(&mut session, queue, 2);
    gpu_wait(&mut session, queue, later, 1);
    submit(&mut session, queue, 3);
    session.backend_mut().fail_rings = true;
    write(&mut session, gate_fence, 1);
    assert_eq!(value(&session, fence), 0, "the first is still on the card");
    write(&mut session, fence, 1);
    assert_eq!(value(&session, fence), 2, "though the third is still held back");
}

/// Submissions go on coming to a queue that has failed.
#[test]
fn what_a_failed_queue_is_sent_later_does_not_hold_up_what_was_refused_before() {
    let mut session = running_session();
    let (queue, _, fence) = own_queue(&mut session);
    submit(&mut session, queue, 1);
    session.queues.get_mut(&queue).unwrap().failed = true;
    for value in 2..=100 {
        status_of_submission(&mut session, queue, value);
        session.poll(Instant::now());
    }
    assert_eq!(session.pending.len(), 2, "the first's watch, and one for all that wait for the first");
    write(&mut session, fence, 1);
    assert_eq!(value(&session, fence), 100);
}

/// The card can stop with work before what was refused, and a wait before it can go on for ever.
#[test]
fn a_refused_submission_is_over_at_a_deadline_whatever_was_before_it() {
    for behind_a_gate in [false, true] {
        let mut session = running_session();
        let (queue, _, fence) = own_queue(&mut session);
        if behind_a_gate {
            let (gate, _, _) = create_fence(&mut session, 0);
            gpu_wait(&mut session, queue, gate, 1);
            // The card takes the work before it at no time.
            session.backend_mut().refused_rings = u32::MAX;
        }
        submit(&mut session, queue, 1);
        session.queues.get_mut(&queue).unwrap().failed = true;
        status_of_submission(&mut session, queue, 2);
        let now = Instant::now();
        session.poll(now + QUEUE_TIMEOUT - Duration::from_secs(1));
        assert_eq!(value(&session, fence), 0);
        session.poll(now + GATE_TIMEOUT + QUEUE_TIMEOUT + PAST_THE_TIMEOUT);
        session.poll(now + GATE_TIMEOUT + QUEUE_TIMEOUT + PAST_THE_TIMEOUT);
        assert_eq!(value(&session, fence), 2, "behind a gate: {behind_a_gate}");
    }
}

/// A paused guest's time stands still.
#[test]
fn a_pause_does_not_count_toward_the_deadline() {
    let mut session = running_session();
    let (queue, _, fence) = own_queue(&mut session);
    submit(&mut session, queue, 1);
    session.queues.get_mut(&queue).unwrap().failed = true;
    status_of_submission(&mut session, queue, 2);
    let now = Instant::now();
    session.pause(now);
    session.poll(now + LATER);
    assert_eq!(value(&session, fence), 0);
    session.resume(now + LATER);
    session.poll(now + LATER);
    assert_eq!(value(&session, fence), 0);
    session.poll(now + LATER + LATER);
    session.poll(now + LATER + LATER);
    assert_eq!(value(&session, fence), 2);
}

/// Not every card stops what it has when a queue closes. What was held back for one never runs.
#[test]
fn the_fences_of_a_process_off_the_gpu_go_up_after_the_runs_it_still_has() {
    for (ended, expected) in [(Some(0), 0), (None, 2)] {
        let mut session = running_session();
        let (queue, _, fence) = own_queue(&mut session);
        let (gate, _, _) = create_fence(&mut session, 0);
        submit(&mut session, queue, 1);
        gpu_wait(&mut session, queue, gate, 1);
        submit(&mut session, queue, 2);
        session.backend_mut().runs_ended = ended;
        let space = session.queues[&queue].space;
        session.stop_space(space);
        assert_eq!(value(&session, fence), expected);
        write(&mut session, fence, expected.max(1));
        assert_eq!(value(&session, fence), 2, "without waiting for the gate");
        session.poll(Instant::now());
        assert!(session.pending.is_empty() && session.gates.is_empty());
    }
}

#[test]
fn a_process_with_nothing_on_the_card_has_its_fences_up_at_once() {
    let mut session = running_session();
    let (queue, _, fence) = own_queue(&mut session);
    let (gate, _, _) = create_fence(&mut session, 0);
    gpu_wait(&mut session, queue, gate, 1);
    submit(&mut session, queue, 1);
    // Another process keeps the card busy.
    session.backend_mut().runs_ended = Some(0);
    session.backend_mut().runs_sent = 1;
    let space = session.queues[&queue].space;
    session.stop_space(space);
    assert_eq!(value(&session, fence), 1);
}

/// The fence's page goes to someone else once the queue is gone, or the guest has restarted.
#[test]
fn nothing_is_written_for_a_queue_that_is_gone() {
    let gone: [fn(&mut TestSession, u32); 2] =
        [|session, queue| session.close_queue(queue), |session, _| session.guest_reset()];
    for go in gone {
        let mut session = running_session();
        let (queue, _, fence) = own_queue(&mut session);
        submit(&mut session, queue, 1);
        session.queues.get_mut(&queue).unwrap().failed = true;
        status_of_submission(&mut session, queue, 2);
        go(&mut session, queue);
        write(&mut session, fence, 1);
        session.poll(Instant::now() + LATER);
        assert_eq!(value(&session, fence), 1);
        assert!(session.pending.is_empty());
    }
}
