//! The card's size the guest is told, beside its budget and the hard limit on what it takes.

use super::*;

const CARD: u64 = 8 << 30;
const BACKEND_CAP: u64 = 0x3000;

fn segment_sizes(session: &mut TestSession) -> (u64, u64) {
    let mut request = message(Command::QueryAdapter, HEADER_SIZE + 8);
    set_u32(&mut request, HEADER_SIZE, AdapterQuery::SEGMENT_SIZES);
    set_u32(&mut request, HEADER_SIZE + 4, 24);
    let reply = send(session, &request);
    (u64_at(&reply, 4).unwrap(), u64_at(&reply, 20).unwrap())
}

fn budget(session: &mut TestSession) -> u64 {
    u64_at(&send(session, &message(Command::QueryVideoMemory, 0x20)), 0).unwrap()
}

fn limits(asked: Option<u64>, backend: Option<u64>) -> MemoryLimits {
    MemoryLimits::new(StandIn::new().facts(), asked, 16 << 30).within_the_card(backend)
}

#[test]
fn segment_sizes_follow_the_cap() {
    assert_eq!(segment_sizes(&mut session_with(Some(4 << 30))), (4 << 30, 16 << 30));
}

#[test]
fn a_backends_cap_leaves_the_card_its_size_and_holds_the_budget_and_allocations() {
    let mut session = session_of(limits(None, Some(BACKEND_CAP)));
    assert_eq!(segment_sizes(&mut session).0, CARD);
    assert_eq!(budget(&mut session), BACKEND_CAP);
    let reply = send(&mut session, &create_message(0, &[private(0x2000), private(0x2000)]));
    assert_eq!(status_of(&reply), Status::NO_VIDEO_MEMORY.0);
    assert_eq!(session.video_use().cap, Some(BACKEND_CAP));
}

#[test]
fn a_persons_cap_is_the_cards_size_the_budget_and_the_limit() {
    let mut session = session_of(limits(Some(0x3000), None));
    assert_eq!(segment_sizes(&mut session).0, 0x3000);
    assert_eq!(budget(&mut session), 0x3000);
    let reply = send(&mut session, &create_message(0, &[private(0x2000), private(0x2000)]));
    assert_eq!(status_of(&reply), Status::NO_VIDEO_MEMORY.0);
}

#[test]
fn with_no_cap_the_guest_sees_the_whole_card_and_the_usual_budget() {
    let mut session = session_of(limits(None, None));
    assert_eq!(segment_sizes(&mut session).0, CARD);
    assert_eq!(budget(&mut session), 6 << 30);
    assert_eq!(session.video_use().cap, None);
}

#[test]
fn the_budget_leaves_the_cards_reserve_where_it_is_more_than_the_margin() {
    let mut session = session_of(limits(None, None));
    session.backend_mut().card_free = Some(5 << 30);
    assert_eq!(budget(&mut session), (5 << 30) - (512 << 20), "the usual margin");
    session.set_card_reserve(2 << 30);
    assert_eq!(budget(&mut session), 3 << 30);
    session.set_card_reserve(256 << 20);
    assert_eq!(budget(&mut session), (5 << 30) - (512 << 20), "a small reserve is inside the margin");
}
