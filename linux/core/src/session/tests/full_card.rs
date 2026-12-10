//! A full card: what it has no room for goes to system memory, and so does what would eat into
//! the video memory kept free on it.

use super::*;

#[test]
fn a_full_card_puts_the_allocation_in_system_memory() {
    let mut session = session_with(Some(0x3000));
    session.backend_mut().spill_allowed = true;
    session.backend_mut().fail_next_allocation = true;
    let (_, spilled) = allocate(&mut session, private(0x2000));
    assert!(session.allocations[&spilled].spilled);
    assert_eq!(session.backend().spilled.len(), 1);
    // It isn't on the card, so the cap still has room for this one.
    let (_, on_card) = allocate(&mut session, private(0x2000));
    assert!(!session.allocations[&on_card].spilled);
}

#[test]
fn system_memory_for_a_full_card_stops_at_half_the_guest_s_ram() {
    // The test guest has 16 GiB, so 8 GiB can go to system memory.
    let mut session = session();
    session.backend_mut().spill_allowed = true;
    session.backend_mut().fail_next_allocation = true;
    let reply = send(&mut session, &create_message(0, &[private(9 << 30)]));
    assert_eq!(reply, Status::UNSUCCESSFUL.0.to_le_bytes());
    assert!(session.backend().spilled.is_empty());
}

#[test]
fn an_allocation_that_would_eat_the_cards_reserve_goes_to_system_memory() {
    let mut session = session();
    session.backend_mut().spill_allowed = true;
    session.set_card_reserve(256 << 20);
    session.backend_mut().card_free = Some((256 << 20) + 0x2000);
    let (_, fits) = allocate(&mut session, private(0x2000));
    assert!(!session.allocations[&fits].spilled, "the reserve is still whole after it");
    let (_, over) = allocate(&mut session, private(0x3000));
    assert!(session.allocations[&over].spilled);
    assert_eq!(session.backend().spilled.len(), 1);
}

#[test]
fn the_cards_reserve_is_only_kept_where_it_is_set_and_system_memory_can_be_had() {
    let mut session = session();
    session.backend_mut().spill_allowed = true;
    session.backend_mut().card_free = Some(0x1000);
    let (_, unset) = allocate(&mut session, private(0x2000));
    assert!(!session.allocations[&unset].spilled, "no reserve is set");
    session.set_card_reserve(256 << 20);
    session.backend_mut().spill_allowed = false;
    let (_, no_spill) = allocate(&mut session, private(0x2000));
    assert!(!session.allocations[&no_spill].spilled, "the card is asked when there is nowhere else");
    session.backend_mut().spill_allowed = true;
    session.backend_mut().card_free = None;
    let (_, unknown) = allocate(&mut session, private(0x2000));
    assert!(!session.allocations[&unknown].spilled, "nothing says what the card has free");
}
