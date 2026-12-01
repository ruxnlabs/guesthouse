//! Queue gates, barrier ordering, and present/signal sequencing.

use super::*;

fn signal_shared_fence(session: &mut TestSession, sync: u32, context: u32, value: u64) {
    let mut request = message(Command::SignalSharedFence, 0x28);
    set_u32(&mut request, 0x18, sync);
    set_u32(&mut request, 0x1C, context);
    set_u64(&mut request, 0x20, value);
    assert_eq!(status_of(&send(session, &request)), SUCCESS);
}

fn present_token(session: &mut TestSession, context: u32, token: [u64; 3]) {
    let mut request = message(Command::PresentToken, 0x38);
    set_u32(&mut request, 0x18, context);
    set_u64(&mut request, 0x20, token[0]);
    set_u64(&mut request, 0x28, token[1]);
    set_u64(&mut request, 0x30, token[2]);
    assert_eq!(status_of(&send(session, &request)), SUCCESS);
}

#[test]
fn a_present_token_comes_back_when_the_gpu_gets_there() {
    let mut session = session();
    session.backend_mut().run_work = true;
    let context = create_context(&mut session, 0);
    let (queue, _, queue_fence) = create_queue(&mut session, context);
    submit(&mut session, queue, 1);
    present_token(&mut session, context, [1, 2, 3]);
    assert_eq!(session.take_notices().count(), 0);
    session.memory_mut().write_u64(queue_fence, 1).unwrap();
    let _ = session.poll(Instant::now());
    let notices: Vec<_> = session.take_notices().collect();
    assert_eq!(notices, [Notice::PresentDone { token: [1, 2, 3] }]);
}

#[test]
fn a_shared_fence_signal_waits_for_a_gated_context_with_no_submissions() {
    let mut session = session();
    let context = create_context(&mut session, 0);
    let (wait_sync, _, wait_fence) = create_fence(&mut session, 0);
    let (shared_sync, _, shared_fence) = create_fence(&mut session, 0);
    gpu_wait(&mut session, context, wait_sync, 5);
    signal_shared_fence(&mut session, shared_sync, context, 1);
    assert_eq!(session.memory().read_u64(shared_fence).unwrap(), 0);
    let _ = session.poll(Instant::now());
    assert_eq!(session.memory().read_u64(shared_fence).unwrap(), 0);
    session.memory_mut().write_u64(wait_fence, 5).unwrap();
    let _ = session.poll(Instant::now());
    assert_eq!(session.memory().read_u64(shared_fence).unwrap(), 1);
}

#[test]
fn earlier_signals_behind_a_gate_do_not_wait_for_later_waits() {
    let mut session = session();
    let context = create_context(&mut session, 0);
    let (wait_sync, _, wait_fence) = create_fence(&mut session, 0);
    let (first_sync, _, first_fence) = create_fence(&mut session, 0);
    let (second_sync, _, second_fence) = create_fence(&mut session, 0);
    gpu_wait(&mut session, context, wait_sync, 5);
    signal_shared_fence(&mut session, first_sync, context, 1);
    gpu_wait(&mut session, context, wait_sync, 6);
    signal_shared_fence(&mut session, second_sync, context, 2);
    session.memory_mut().write_u64(wait_fence, 5).unwrap();
    let _ = session.poll(Instant::now());
    assert_eq!(session.memory().read_u64(first_fence).unwrap(), 1);
    assert_eq!(session.memory().read_u64(second_fence).unwrap(), 0);
    session.memory_mut().write_u64(wait_fence, 6).unwrap();
    let _ = session.poll(Instant::now());
    assert_eq!(session.memory().read_u64(second_fence).unwrap(), 2);
}

#[test]
fn a_present_token_does_not_overtake_an_earlier_queued_present() {
    let mut session = session();
    session.backend_mut().run_work = true;
    let context = create_context(&mut session, 0);
    let (queue, _, queue_fence) = create_queue(&mut session, context);
    submit(&mut session, queue, 1);
    present_token(&mut session, context, [1, 0, 0]);
    assert_eq!(session.take_notices().count(), 0);
    session.memory_mut().write_u64(queue_fence, 1).unwrap();
    present_token(&mut session, context, [2, 0, 0]);
    assert_eq!(session.take_notices().count(), 0);
    let _ = session.poll(Instant::now());
    let notices: Vec<_> = session.take_notices().collect();
    assert_eq!(notices, [Notice::PresentDone { token: [1, 0, 0] }, Notice::PresentDone { token: [2, 0, 0] }]);
}

#[test]
fn a_signal_sync_object_does_not_overtake_an_earlier_queued_present_and_waits_for_a_gate() {
    let mut session = session();
    session.backend_mut().run_work = true;
    let context = create_context(&mut session, 0);
    let (queue, _, queue_fence) = create_queue(&mut session, context);
    let (first_sync, _, first_fence) = create_fence(&mut session, 0);
    submit(&mut session, queue, 1);
    present_token(&mut session, context, [1, 0, 0]);
    session.memory_mut().write_u64(queue_fence, 1).unwrap();
    send(&mut session, &signal_message(&[first_sync], &[context], &[7]));
    assert_eq!(session.memory().read_u64(first_fence).unwrap(), 0);
    assert_eq!(session.take_notices().count(), 0);
    let _ = session.poll(Instant::now());
    let notices: Vec<_> = session.take_notices().collect();
    assert_eq!(notices, [Notice::PresentDone { token: [1, 0, 0] }]);
    assert_eq!(session.memory().read_u64(first_fence).unwrap(), 7);

    let (wait_sync, _, wait_fence) = create_fence(&mut session, 0);
    let (gated_sync, _, gated_fence) = create_fence(&mut session, 0);
    gpu_wait(&mut session, context, wait_sync, 3);
    send(&mut session, &signal_message(&[gated_sync], &[context], &[9]));
    assert_eq!(session.memory().read_u64(gated_fence).unwrap(), 0);
    session.memory_mut().write_u64(wait_fence, 3).unwrap();
    let _ = session.poll(Instant::now());
    assert_eq!(session.memory().read_u64(gated_fence).unwrap(), 9);
}

#[test]
fn closing_a_gated_queue_releases_barriers_waiting_on_it() {
    let mut session = session();
    let context = create_context(&mut session, 0);
    let (wait_sync, _, _) = create_fence(&mut session, 0);
    let (shared_sync, _, shared_fence) = create_fence(&mut session, 0);
    gpu_wait(&mut session, context, wait_sync, 5);
    signal_shared_fence(&mut session, shared_sync, context, 1);
    assert!(!session.pending_barriers.is_empty());
    let mut destroy_context = message(Command::DestroyContext, 0x20);
    set_u32(&mut destroy_context, 0x18, context);
    assert_eq!(status_of(&send(&mut session, &destroy_context)), SUCCESS);
    assert!(session.pending_barriers.is_empty());
    let _ = session.poll(Instant::now());
    assert_eq!(session.memory().read_u64(shared_fence).unwrap(), 1);
}
