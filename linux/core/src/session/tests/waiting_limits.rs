//! How many updates, waits and signals may wait for their fences, how hard they are looked at, and what
//! the guest hears past that.

use super::fences::wait_message;
use super::mappings::{operation, update_with_flags};
use super::*;
use crate::pending::{GATE_TIMEOUT, LONG_WAIT, MOST_WAITING, MOST_WAITING_BYTES, Signal, Target};
use crate::waiting_room::{MOST_BYTES, MOST_PLACES};

#[test]
fn address_updates_wait_only_up_to_a_limit() {
    let mut session = session();
    let (_, handle) = allocate(&mut session, private(0x2000));
    let (sync, _, _) = create_fence(&mut session, 0);
    let operations = [operation(0, 0x5000_0000, 0x2000, u64::from(handle), 0)];
    for _ in 0..MOST_WAITING {
        assert_eq!(status_of(&update_with_flags(&mut session, sync, 9, 0, &operations)), SUCCESS);
    }
    let refused = update_with_flags(&mut session, sync, 9, 0, &operations);
    assert_eq!(status_of(&refused), Status::NO_MEMORY.0);
    assert_eq!(session.pending.len(), MOST_WAITING);
}

#[test]
fn cpu_waits_wait_only_up_to_a_limit() {
    let mut session = session();
    let (sync, _, _) = create_fence(&mut session, 0);
    for event in 0..MOST_WAITING as u64 {
        assert_eq!(status_of(&send(&mut session, &wait_message(&[sync], &[9], false, event))), SUCCESS);
    }
    let refused = send(&mut session, &wait_message(&[sync], &[9], false, 0xE));
    assert_eq!(status_of(&refused), Status::NO_MEMORY.0);
    assert_eq!(session.pending.len(), MOST_WAITING);
}

#[test]
fn cpu_waits_hold_only_so_many_fences_between_them() {
    let mut session = session();
    let (sync, _, _) = create_fence(&mut session, 0);
    let long = wait_message(&[sync; FENCES], &[9; FENCES], false, 0xE);
    let fit = MOST_WAITING_BYTES / (FENCES * size_of::<Signal>());
    for _ in 0..fit {
        assert_eq!(status_of(&send(&mut session, &long)), SUCCESS);
    }
    assert_eq!(status_of(&send(&mut session, &long)), Status::NO_MEMORY.0);
    assert_eq!(session.pending.len(), fit);
}

/// QEMU answers a CPU wait itself and sends it on with no reply wanted. The guest's thread then
/// sleeps on the event, so a wait that can't be taken has to set it.
#[test]
fn a_refused_cpu_wait_nobody_waits_for_wakes_its_event() {
    let mut session = session();
    let (sync, _, _) = create_fence(&mut session, 0);
    for event in 0..MOST_WAITING as u64 {
        send(&mut session, &wait_message(&[sync], &[9], false, event));
    }
    assert_eq!(session.take_notices().count(), 0);
    let mut out = Vec::new();
    let _ = session.handle_message(&wait_message(&[sync], &[9], false, 0xE), None, &mut out);
    let notices: Vec<_> = session.take_notices().collect();
    assert_eq!(notices, [Notice::WakeEvent { event: 0xE, release: 1 }]);
    assert_eq!(session.pending.len(), MOST_WAITING);
}

#[test]
fn a_cpu_wait_that_goes_on_is_looked_at_with_the_background_pace() {
    let mut session = session();
    let (sync, _, _) = create_fence(&mut session, 0);
    let now = Instant::now();
    send(&mut session, &wait_message(&[sync], &[9], false, 0xE));
    assert_eq!(session.poll(now), Waiting::Urgent);
    assert_eq!(session.poll(now + LONG_WAIT * 2), Waiting::Background);
}

