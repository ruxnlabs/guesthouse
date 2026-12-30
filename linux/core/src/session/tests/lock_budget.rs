//! How much of the host's memory first locks may take.

use super::*;

const RAM: u64 = 0x40_0000;
const EACH: u64 = 0x10_0000;

fn made(session: &mut TestSession) -> (u32, u32) {
    allocate(session, private(EACH))
}

/// A guest with more RAM than video memory.
fn small_session() -> TestSession {
    session_of(MemoryLimits::new(StandIn::new().facts(), Some(RAM / 2), RAM))
}

/// A lock moves an allocation off the card and onto pages of the host's, which no video cap counts.
#[test]
fn locked_allocations_are_held_to_the_guests_ram() {
    let mut session = small_session();
    let mut locked = Vec::new();
    for _ in 0..RAM / EACH {
        locked.push(made(&mut session));
        assert_eq!(lock(&mut session, locked[locked.len() - 1].1).0, SUCCESS);
    }
    let (_, one_more) = made(&mut session);
    assert_eq!(lock(&mut session, one_more), (Status::NO_MEMORY.0, 0));
    assert_eq!(lock(&mut session, locked[0].1).0, SUCCESS, "one that has its pages keeps them");

    destroy(&mut session, locked[0].0, &[]);
    assert_eq!(lock(&mut session, one_more).0, SUCCESS, "what a freed one held is there again");
}

#[test]
fn a_guest_with_more_video_memory_than_ram_may_lock_as_much_as_that() {
    let mut session = session_of(MemoryLimits::new(StandIn::new().facts(), Some(2 * RAM), RAM));
    for _ in 0..2 * RAM / EACH {
        let (_, handle) = made(&mut session);
        assert_eq!(lock(&mut session, handle).0, SUCCESS);
    }
    let (_, one_more) = made(&mut session);
    assert_eq!(lock(&mut session, one_more), (Status::NO_MEMORY.0, 0));
}

#[test]
fn a_lock_that_waited_and_is_then_refused_waits_again_the_next_time() {
    let mut session = small_session();
    let (_, handle) = made(&mut session);
    session.first_locks_waited.insert(handle);
    for _ in 0..RAM / EACH {
        let (_, other) = made(&mut session);
        assert_eq!(lock(&mut session, other).0, SUCCESS);
    }
    assert_eq!(lock(&mut session, handle), (Status::NO_MEMORY.0, 0));
    assert!(!session.first_locks_waited.contains(&handle));
}