/// A wait or a signal on this many fences.
const FENCES: usize = 10_000;
const FENCES_FIT: usize = MOST_BYTES / (FENCES * size_of::<Signal>());
/// Long past every deadline.
const LATER: Duration = Duration::from_secs(60);

fn gpu_wait_message(handle: u32, objects: &[u32], value: u64) -> Vec<u8> {
    let mut request = message(Command::WaitOnGpu, 0x28);
    set_u32(&mut request, 0x18, handle);
    set_u32(&mut request, 0x1C, objects.len() as u32);
    objects.iter().for_each(|_| request.extend_from_slice(&value.to_le_bytes()));
    objects.iter().for_each(|object| request.extend_from_slice(&object.to_le_bytes()));
    request
}

fn token_message(context: u32, token: u64) -> Vec<u8> {
    let mut request = message(Command::PresentToken, 0x38);
    set_u32(&mut request, 0x18, context);
    set_u64(&mut request, 0x20, token);
    request
}

/// Sends a message as the guest's driver does when it wants no answer.
fn send_unasked(session: &mut TestSession, message: &[u8]) {
    let _ = session.handle_message(message, None, &mut Vec::new());
}

struct Busy {
    session: TestSession,
    context: u32,
    queue: u32,
    /// The queue waits for this.
    gate: u32,
}

/// A context whose queue waits for a fence, so what follows on it waits as well.
fn busy() -> Busy {
    let mut session = session();
    session.backend_mut().run_work = true;
    let context = create_context(&mut session, 0);
    let (queue, _, _) = create_queue(&mut session, context);
    let (gate, _, _) = create_fence(&mut session, 0);
    gpu_wait(&mut session, context, gate, 1);
    Busy { session, context, queue, gate }
}

/// Has as much wait as may, with presents on a queue that isn't `queue`.
fn fill(session: &mut TestSession) {
    let context = create_context(session, 0);
    create_queue(session, context);
    let (gate, _, _) = create_fence(session, 0);
    gpu_wait(session, context, gate, 1);
    while session.waiting_room.has_room(1, 1 << 10) {
        assert_eq!(status_of(&send(session, &token_message(context, 7))), SUCCESS);
    }
    assert_eq!(session.waiting_room.waited().places, MOST_PLACES);
    assert_eq!(session.take_notices().count(), 0);
}

fn submission_status(session: &mut TestSession, queue: u32, value: u64) -> u32 {
    let mut request = message(Command::SubmitToHardwareQueue, 0x50);
    set_u32(&mut request, 0x18, queue);
    set_u64(&mut request, 0x20, value);
    status_of(&send(session, &request))
}

#[test]
fn gpu_waits_hold_only_so_many_fences_and_a_refusal_is_said() {
    let Busy { mut session, context, queue, gate } = busy();
    let long = gpu_wait_message(context, &[gate; FENCES], 9);
    let taken = (0..2 * FENCES_FIT).filter(|_| status_of(&send(&mut session, &long)) == SUCCESS).count();
    assert!((FENCES_FIT - 1..=FENCES_FIT).contains(&taken), "{taken}");
    assert_eq!(status_of(&send(&mut session, &long)), Status::NO_MEMORY.0);
    assert!(!session.queues[&queue].failed, "the guest has heard of it, and its driver decides");
    assert!(session.waiting_room.waited().bytes <= MOST_BYTES);
}

#[test]
fn a_wait_of_a_context_counts_for_each_queue_it_holds() {
    let mut session = session();
    let context = create_context(&mut session, 0);
    (0..3).for_each(|_| _ = create_queue(&mut session, context));
    let (sync, _, _) = create_fence(&mut session, 0);
    send(&mut session, &gpu_wait_message(context, &[sync; 5], 9));
    let waited = session.waiting_room.waited();
    assert_eq!((waited.places, waited.bytes), (3, 3 * 5 * size_of::<Signal>()));
}

#[test]
fn signals_behind_a_queue_hold_only_so_many_fences_and_a_refusal_is_said() {
    let Busy { mut session, context, gate, .. } = busy();
    let long = signal_message(&[gate; FENCES], &[context], &[9; FENCES]);
    let taken = (0..2 * FENCES_FIT).filter(|_| status_of(&send(&mut session, &long)) == SUCCESS).count();
    assert!((FENCES_FIT - 1..=FENCES_FIT).contains(&taken), "{taken}");
    assert_eq!(status_of(&send(&mut session, &long)), Status::NO_MEMORY.0);
}

/// Without an answer the guest's driver goes on as if the wait had been taken. Its work may not run
/// before what it waits for, and its program has to hear of it.
#[test]
fn a_refused_wait_nobody_asked_about_loses_the_queue_its_device() {
    let Busy { mut session, context, queue, gate } = busy();
    let (bystander, _, _) = {
        let context = create_context(&mut session, 0);
        create_queue(&mut session, context)
    };
    fill(&mut session);
    send_unasked(&mut session, &gpu_wait_message(context, &[gate], 9));
    assert!(session.queues[&queue].failed);
    assert_eq!(submission_status(&mut session, queue, 1), Status::UNSUCCESSFUL.0);
    assert!(session.backend().doorbells.is_empty(), "the work doesn't run");
    let fence = session.queues[&queue].fence;
    assert_eq!(session.memory().read_u64(fence).unwrap(), 1, "and nobody waits for it");
    assert_eq!(submission_status(&mut session, bystander, 1), SUCCESS, "other programs go on");
}

#[test]
fn a_refused_signal_nobody_asked_about_still_goes_out() {
    let Busy { mut session, context, queue, .. } = busy();
    let (sync, _, fence) = create_fence(&mut session, 0);
    fill(&mut session);
    send_unasked(&mut session, &signal_message(&[sync], &[context], &[5]));
    assert_eq!(session.memory().read_u64(fence).unwrap(), 5, "whoever waits for it goes on");
    assert!(session.queues[&queue].failed, "and its program hears that something is wrong");
}

#[test]
fn a_refused_event_nobody_asked_about_is_set() {
    let Busy { mut session, context, .. } = busy();
    fill(&mut session);
    let mut request = signal_message(&[], &[context], &[]);
    set_u32(&mut request, 0x1C, 2);
    set_u64(&mut request, 0x30, 0xE);
    send_unasked(&mut session, &request);
    assert_eq!(session.take_notices().collect::<Vec<_>>(), [Notice::WakeEvent { event: 0xE, release: 1 }]);
}

/// The compositor stops for good without its token.
#[test]
fn a_present_past_the_limit_gets_its_token_back_at_once() {
    let Busy { mut session, context, queue, .. } = busy();
    fill(&mut session);
    assert_eq!(status_of(&send(&mut session, &token_message(context, 5))), SUCCESS);
    assert_eq!(session.take_notices().collect::<Vec<_>>(), [Notice::PresentDone { token: [5, 0, 0] }]);
    assert!(!session.queues[&queue].failed);
}

/// Each submission the card has no room for is kept whole until it has.
#[test]
fn submissions_that_wait_for_room_hold_only_so_much_between_them() {
    const SIZE: usize = 1 << 20;
    let mut session = session();
    session.backend_mut().run_work = true;
    let context = create_context(&mut session, 0);
    let (queue, _, fence) = create_queue(&mut session, context);
    session.backend_mut().busy_starts = u32::MAX;
    let mut request = message(Command::SubmitToHardwareQueue, SIZE);
    set_u32(&mut request, 0x18, queue);
    let submit = |session: &mut TestSession, value: u64| {
        let mut request = request.clone();
        set_u64(&mut request, 0x20, value);
        let mut out = Vec::new();
        (session.handle_message(&request, Some(ReplyTicket::default()), &mut out), out)
    };
    let fit = (MOST_BYTES / SIZE) as u64;
    for value in 1..=fit {
        assert_eq!(submit(&mut session, value).0, Answer::Held);
    }
    session.poll(Instant::now());
    assert_eq!(session.pending.len() as u64, fit, "each finds its own place again");
    let (answer, out) = submit(&mut session, fit + 1);
    assert_eq!((answer, status_of(&out)), (Answer::Now, Status::NO_MEMORY.0));
    assert!(session.queues[&queue].failed, "work of the queue is missing, so nothing after it may run");
    assert_eq!(session.memory().read_u64(fence).unwrap(), fit + 1, "and nobody waits for it");
    session.poll(Instant::now());
    assert!(session.pending.is_empty(), "those that waited are over as well");
    assert_eq!(session.memory().read_u64(fence).unwrap(), fit + 1, "and take nothing back");
}

#[test]
fn a_first_lock_that_moves_on_has_one_place_at_a_time() {
    const LENGTH: usize = MOST_BYTES / 4 * 3;
    let mut session = session();
    session.backend_mut().run_work = true;
    let context = create_context(&mut session, 0);
    let (queue, _, fence) = create_queue(&mut session, context);
    let (_, allocation) = allocate(&mut session, private(0x1000));
    map(&mut session, allocation, 0, 0, 0);
    submit(&mut session, queue, 1);
    let mut request = message(Command::LockForCpu, LENGTH);
    set_u32(&mut request, 0x1C, allocation);
    let answer = session.handle_message(&request, Some(ReplyTicket::default()), &mut Vec::new());
    assert_eq!(answer, Answer::Held);
    session.memory_mut().write_u64(fence, 1).unwrap();
    session.poll(Instant::now());
    session.poll(Instant::now());
    assert_eq!(session.take_replies().count(), 1);
    let waited = session.waiting_room.waited();
    assert_eq!((waited.places, waited.most_places, waited.most_bytes), (0, 1, LENGTH + size_of::<Target>()));
}

#[test]
fn a_wait_on_what_is_no_queue_or_context_is_refused() {
    let mut session = session();
    let (sync, _, _) = create_fence(&mut session, 0);
    let reply = send(&mut session, &gpu_wait_message(0x1234, &[sync], 9));
    assert_eq!(status_of(&reply), Status::INVALID_PARAMETER.0);
    assert!(session.gates.is_empty() && session.pending.is_empty());
}

#[test]
fn everything_that_waited_gives_its_place_back() {
    let full = || {
        let mut busy = busy();
        fill(&mut busy.session);
        busy
    };
    let places = |session: &TestSession| session.waiting_room.waited().places;

    let Busy { mut session, .. } = full();
    session.poll(Instant::now() + LATER);
    assert_eq!(places(&session), 0, "once it has gone on");

    let Busy { mut session, .. } = full();
    session.guest_reset();
    assert_eq!(places(&session), 0, "once the guest has restarted");

    let Busy { mut session, context, gate, .. } = busy();
    send(&mut session, &gpu_wait_message(context, &[gate], 9));
    let mut destroy = message(Command::DestroyContext, 0x20);
    set_u32(&mut destroy, 0x18, context);
    send(&mut session, &destroy);
    session.poll(Instant::now());
    assert_eq!(places(&session), 0, "once its context has gone");
}

/// Everything that waits on one object leaves at once when its time is up. The daemon serves nobody
/// meanwhile, so the work for that may only grow with what waits, and not with its square.
#[test]
fn waits_that_run_out_together_are_let_go_quickly() {
    let Busy { mut session, context, gate, .. } = busy();
    let long = gpu_wait_message(context, &[gate; FENCES], 9);
    while status_of(&send(&mut session, &long)) == SUCCESS {}
    let started = Instant::now();
    session.poll(started + GATE_TIMEOUT + Duration::from_secs(1));
    assert!(session.gates.is_empty());
    let took = started.elapsed();
    assert!(took < Duration::from_secs(10), "it took {took:?}");
}
